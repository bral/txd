use crate::cow::clone_path_cow;
use crate::git_tree::head_commit_sha;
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

pub struct SlotWorker {
    pub slot_id: usize,
    pub repo_dir: PathBuf,
    pub db_path: PathBuf,
    pub sock_path: PathBuf,
    pub base_head: String,
    pub dirty_paths: Vec<PathBuf>,
    _lock_file: File,
    child: Child,
}

impl SlotWorker {
    pub fn spawn(live_repo: &Path, slots_root: &Path, slot_id: usize) -> Result<Self, String> {
        let slot_dir = slots_root.join(format!("slot_{slot_id}"));
        fs::create_dir_all(&slot_dir).map_err(|e| e.to_string())?;

        // Bind slot lifetime to kernel flock(2) so SIGKILL auto-releases the lock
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

        // Place worker inside `repo_dir/.git/` so ESM static `import "vitest/node"` resolves
        // `repo_dir/node_modules` before top-level code executes, without dirtying working tree.
        let worker_script = repo_dir.join(".git/txd_vitest_worker.mjs");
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

        // Wait until Unix socket is listening (warm Vite graph ready)
        let deadline = Instant::now() + Duration::from_secs(15);
        while !sock_path.exists() {
            if let Ok(Some(status)) = child.try_wait() {
                let mut err_s = String::new();
                if let Some(mut se) = child.stderr.take() {
                    use std::io::Read;
                    let _ = se.read_to_string(&mut err_s);
                }
                return Err(format!("vitest slot {slot_id} exited early ({status}): {err_s}"));
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                return Err(format!("warm vitest slot {slot_id} timed out waiting for socket"));
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        Ok(Self {
            slot_id,
            repo_dir,
            db_path,
            sock_path,
            base_head: head_commit_sha(live_repo),
            dirty_paths: Vec::new(),
            _lock_file: lock_file,
            child,
        })
    }

    /// Resets any leftover files from the previous transaction on this slot, writes candidate edits,
    /// resets isolated SQLite DB, and executes ONLY affected specs in the warm Vitest graph.
    pub fn prepare_and_run_specs(
        &mut self,
        live_repo: &Path,
        edits: &[(PathBuf, String)],
        affected_specs: &[String],
    ) -> Result<SpecRunOutcome, String> {
        let mut invalidated: Vec<String> = Vec::new();

        // If live_repo HEAD moved (e.g. previous promotion committed), sync base files cleanly
        let current_head = head_commit_sha(live_repo);
        if current_head != self.base_head {
            sync_source_tree_cow(live_repo, &self.repo_dir, &mut invalidated)?;
            self.base_head = current_head;
            self.dirty_paths.clear();
        } else {
            // Restore only files dirtied by the prior transaction on this slot (<0.5ms)
            for prev in self.dirty_paths.drain(..) {
                let live_file = live_repo.join(&prev);
                let slot_file = self.repo_dir.join(&prev);
                if live_file.exists() {
                    clone_path_cow(&live_file, &slot_file).map_err(|e| e.to_string())?;
                } else {
                    let _ = fs::remove_file(&slot_file);
                }
                invalidated.push(prev.to_string_lossy().replace('\\', "/"));
            }
        }

        // Reset isolated SQLite DB (CoW clone from seed if present, else fresh empty DB)
        let seed_db = live_repo.join("data/seed.sqlite");
        if seed_db.exists() {
            clone_path_cow(&seed_db, &self.db_path).map_err(|e| e.to_string())?;
        } else {
            let _ = fs::remove_file(&self.db_path);
        }

        // Write candidate formatted edits into this isolated slot workspace
        for (rel, content) in edits {
            let dst = self.repo_dir.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::write(&dst, content).map_err(|e| e.to_string())?;
            self.dirty_paths.push(rel.clone());
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            if !invalidated.contains(&rel_s) {
                invalidated.push(rel_s);
            }
        }

        if affected_specs.is_empty() {
            return Ok(SpecRunOutcome {
                ok: true,
                passed_tests: 0,
                failures: Vec::new(),
            });
        }

        let mut stream =
            UnixStream::connect(&self.sock_path).map_err(|e| format!("slot socket connect: {e}"))?;
        let req = json!({
            "cmd": "run",
            "invalidated": invalidated,
            "specs": affected_specs
        });
        writeln!(stream, "{req}").map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;

        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).map_err(|e| e.to_string())?;
        let parsed: serde_json::Value =
            serde_json::from_str(resp_line.trim()).map_err(|e| format!("bad worker json: {e}"))?;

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
        if let Ok(mut stream) = UnixStream::connect(&self.sock_path) {
            let _ = writeln!(stream, r#"{{"cmd":"shutdown"}}"#);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn sync_source_tree_cow(
    live_repo: &Path,
    slot_repo: &Path,
    invalidated: &mut Vec<String>,
) -> Result<(), String> {
    for sub in ["src", "tests"] {
        let src_dir = live_repo.join(sub);
        let dst_dir = slot_repo.join(sub);
        if src_dir.exists() {
            clone_path_cow(&src_dir, &dst_dir).map_err(|e| e.to_string())?;
            collect_rel_files(slot_repo, &dst_dir, invalidated);
        }
    }
    // Sync `.git/index` and `.git/HEAD` + refs so sandbox write-tree sees current base commit
    for g in ["HEAD", "index", "packed-refs"] {
        let gs = live_repo.join(".git").join(g);
        let gd = slot_repo.join(".git").join(g);
        if gs.exists() {
            let _ = clone_path_cow(&gs, &gd);
        }
    }
    let refs_src = live_repo.join(".git/refs");
    let refs_dst = slot_repo.join(".git/refs");
    if refs_src.exists() {
        let _ = clone_path_cow(&refs_src, &refs_dst);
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

/// Bounded CPU/RAM Governor Pool: N parallel agent requests safely multiplex onto K warm slots
/// without ever spawning 30+ competing Node processes or colliding on SQLite/Postgres databases.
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
    pub fn new(live_repo: &Path, slots_root: &Path, count: usize) -> Result<Self, String> {
        // Spawn slots concurrently so 2-4 slots warm up in ~1.2s wall-clock total
        let mut handles = Vec::new();
        for slot_id in 1..=count {
            let lr = live_repo.to_path_buf();
            let sr = slots_root.to_path_buf();
            handles.push(std::thread::spawn(move || SlotWorker::spawn(&lr, &sr, slot_id)));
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
