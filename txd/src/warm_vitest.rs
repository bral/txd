use crate::cow::clone_path_cow;
use crate::git_tree::{DirtyWorktreePaths, GitPaths, head_commit_sha, list_worktree_dirty_paths};
pub use crate::spec_index::RunnerKind;
use crate::spec_index::WorkspaceTestMeta;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const VITEST_WORKER_MJS: &str = r#"
import net from "node:net";
import fs from "node:fs";
import path from "node:path";
import { startVitest } from "vitest/node";

const [sockPath, slotRoot, dbPath, portStr] = process.argv.slice(2);
process.env.DATABASE_PATH = dbPath;
process.env.PORT = portStr;
process.env.NODE_ENV = "test";
for (const k of Object.keys(process.env)) {
  if (k.startsWith("GIT_")) delete process.env[k];
}
process.chdir(slotRoot);

if (fs.existsSync(sockPath)) fs.unlinkSync(sockPath);

const vitest = await startVitest(
  "test",
  [],
  {
    watch: true,
    passWithNoTests: true,
    reporters: ["json"],
    outputFile: "/dev/null",
  },
  {
    server: { watch: null },
  }
);

async function resolveSpecs(specPaths) {
  if (typeof vitest.globTestSpecifications === "function") {
    return await vitest.globTestSpecifications(specPaths);
  }
  if (typeof vitest.specify === "function") {
    return await vitest.specify(specPaths);
  }
  if (typeof vitest.getRootTestProject === "function") {
    const rootProject = vitest.getRootTestProject();
    if (typeof rootProject?.globTestFiles === "function") {
      return await rootProject.globTestFiles(specPaths);
    }
    if (typeof rootProject?.createSpecification === "function") {
      return specPaths.map((s) => rootProject.createSpecification(path.resolve(slotRoot, s)));
    }
  }
  return [];
}

const server = net.createServer((conn) => {
  let raw = "";
  conn.on("data", async (chunk) => {
    raw += chunk.toString();
    if (!raw.includes("\n")) return;
    const msg = JSON.parse(raw.trim());
    raw = "";

    if (msg.cmd === "shutdown") {
      conn.end(JSON.stringify({ ok: true }) + "\n");
      server.close();
      await vitest.close();
      process.exit(0);
    }

    try {
      for (const rel of msg.invalidated || []) {
        if (typeof vitest.invalidateFile === "function") {
          vitest.invalidateFile(path.resolve(slotRoot, rel));
        }
      }
      const specs = await resolveSpecs(msg.specs || []);
      if (specs.length > 0) {
        if (typeof vitest.rerunTestSpecifications === "function") {
          await vitest.rerunTestSpecifications(specs, false);
        } else if (typeof vitest.runTestSpecifications === "function") {
          await vitest.runTestSpecifications(specs, false);
        }
      }

      const targetSet = new Set((msg.specs || []).map((s) => path.resolve(slotRoot, s)));
      const failures = [];
      let passedTests = 0;

      function collectTasks(tasks, filepath) {
        for (const t of tasks || []) {
          if (t.type === "suite" && t.tasks) {
            collectTasks(t.tasks, filepath);
          } else if (t.result?.state === "fail") {
            const errMsg = t.result.errors?.map((e) => e.message).join("; ") || "test failed";
            failures.push(`${path.relative(slotRoot, filepath)} > ${t.name}: ${errMsg}`);
          } else if (t.result?.state === "pass") {
            passedTests += 1;
          }
        }
      }

      const stateFiles = typeof vitest.state?.getFiles === "function" ? vitest.state.getFiles() : [];
      for (const file of stateFiles) {
        if (targetSet.has(path.resolve(file.filepath))) {
          if (file.result?.state === "fail" && (!file.tasks || file.tasks.length === 0)) {
            const errMsg = file.result.errors?.map((e) => e.message).join("; ") || "suite failed to load";
            failures.push(`${path.relative(slotRoot, file.filepath)}: ${errMsg}`);
          }
          collectTasks(file.tasks, file.filepath);
        }
      }

      conn.end(JSON.stringify({ ok: failures.length === 0, passedTests, failures }) + "\n");
    } catch (err) {
      conn.end(JSON.stringify({ ok: false, passedTests: 0, failures: [String(err)] }) + "\n");
    }
  });
});

server.listen(sockPath);
"#;

#[derive(Debug, Clone)]
pub struct RunnerOptions {
    pub runner: RunnerKind,
    pub timeout: Duration,
}

