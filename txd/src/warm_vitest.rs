use crate::cow::clone_path_cow;
use crate::git_tree::{DirtyWorktreePaths, GitPaths, head_commit_sha, list_worktree_dirty_paths};
use crate::spec_index::WorkspaceTestMeta;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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
        vitest.invalidateFile(path.resolve(slotRoot, rel));
      }
      const specs = await vitest.globTestSpecifications(msg.specs || []);
      if (specs.length > 0) {
        await vitest.rerunTestSpecifications(specs, false);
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

      for (const file of vitest.state.getFiles()) {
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
}

pub struct SlotWorker {
    pub slot_id: usize,
    pub slot_dir: PathBuf,
    pub repo_dir: PathBuf,
    pub db_path: PathBuf,
    pub base_head: String,
    pub dirty_paths: Vec<PathBuf>,
    _lock_file: File,
    backend: RunnerBackend,
}

impl SlotWorker {
    pub fn spawn(
        live_repo: &Path,
        slots_root: &Path,
        slot_id: usize,
        meta: &WorkspaceTestMeta,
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
        clone_path_cow(live_repo, &repo_dir)
            .map_err(|e| format!("APFS clonefile failed for slot {slot_id}: {e}"))?;

        let db_path = repo_dir.join("data/slot_test.sqlite");
        let _ = fs::remove_file(&db_path);

        let backend = if meta.is_bun_runner {
            RunnerBackend::Bun { meta: meta.clone() }
        } else {
            // Place worker inside `node_modules/.cache/` (NEVER `.git/`, which is a plain file
            // inside `git worktree` checkouts!) so ESM static `import "vitest/node"` resolves cleanly.
            let cache_dir = repo_dir.join("node_modules/.cache");
            fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;
            let worker_script = cache_dir.join("txd_vitest_worker.mjs");
            fs::write(&worker_script, VITEST_WORKER_MJS).map_err(|e| e.to_string())?;

            let sock_path = slot_dir.join("v.sock");
            let _ = fs::remove_file(&sock_path);

            let port = 3100 + slot_id;
            let mut child = Command::new("node")
                .arg(&worker_script)
                .arg(&sock_path)
                .arg(&repo_dir)
                .arg(&db_path)
                .arg(port.to_string())
                .current_dir(&repo_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("failed to spawn warm vitest slot {slot_id}: {e}"))?;

            let deadline = Instant::now() + Duration::from_secs(15);
            while !sock_path.exists() {
                if let Ok(Some(status)) = child.try_wait() {
                    let mut err_s = String::new();
                    if let Some(mut se) = child.stderr.take() {
                        use std::io::Read;
                        let _ = se.read_to_string(&mut err_s);
                    }
                    return Err(format!(
                        "vitest slot {slot_id} exited early ({status}): {err_s}"
                    ));
                }
                if Instant::now() > deadline {
                    let _ = child.kill();
                    return Err(format!(
                        "warm vitest slot {slot_id} timed out waiting for socket"
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            RunnerBackend::Vitest { sock_path, child }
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
            _lock_file: lock_file,
            backend,
        })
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

        match &self.backend {
            RunnerBackend::Vitest { sock_path, .. } => {
                let mut stream = UnixStream::connect(sock_path)
                    .map_err(|e| format!("slot socket connect: {e}"))?;
                let req = json!({
                    "cmd": "run",
                    "invalidated": invalidated,
                    "specs": active_specs
                });
                writeln!(stream, "{req}").map_err(|e| e.to_string())?;
                stream.flush().map_err(|e| e.to_string())?;

                let mut reader = BufReader::new(stream);
                let mut resp_line = String::new();
                reader.read_line(&mut resp_line).map_err(|e| e.to_string())?;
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
            RunnerBackend::Bun { meta } => run_bun_specs(&self.repo_dir, meta, &active_specs),
        }
    }
}

impl Drop for SlotWorker {
    fn drop(&mut self) {
        if let RunnerBackend::Vitest { sock_path, child } = &mut self.backend {
            if let Ok(mut stream) = UnixStream::connect(sock_path) {
                let _ = writeln!(stream, r#"{{"cmd":"shutdown"}}"#);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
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
) -> Result<SpecRunOutcome, String> {
    #[derive(Clone)]
    struct BunJob {
        label: String,
        cwd: PathBuf,
        args: Vec<String>,
    }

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
            "90000".to_string(),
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
            "90000".to_string(),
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

    // Run isolated & workspace jobs in bounded parallel chunks of 6 so each isolated suite gets a
    // 100% fresh process (zero WASM mock leakage) without overloading laptop cores!
    let mut failures = Vec::new();
    let mut passed_runs = 0usize;

    for chunk in jobs.chunks(6) {
        let mut handles = Vec::new();
        for job in chunk.iter().cloned() {
            handles.push(std::thread::spawn(move || {
                let mut cmd = Command::new("bun");
                cmd.args(&job.args)
                    .current_dir(&job.cwd)
                    .env("NODE_ENV", "test")
                    .stdin(Stdio::null());
                for (k, _) in std::env::vars() {
                    if k.starts_with("GIT_") {
                        cmd.env_remove(k);
                    }
                }
                let out = cmd.output();
                (job.label, out)
            }));
        }

        for h in handles {
            let (label, res) = h.join().map_err(|_| "bun test worker panicked".to_string())?;
            match res {
                Ok(out) if out.status.success() => {
                    passed_runs += 1;
                }
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let tail: String = stderr
                        .lines()
                        .chain(stdout.lines())
                        .rev()
                        .take(12)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<Vec<_>>()
                        .join("\n");
                    failures.push(format!("{label} failed:\n{tail}"));
                }
                Err(e) => {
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
    pub fn new(
        live_repo: &Path,
        slots_root: &Path,
        count: usize,
        meta: &WorkspaceTestMeta,
    ) -> Result<Self, String> {
        let mut handles = Vec::new();
        for slot_id in 1..=count {
            let lr = live_repo.to_path_buf();
            let sr = slots_root.to_path_buf();
            let m = meta.clone();
            handles.push(std::thread::spawn(move || {
                SlotWorker::spawn(&lr, &sr, slot_id, &m)
            }));
        }
        let mut workers = Vec::with_capacity(count);
        for h in handles {
            let w = h.join().map_err(|_| "slot spawn thread panicked".to_string())??;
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