impl Default for RunnerOptions {
    fn default() -> Self {
        Self {
            runner: RunnerKind::Vitest,
            timeout: Duration::from_secs(90),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpecRunOutcome {
    pub ok: bool,
    pub passed_tests: usize,
    pub failures: Vec<String>,
}

enum RunnerBackend {
    Vitest {
        sock_path: PathBuf,
        child: Child,
    },
    Bun {
        meta: WorkspaceTestMeta,
    },
    Jest,
    Custom {
        command: String,
    },
}

pub struct SlotWorker {
    pub slot_id: usize,
    pub slot_dir: PathBuf,
    pub repo_dir: PathBuf,
    pub db_path: PathBuf,
    pub base_head: String,
    pub dirty_paths: Vec<PathBuf>,
    timeout: Duration,
    _lock_file: File,
    backend: RunnerBackend,
}

impl SlotWorker {
    pub fn spawn_with_options(
        live_repo: &Path,
        slots_root: &Path,
        slot_id: usize,
        meta: &WorkspaceTestMeta,
        options: &RunnerOptions,
    ) -> Result<Self, String> {
        let slot_dir = slots_root.join(format!("slot_{slot_id}"));
        fs::create_dir_all(&slot_dir).map_err(|e| e.to_string())?;

        let lock_path = slot_dir.join("slot.lock");
        let lock_file = OpenOptions::new()
            .create(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| e.to_string())?;
        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return Err(format!("slot {slot_id} flock already held by another daemon"));
        }

        let repo_dir = slot_dir.join("repo");
        if repo_dir.exists() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let trash = slot_dir.join(format!("repo.stale.{nanos}"));
            if fs::rename(&repo_dir, &trash).is_err() {
                fs::remove_dir_all(&repo_dir)
                    .map_err(|e| format!("failed to clear stale slot {slot_id}: {e}"))?;
            }
        }
        let sweep_dir = slot_dir.clone();
        std::thread::spawn(move || {
            if let Ok(entries) = fs::read_dir(&sweep_dir) {
                for entry in entries.flatten() {
                    if entry.file_name().to_string_lossy().starts_with("repo.stale.") {
                        let _ = fs::remove_dir_all(entry.path());
                    }
                }
            }
        });
        clone_path_cow(live_repo, &repo_dir)
            .map_err(|e| format!("CoW clone failed for slot {slot_id}: {e}"))?;

        let db_path = repo_dir.join("data/slot_test.sqlite");
        let _ = fs::remove_file(&db_path);

        let backend = match &options.runner {
            RunnerKind::Bun => RunnerBackend::Bun { meta: meta.clone() },
            RunnerKind::Jest => RunnerBackend::Jest,
            RunnerKind::Custom(command) => RunnerBackend::Custom {
                command: command.clone(),
            },
            RunnerKind::Vitest => {
                let (sock_path, child) =
                    spawn_vitest_process(&slot_dir, &repo_dir, &db_path, slot_id)?;
                RunnerBackend::Vitest { sock_path, child }
            }
        };

        let initial_dirty = GitPaths::resolve(live_repo)
            .and_then(|gp| list_worktree_dirty_paths(&gp))
            .map(|d| {
                let mut v = d.present;
                v.extend(d.deleted);
                v
            })
            .unwrap_or_default();

        Ok(Self {
            slot_id,
            slot_dir,
            repo_dir,
            db_path,
            base_head: head_commit_sha(live_repo),
            dirty_paths: initial_dirty,
            timeout: options.timeout,
            _lock_file: lock_file,
            backend,
        })
    }

    fn restart_vitest_worker(&mut self) -> Result<(), String> {
        if let RunnerBackend::Vitest { sock_path, child } = &mut self.backend {
            kill_child_process_group(child);
            let _ = fs::remove_file(sock_path);
        }
        let (sock_path, child) =
            spawn_vitest_process(&self.slot_dir, &self.repo_dir, &self.db_path, self.slot_id)?;
        self.backend = RunnerBackend::Vitest { sock_path, child };
        Ok(())
    }

    /// Resets any prior dirty files on this slot, syncs uncommitted `live_dirty` paths from `live_repo`
    /// (so chained uncommitted `tx_apply` calls never drift across `slot_0..slot_k`), applies candidate
    /// writes + deletions, resets SQLite fixture, and returns invalidated relative paths.
    pub fn stage_mutations(
        &mut self,
        live_repo: &Path,
        live_dirty: Option<&DirtyWorktreePaths>,
        written: &[(PathBuf, String)],
        deleted: &[PathBuf],
    ) -> Result<Vec<String>, String> {
        let mut invalidated: Vec<String> = Vec::new();
        fn push_inv(inv: &mut Vec<String>, p: &Path) {
            let s = p.to_string_lossy().replace('\\', "/");
            if !inv.contains(&s) {
                inv.push(s);
            }
        }

        let current_head = head_commit_sha(live_repo);
        if current_head != self.base_head {
            sync_source_tree_cow(live_repo, &self.repo_dir, &mut invalidated)?;
            self.base_head = current_head;
            self.dirty_paths.clear();
        } else {
            for prev in self.dirty_paths.drain(..) {
                let live_file = live_repo.join(&prev);
                let slot_file = self.repo_dir.join(&prev);
                if live_file.exists() || live_file.is_symlink() {
                    if let Some(parent) = slot_file.parent() {
                        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    clone_path_cow(&live_file, &slot_file).map_err(|e| e.to_string())?;
                } else {
                    let _ = fs::remove_file(&slot_file);
                }
                push_inv(&mut invalidated, &prev);
            }
        }

        // Sync uncommitted dirty/deleted paths from `live_repo` so every slot mirrors live working tree
        if let Some(ld) = live_dirty {
            for p in &ld.present {
                let src = live_repo.join(p);
                let dst = self.repo_dir.join(p);
                if src.exists() || src.is_symlink() {
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    clone_path_cow(&src, &dst).map_err(|e| e.to_string())?;
                    if !self.dirty_paths.contains(p) {
                        self.dirty_paths.push(p.clone());
                    }
                    push_inv(&mut invalidated, p);
                }
            }
            for d in &ld.deleted {
                let dst = self.repo_dir.join(d);
                if dst.exists() || dst.is_symlink() {
                    let _ = fs::remove_file(&dst);
                }
                if !self.dirty_paths.contains(d) {
                    self.dirty_paths.push(d.clone());
                }
                push_inv(&mut invalidated, d);
            }
        }

        let seed_db = live_repo.join("data/seed.sqlite");
        if seed_db.exists() {
            clone_path_cow(&seed_db, &self.db_path).map_err(|e| e.to_string())?;
        } else {
            let _ = fs::remove_file(&self.db_path);
        }

        for del in deleted {
            let dst = self.repo_dir.join(del);
            if dst.exists() || dst.is_symlink() {
                fs::remove_file(&dst).map_err(|e| e.to_string())?;
            }
            if !self.dirty_paths.contains(del) {
                self.dirty_paths.push(del.clone());
            }
            push_inv(&mut invalidated, del);
        }

        for (rel, content) in written {
            let dst = self.repo_dir.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            // Break hardlinks before writing so non-CoW/Linux fallbacks never mutate live_repo inodes.
            if let Ok(meta) = fs::symlink_metadata(&dst) {
                if meta.nlink() > 1 {
                    fs::remove_file(&dst).map_err(|e| e.to_string())?;
                }
            }
            fs::write(&dst, content).map_err(|e| e.to_string())?;
            if !self.dirty_paths.contains(rel) {
                self.dirty_paths.push(rel.clone());
            }
            push_inv(&mut invalidated, rel);
        }

        Ok(invalidated)
    }

    pub fn track_generated_paths(&mut self, generated: &[PathBuf]) {
        for p in generated {
            if !self.dirty_paths.contains(p) {
                self.dirty_paths.push(p.clone());
            }
        }
    }

    pub fn run_specs(
        &mut self,
        invalidated: &[String],
        affected_specs: &[String],
    ) -> Result<SpecRunOutcome, String> {
        // Filter out any test file that was itself deleted in this transaction
        let active_specs: Vec<String> = affected_specs
            .iter()
            .filter(|s| self.repo_dir.join(s).is_file())
            .cloned()
            .collect();

        if active_specs.is_empty() {
            return Ok(SpecRunOutcome {
                ok: true,
                passed_tests: 0,
                failures: Vec::new(),
            });
        }

        if let RunnerBackend::Vitest { sock_path, .. } = &self.backend {
            let sock = sock_path.clone();
            return self.run_vitest_specs(&sock, invalidated, &active_specs);
        }

        match &self.backend {
            RunnerBackend::Vitest { .. } => unreachable!(),
            RunnerBackend::Bun { meta } => {
                run_bun_specs(&self.repo_dir, meta, &active_specs, self.timeout)
            }
            RunnerBackend::Jest => run_jest_specs(&self.repo_dir, &active_specs, self.timeout),
            RunnerBackend::Custom { command } => {
                run_custom_specs(&self.repo_dir, command, &active_specs, self.timeout)
            }
        }
    }

    fn run_vitest_specs(
        &mut self,
        initial_sock: &Path,
        invalidated: &[String],
        active_specs: &[String],
    ) -> Result<SpecRunOutcome, String> {
        let mut stream = match UnixStream::connect(initial_sock) {
            Ok(s) => s,
            Err(_) => {
                self.restart_vitest_worker()?;
                let new_sock = match &self.backend {
                    RunnerBackend::Vitest { sock_path, .. } => sock_path.clone(),
                    _ => unreachable!(),
                };
                UnixStream::connect(&new_sock).map_err(|e| format!("slot socket connect: {e}"))?
            }
        };

        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));

        let req = json!({
            "cmd": "run",
            "invalidated": invalidated,
            "specs": active_specs
        });
        if let Err(e) = writeln!(stream, "{req}").and_then(|_| stream.flush()) {
            let _ = self.restart_vitest_worker();
            return Ok(SpecRunOutcome {
                ok: false,
                passed_tests: 0,
                failures: vec![format!("vitest worker write failed ({e}); restarted slot worker")],
            });
        }

        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        match reader.read_line(&mut resp_line) {
            Ok(0) => {
                let _ = self.restart_vitest_worker();
                return Ok(SpecRunOutcome {
                    ok: false,
                    passed_tests: 0,
                    failures: vec![
                        "vitest worker crashed or exited unexpectedly; restarted slot worker"
                            .to_string(),
                    ],
                });
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                let _ = self.restart_vitest_worker();
                return Ok(SpecRunOutcome {
                    ok: false,
                    passed_tests: 0,
                    failures: vec![format!(
                        "vitest timed out after {}",
                        format_timeout_secs(self.timeout)
                    )],
                });
            }
            Err(e) => {
                let _ = self.restart_vitest_worker();
                return Ok(SpecRunOutcome {
                    ok: false,
                    passed_tests: 0,
                    failures: vec![format!("vitest worker read error ({e}); restarted slot worker")],
                });
            }
            Ok(_) => {}
        }

        let parsed: serde_json::Value = serde_json::from_str(resp_line.trim())
            .map_err(|e| format!("bad worker json: {e}"))?;

        Ok(SpecRunOutcome {
            ok: parsed["ok"].as_bool().unwrap_or(false),
            passed_tests: parsed["passedTests"].as_u64().unwrap_or(0) as usize,
            failures: parsed["failures"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

impl Drop for SlotWorker {
    fn drop(&mut self) {
        if let RunnerBackend::Vitest { sock_path, child } = &mut self.backend {
            if let Ok(mut stream) = UnixStream::connect(sock_path) {
                let _ = writeln!(stream, r#"{{"cmd":"shutdown"}}"#);
            }
            kill_child_process_group(child);
        }
    }
}

fn spawn_vitest_process(
    slot_dir: &Path,
    repo_dir: &Path,
    db_path: &Path,
    slot_id: usize,
) -> Result<(PathBuf, Child), String> {
    // Place worker inside `node_modules/.cache/` (NEVER `.git/`, which is a plain file
    // inside `git worktree` checkouts!) so ESM static `import "vitest/node"` resolves cleanly.
    let cache_dir = repo_dir.join("node_modules/.cache");
    fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;
    let worker_script = cache_dir.join("txd_vitest_worker.mjs");
    fs::write(&worker_script, VITEST_WORKER_MJS).map_err(|e| e.to_string())?;

    let sock_path = slot_dir.join("v.sock");
    let _ = fs::remove_file(&sock_path);

    let port = 3100 + slot_id;
    let mut cmd = Command::new("node");
    cmd.arg(&worker_script)
        .arg(&sock_path)
        .arg(repo_dir)
        .arg(db_path)
        .arg(port.to_string())
        .current_dir(repo_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn warm vitest slot {slot_id}: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(15);
    while !sock_path.exists() {
        if let Ok(Some(status)) = child.try_wait() {
            let mut err_s = String::new();
            if let Some(mut se) = child.stderr.take() {
                let _ = se.read_to_string(&mut err_s);
            }
            return Err(format!(
                "vitest slot {slot_id} exited early ({status}): {err_s}"
            ));
        }
        if Instant::now() > deadline {
            kill_child_process_group(&mut child);
            return Err(format!(
                "warm vitest slot {slot_id} timed out waiting for socket"
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok((sock_path, child))
}

enum CommandOutcome {
    Completed {
        status: ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    TimedOut,
    SpawnError(io::Error),
}

fn run_command_with_timeout(mut cmd: Command, timeout: Duration) -> CommandOutcome {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    strip_git_env(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return CommandOutcome::SpawnError(e),
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let start = Instant::now();
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    kill_child_process_group(&mut child);
                    break None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                kill_child_process_group(&mut child);
                break None;
            }
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();

    match exit_status {
        Some(status) => CommandOutcome::Completed {
            status,
            stdout,
            stderr,
        },
        None => CommandOutcome::TimedOut,
    }
}

fn kill_child_process_group(child: &mut Child) {
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn strip_git_env(cmd: &mut Command) {
    for (k, _) in std::env::vars() {
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
}

fn format_timeout_secs(timeout: Duration) -> String {
    if timeout.subsec_millis() == 0 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{:.1}s", timeout.as_secs_f64())
    }
}

fn format_output_tail(stdout: &[u8], stderr: &[u8]) -> String {
    let stderr_s = String::from_utf8_lossy(stderr);
    let stdout_s = String::from_utf8_lossy(stdout);
    stderr_s
        .lines()
        .chain(stdout_s.lines())
        .rev()
        .take(12)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn run_jest_specs(
    slot_repo: &Path,
    specs: &[String],
    timeout: Duration,
) -> Result<SpecRunOutcome, String> {
    let local_jest = slot_repo.join("node_modules/.bin/jest");
    let mut cmd = if local_jest.is_file() {
        Command::new(local_jest)
    } else {
        Command::new("jest")
    };
    cmd.arg("--bail")
        .arg("--runTestsByPath")
        .args(specs)
        .current_dir(slot_repo)
        .env("CI", "true")
        .env("NODE_ENV", "test");

    match run_command_with_timeout(cmd, timeout) {
        CommandOutcome::Completed { status, .. } if status.success() => Ok(SpecRunOutcome {
            ok: true,
            passed_tests: specs.len(),
            failures: Vec::new(),
        }),
        CommandOutcome::Completed { stdout, stderr, .. } => Ok(SpecRunOutcome {
            ok: false,
            passed_tests: 0,
            failures: vec![format!("jest failed:\n{}", format_output_tail(&stdout, &stderr))],
        }),
        CommandOutcome::TimedOut => Ok(SpecRunOutcome {
            ok: false,
            passed_tests: 0,
            failures: vec![format!(
                "jest timed out after {}",
                format_timeout_secs(timeout)
            )],
        }),
        CommandOutcome::SpawnError(e) => Ok(SpecRunOutcome {
            ok: false,
            passed_tests: 0,
            failures: vec![format!("jest spawn error: {e}")],
        }),
    }
}

fn run_custom_specs(
    slot_repo: &Path,
    command: &str,
    specs: &[String],
    timeout: Duration,
) -> Result<SpecRunOutcome, String> {
    if command.trim().is_empty() {
        return Ok(SpecRunOutcome {
            ok: false,
            passed_tests: 0,
            failures: vec!["custom test runner configured without command".to_string()],
        });
    }

    let specs_arg = specs
        .iter()
        .map(|s| shell_quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    let full_cmd = if command.contains("{specs}") {
        command.replace("{specs}", &specs_arg)
    } else {
        format!("{command} {specs_arg}")
    };

    let mut cmd = Command::new("sh");
    cmd.args(["-c", &full_cmd])
        .current_dir(slot_repo)
        .env("NODE_ENV", "test");

    match run_command_with_timeout(cmd, timeout) {
        CommandOutcome::Completed { status, .. } if status.success() => Ok(SpecRunOutcome {
            ok: true,
            passed_tests: specs.len(),
            failures: Vec::new(),
        }),
        CommandOutcome::Completed { stdout, stderr, .. } => Ok(SpecRunOutcome {
            ok: false,
            passed_tests: 0,
            failures: vec![format!(
                "custom runner failed:\n{}",
                format_output_tail(&stdout, &stderr)
            )],
        }),
        CommandOutcome::TimedOut => Ok(SpecRunOutcome {
            ok: false,
            passed_tests: 0,
            failures: vec![format!(
                "custom runner timed out after {}",
                format_timeout_secs(timeout)
            )],
        }),
        CommandOutcome::SpawnError(e) => Ok(SpecRunOutcome {
            ok: false,
            passed_tests: 0,
            failures: vec![format!("custom runner spawn error: {e}")],
        }),
    }
}

/// Executes `bun test` runs matching `sovereign-decks/scripts/run-tests.ts`:
/// - Strips `GIT_*` env vars and forces `NODE_ENV=test`.
/// - Runs sub-workspace `bunfig.toml` suites (e.g. `apps/web`) from their own `cwd` (`happy-dom`).
/// - Spawns every `*.isolated.ts` suite in its OWN fresh isolated process (bounded-parallel up to 6
///   concurrent processes), reading `--preload` rules directly from `scripts/run-tests.ts`'s `PRELOAD`.
fn run_bun_specs(
    slot_repo: &Path,
    meta: &WorkspaceTestMeta,
    specs: &[String],
    timeout: Duration,
) -> Result<SpecRunOutcome, String> {
    #[derive(Clone)]
    struct BunJob {
        label: String,
        cwd: PathBuf,
        args: Vec<String>,
    }

    let timeout_ms_str = timeout.as_millis().max(1000).to_string();
    let mut jobs: Vec<BunJob> = Vec::new();
    let mut isolated = Vec::new();
    let mut by_sub_ws: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut root_rest = Vec::new();

    for spec in specs {
        if spec.ends_with(".isolated.ts") {
            isolated.push(spec.clone());
        } else if let Some(ws) = meta
            .sub_bunfig_dirs
            .iter()
            .find(|d| spec.starts_with(&format!("{d}/")))
        {
            let rel_in_ws = spec.strip_prefix(&format!("{ws}/")).unwrap_or(spec);
            by_sub_ws
                .entry(ws.clone())
                .or_default()
                .push(format!("./{rel_in_ws}"));
        } else {
            root_rest.push(format!("./{spec}"));
        }
    }

    if !root_rest.is_empty() {
        let mut args = vec![
            "test".to_string(),
            "--timeout".to_string(),
            timeout_ms_str.clone(),
        ];
        args.extend(root_rest);
        jobs.push(BunJob {
            label: "default suite".to_string(),
            cwd: slot_repo.to_path_buf(),
            args,
        });
    }

    for (ws, ws_specs) in by_sub_ws {
        let mut args = vec![
            "test".to_string(),
            "--timeout".to_string(),
            timeout_ms_str.clone(),
        ];
        args.extend(ws_specs);
        jobs.push(BunJob {
            label: format!("{ws} suite"),
            cwd: slot_repo.join(&ws),
            args,
        });
    }

    for iso in isolated {
        let fname = Path::new(&iso)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| iso.clone());

        if !meta.preload_map.is_empty() && !meta.preload_map.contains_key(&fname) {
            return Ok(SpecRunOutcome {
                ok: false,
                passed_tests: 0,
                failures: vec![format!(
                    "unclassified isolated suite '{fname}': add to PRELOAD in scripts/run-tests.ts"
                )],
            });
        }

        let needs_preload = meta.preload_map.get(&fname).copied().unwrap_or(false);
        let mut args = vec!["test".to_string()];
        if needs_preload {
            args.push("--preload".to_string());
            args.push(meta.wasm_preload.clone());
        }
        args.push(format!("./{iso}"));

        jobs.push(BunJob {
            label: format!("./{iso}"),
            cwd: slot_repo.to_path_buf(),
            args,
        });
    }

    // Run isolated & workspace jobs in bounded parallel chunks scaled to host cores so each
    // isolated suite gets a 100% fresh process (zero WASM mock leakage) without thrashing RAM.
    let mut failures = Vec::new();
    let mut passed_runs = 0usize;
    let max_parallel = std::thread::available_parallelism()
        .map(|n| n.get().clamp(6, 12))
        .unwrap_or(8);

    for chunk in jobs.chunks(max_parallel) {
        let mut handles = Vec::new();
        for job in chunk.iter().cloned() {
            handles.push(std::thread::spawn(move || {
                let mut cmd = Command::new("bun");
                cmd.args(&job.args)
                    .current_dir(&job.cwd)
                    .env("NODE_ENV", "test");
                let res = run_command_with_timeout(cmd, timeout);
                (job.label, res)
            }));
        }

        for h in handles {
            let (label, res) = h.join().map_err(|_| "bun test worker panicked".to_string())?;
            match res {
                CommandOutcome::Completed { status, .. } if status.success() => {
                    passed_runs += 1;
                }
                CommandOutcome::Completed { stdout, stderr, .. } => {
                    failures.push(format!(
                        "{label} failed:\n{}",
                        format_output_tail(&stdout, &stderr)
                    ));
                }
                CommandOutcome::TimedOut => {
                    failures.push(format!(
                        "{label} timed out after {}",
                        format_timeout_secs(timeout)
                    ));
                }
                CommandOutcome::SpawnError(e) => {
                    failures.push(format!("{label} spawn error: {e}"));
                }
            }
        }
    }

    Ok(SpecRunOutcome {
        ok: failures.is_empty(),
        passed_tests: passed_runs,
        failures,
    })
}

fn sync_source_tree_cow(
    live_repo: &Path,
    slot_repo: &Path,
    invalidated: &mut Vec<String>,
) -> Result<(), String> {
    for entry in fs::read_dir(live_repo).map_err(|e| e.to_string())?.flatten() {
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if name_s == ".git" || name_s == "node_modules" || name_s == "data" {
            continue;
        }
        let src = entry.path();
        let dst = slot_repo.join(&name);
        clone_path_cow(&src, &dst).map_err(|e| e.to_string())?;
        if src.is_dir() {
            collect_rel_files(slot_repo, &dst, invalidated);
        } else {
            invalidated.push(name_s.into_owned());
        }
    }
    Ok(())
}

fn collect_rel_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                collect_rel_files(root, &p, out);
            } else if let Ok(rel) = p.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

pub struct SlotPool {
    slots: Mutex<Vec<SlotWorker>>,
    cv: Condvar,
}

pub struct SlotGuard<'a> {
    pool: &'a SlotPool,
    worker: Option<SlotWorker>,
}

impl<'a> std::ops::Deref for SlotGuard<'a> {
    type Target = SlotWorker;
    fn deref(&self) -> &Self::Target {
        self.worker.as_ref().unwrap()
    }
}

impl<'a> std::ops::DerefMut for SlotGuard<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.worker.as_mut().unwrap()
    }
}

impl<'a> Drop for SlotGuard<'a> {
    fn drop(&mut self) {
        if let Some(w) = self.worker.take() {
            let mut guard = self.pool.slots.lock().unwrap();
            guard.push(w);
            self.pool.cv.notify_one();
        }
    }
}

impl SlotPool {
    pub fn new_with_options(
        live_repo: &Path,
        slots_root: &Path,
        count: usize,
        meta: &WorkspaceTestMeta,
        options: &RunnerOptions,
    ) -> Result<Self, String> {
        let mut handles = Vec::new();
        for slot_id in 1..=count {
            let lr = live_repo.to_path_buf();
            let sr = slots_root.to_path_buf();
            let m = meta.clone();
            let opts = options.clone();
            handles.push(std::thread::spawn(move || {
                SlotWorker::spawn_with_options(&lr, &sr, slot_id, &m, &opts)
            }));
        }
        let mut workers = Vec::with_capacity(count);
        for h in handles {
            let w = h
                .join()
                .map_err(|_| "slot spawn thread panicked".to_string())??;
            workers.push(w);
        }
        Ok(Self {
            slots: Mutex::new(workers),
            cv: Condvar::new(),
        })
    }

    pub fn acquire(&self) -> SlotGuard<'_> {
        let mut guard = self.slots.lock().unwrap();
        while guard.is_empty() {
            guard = self.cv.wait(guard).unwrap();
        }
        let worker = guard.pop().unwrap();
        SlotGuard {
            pool: self,
            worker: Some(worker),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn make_temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "txd_vitest_test_{}_{}_{}",
            tag,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn custom_runner_timeout_kills_sleep_5_promptly() {
        let dir = make_temp_dir("timeout");
        let live_repo = dir.join("live");
        let slots_root = dir.join("slots");
        fs::create_dir_all(live_repo.join("src")).unwrap();
        fs::write(live_repo.join("src/slow.test.ts"), "export {};\n").unwrap();

        let meta = WorkspaceTestMeta::default();
        let opts = RunnerOptions {
            runner: RunnerKind::Custom("sleep 5 # {specs}".to_string()),
            timeout: Duration::from_secs(1),
        };
        let pool = SlotPool::new_with_options(&live_repo, &slots_root, 1, &meta, &opts).unwrap();
        let mut slot = pool.acquire();

        let t0 = Instant::now();
        let outcome = slot
            .run_specs(&[], &["src/slow.test.ts".to_string()])
            .unwrap();
        let elapsed = t0.elapsed();

        assert!(!outcome.ok);
        assert!(
            outcome
                .failures
                .iter()
                .any(|f| f.contains("timed out after 1s")),
            "expected timeout failure, got {:?}",
            outcome.failures
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "expected prompt kill well under 5s, elapsed {:?}",
            elapsed
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_mutations_unlinks_hardlinks_before_writing() {
        let dir = make_temp_dir("hardlink");
        let live_repo = dir.join("live");
        let slots_root = dir.join("slots");
        fs::create_dir_all(live_repo.join("src")).unwrap();
        let live_file = live_repo.join("src/a.ts");
        fs::write(&live_file, "export const v = 1;\n").unwrap();

        let meta = WorkspaceTestMeta::default();
        let opts = RunnerOptions {
            runner: RunnerKind::Custom("true # {specs}".to_string()),
            timeout: Duration::from_secs(5),
        };
        let mut worker =
            SlotWorker::spawn_with_options(&live_repo, &slots_root, 1, &meta, &opts).unwrap();

        // Simulate a non-CoW hardlink inside the slot repo
        let slot_file = worker.repo_dir.join("src/a.ts");
        fs::remove_file(&slot_file).unwrap();
        fs::hard_link(&live_file, &slot_file).unwrap();
        assert_eq!(fs::symlink_metadata(&slot_file).unwrap().nlink(), 2);

        worker
            .stage_mutations(
                &live_repo,
                None,
                &[(PathBuf::from("src/a.ts"), "export const v = 2;\n".to_string())],
                &[],
            )
            .unwrap();

        assert_eq!(
            fs::read_to_string(&slot_file).unwrap(),
            "export const v = 2;\n"
        );
        // Original workspace file MUST stay untouched!
        assert_eq!(
            fs::read_to_string(&live_file).unwrap(),
            "export const v = 1;\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn jest_backend_runs_with_expected_flags_and_env() {
        let dir = make_temp_dir("jest");
        let live_repo = dir.join("live");
        let slots_root = dir.join("slots");
        fs::create_dir_all(live_repo.join("node_modules/.bin")).unwrap();
        fs::create_dir_all(live_repo.join("src")).unwrap();
        fs::write(live_repo.join("src/math.test.js"), "test('ok', () => {});\n").unwrap();

        let jest_bin = live_repo.join("node_modules/.bin/jest");
        fs::write(
            &jest_bin,
            "#!/bin/sh\n[ \"$CI\" = \"true\" ] && [ \"$NODE_ENV\" = \"test\" ] && [ \"$1\" = \"--bail\" ] && [ \"$2\" = \"--runTestsByPath\" ] && [ \"$3\" = \"src/math.test.js\" ]\n",
        )
        .unwrap();
        fs::set_permissions(&jest_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let meta = WorkspaceTestMeta::default();
        let opts = RunnerOptions {
            runner: RunnerKind::Jest,
            timeout: Duration::from_secs(5),
        };
        let pool = SlotPool::new_with_options(&live_repo, &slots_root, 1, &meta, &opts).unwrap();
        let mut slot = pool.acquire();

        let outcome = slot
            .run_specs(&[], &["src/math.test.js".to_string()])
            .unwrap();
        assert!(outcome.ok, "unexpected jest failures: {:?}", outcome.failures);
        assert_eq!(outcome.passed_tests, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_runner_appends_specs_when_placeholder_absent_and_sets_env() {
        let dir = make_temp_dir("custom_append");
        let live_repo = dir.join("live");
        let slots_root = dir.join("slots");
        fs::create_dir_all(live_repo.join("src")).unwrap();
        fs::write(live_repo.join("src/a.test.ts"), "export {};\n").unwrap();
        let runner_script = live_repo.join("check.sh");
        fs::write(
            &runner_script,
            "#!/bin/sh\n[ \"$NODE_ENV\" = \"test\" ] && [ \"$1\" = \"src/a.test.ts\" ]\n",
        )
        .unwrap();
        fs::set_permissions(&runner_script, fs::Permissions::from_mode(0o755)).unwrap();

        let meta = WorkspaceTestMeta::default();
        let opts = RunnerOptions {
            runner: RunnerKind::Custom("./check.sh".to_string()),
            timeout: Duration::from_secs(5),
        };
        let pool = SlotPool::new_with_options(&live_repo, &slots_root, 1, &meta, &opts).unwrap();
        let mut slot = pool.acquire();

        let outcome = slot.run_specs(&[], &["src/a.test.ts".to_string()]).unwrap();
        assert!(
            outcome.ok,
            "unexpected custom runner failures: {:?}",
            outcome.failures
        );
        assert_eq!(outcome.passed_tests, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
