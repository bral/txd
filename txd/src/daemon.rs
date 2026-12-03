use crate::cow::promote_files_atomic;
use crate::db::{SpecAssertion, StateDb, SymbolLock};
use crate::git_tree::{
    commit_sandbox_to_branch, compute_lockfile_hash, compute_sandbox_tree_sha,
};
use crate::spec_index::index_repository;
use crate::warm_ts::WarmTsServer;
use crate::warm_vitest::SlotPool;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

/// Simple counting semaphore to cap concurrent OS subprocesses (e.g. Biome formatters)
/// during massive 100+ agent swarm bursts.
pub struct CountingSemaphore {
    avail: Mutex<usize>,
    cv: Condvar,
}

pub struct SemPermit<'a>(&'a CountingSemaphore);

impl<'a> Drop for SemPermit<'a> {
    fn drop(&mut self) {
        let mut g = self.0.avail.lock().unwrap();
        *g += 1;
        self.0.cv.notify_one();
    }
}

impl CountingSemaphore {
    pub fn new(max: usize) -> Self {
        Self {
            avail: Mutex::new(max),
            cv: Condvar::new(),
        }
    }

    pub fn acquire(&self) -> SemPermit<'_> {
        let mut g = self.avail.lock().unwrap();
        while *g == 0 {
            g = self.cv.wait(g).unwrap();
        }
        *g -= 1;
        SemPermit(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEdit {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Shutdown,
    Prepare {
        paths: Vec<String>,
    },
    LockSymbol {
        path: String,
        symbol: String,
        agent_id: String,
    },
    ReleaseLocks {
        agent_id: String,
    },
    Apply {
        edits: Vec<FileEdit>,
        branch: Option<String>,
        message: Option<String>,
        agent_id: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrepareResponse {
    pub elapsed_ms: f64,
    pub target_exports: Vec<(String, String, String)>,
    pub affected_sources: Vec<String>,
    pub affected_specs: Vec<String>,
    pub spec_invariants: Vec<SpecAssertion>,
    pub active_locks: Vec<SymbolLock>,
    pub files: Vec<FileEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyTimings {
    pub format_ms: f64,
    pub typecheck_ms: f64,
    pub specs_ms: f64,
    pub git_receipt_ms: f64,
    pub total_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyResponse {
    pub ok: bool,
    pub stage_failed: Option<String>,
    pub errors: Vec<String>,
    pub slot_used: usize,
    pub affected_specs_run: Vec<String>,
    pub passed_tests: usize,
    pub tree_sha: Option<String>,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
    pub formatted_files: Vec<FileEdit>,
    pub timings: ApplyTimings,
}

pub struct DaemonState {
    pub repo_root: PathBuf,
    pub db: Mutex<StateDb>,
    pub lockfile_sha: String,
    pub ts: Mutex<WarmTsServer>,
    pub slots: SlotPool,
    pub fmt_sem: CountingSemaphore,
    pub promote_lock: Mutex<()>,
    pub shutdown: AtomicBool,
}

pub fn sock_path_for_repo(repo_root: &Path) -> PathBuf {
    // Keep Unix socket path <104 bytes (Darwin sockaddr_un SUN_LEN limit) regardless of repo path depth
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let repo_hash = &blake3::hash(repo_root.to_string_lossy().as_bytes()).to_hex()[..12];
    PathBuf::from(home)
        .join(".txd/socks")
        .join(format!("{repo_hash}.sock"))
}

pub fn db_path_for_repo(repo_root: &Path) -> PathBuf {
    repo_root.join(".git/info/txd/index.sqlite")
}

pub fn slots_root_for_repo(repo_root: &Path) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/Users/shared".to_string());
    let repo_hash = &blake3::hash(repo_root.to_string_lossy().as_bytes()).to_hex()[..12];
    PathBuf::from(home).join(".txd/slots").join(repo_hash)
}

pub fn run_daemon(repo_root: &Path, slot_count: usize) -> Result<(), String> {
    let db_path = db_path_for_repo(repo_root);
    let db = StateDb::open(&db_path)?;
    index_repository(repo_root, &db)?;

    let sock_path = sock_path_for_repo(repo_root);
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    if let Some(p) = sock_path.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }

    let slots_root = slots_root_for_repo(repo_root);
    let ts_root = repo_root.to_path_buf();
    let ts_handle = std::thread::spawn(move || WarmTsServer::spawn_and_warm(&ts_root));
    let slots = SlotPool::new(repo_root, &slots_root, slot_count)?;
    let ts = ts_handle
        .join()
        .map_err(|_| "tsserver warm thread panicked".to_string())??;

    let state = Arc::new(DaemonState {
        repo_root: repo_root.to_path_buf(),
        db: Mutex::new(db),
        lockfile_sha: compute_lockfile_hash(repo_root),
        ts: Mutex::new(ts),
        slots,
        fmt_sem: CountingSemaphore::new(8),
        promote_lock: Mutex::new(()),
        shutdown: AtomicBool::new(false),
    });

    let listener = UnixListener::bind(&sock_path).map_err(|e| format!("bind sock: {e}"))?;
    eprintln!(
        "[txd] ready on {} ({} warm CoW slots + warm tsserver)",
        sock_path.display(),
        slot_count
    );

    for stream in listener.incoming() {
        match stream {
            Ok(conn) => {
                let st = Arc::clone(&state);
                let sp = sock_path.clone();
                std::thread::spawn(move || {
                    handle_client(conn, &st, &sp);
                });
            }
            Err(_) => break,
        }
        if state.shutdown.load(Ordering::Relaxed) {
            break;
        }
    }
    let _ = fs::remove_file(&sock_path);
    Ok(())
}

/// Connects to `daemon.sock` with micro-backoff retry when >128 simultaneous swarm threads
/// transiently saturate Darwin's `kern.ipc.somaxconn = 128` listen queue.
pub fn send_request(repo_root: &Path, req: &DaemonRequest) -> Result<serde_json::Value, String> {
    let sock = sock_path_for_repo(repo_root);
    let mut last_err = String::new();
    let mut stream_opt = None;

    for attempt in 0..60u64 {
        match UnixStream::connect(&sock) {
            Ok(s) => {
                stream_opt = Some(s);
                break;
            }
            Err(e) => {
                last_err = e.to_string();
                let retryable = sock.exists()
                    && matches!(
                        e.kind(),
                        ErrorKind::ConnectionRefused
                            | ErrorKind::WouldBlock
                            | ErrorKind::AddrNotAvailable
                            | ErrorKind::TimedOut
                    );
                if !retryable {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1 + (attempt % 5)));
            }
        }
    }

    let mut stream = stream_opt.ok_or_else(|| {
        format!(
            "txd daemon not reachable at {} ({last_err}) — start with `txd daemon`",
            sock.display()
        )
    })?;

    let line = serde_json::to_string(req).map_err(|e| e.to_string())?;
    writeln!(stream, "{line}").map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).map_err(|e| e.to_string())?;
    serde_json::from_str(resp.trim()).map_err(|e| format!("invalid daemon JSON: {e}"))
}

fn handle_client(mut stream: UnixStream, state: &Arc<DaemonState>, sock_path: &Path) {
    let mut line = String::new();
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
        return;
    }

    let req: DaemonRequest = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(stream, r#"{{"error":"{e}"}}"#);
            return;
        }
    };

    match req {
        DaemonRequest::Ping => {
            let _ = writeln!(stream, r#"{{"pong":true}}"#);
        }
        DaemonRequest::Shutdown => {
            state.shutdown.store(true, Ordering::Relaxed);
            let _ = writeln!(stream, r#"{{"shutting_down":true}}"#);
            let _ = UnixStream::connect(sock_path);
        }
        DaemonRequest::Prepare { paths } => match execute_prepare(state, &paths) {
            Ok(resp) => {
                let _ = write_json(&mut stream, &resp);
            }
            Err(e) => {
                let _ = write_json(&mut stream, &serde_json::json!({ "error": e }));
            }
        },
        DaemonRequest::LockSymbol {
            path,
            symbol,
            agent_id,
        } => {
            let res = state
                .db
                .lock()
                .unwrap()
                .acquire_symbol_lock(&path, &symbol, &agent_id);
            match res {
                Ok(None) => {
                    let _ = writeln!(stream, r#"{{"acquired":true}}"#);
                }
                Ok(Some(conflict)) => {
                    let _ = write_json(
                        &mut stream,
                        &serde_json::json!({ "acquired": false, "conflict": conflict }),
                    );
                }
                Err(e) => {
                    let _ = write_json(&mut stream, &serde_json::json!({ "error": e }));
                }
            }
        }
        DaemonRequest::ReleaseLocks { agent_id } => {
            let _ = state.db.lock().unwrap().release_agent_locks(&agent_id);
            let _ = writeln!(stream, r#"{{"released":true}}"#);
        }
        DaemonRequest::Apply {
            edits,
            branch,
            message,
            agent_id,
        } => {
            let resp = execute_apply(
                state,
                edits,
                branch.as_deref(),
                message.as_deref(),
                agent_id.as_deref(),
            );
            let _ = write_json(&mut stream, &resp);
        }
    }
}

fn write_json<T: Serialize>(stream: &mut UnixStream, val: &T) -> std::io::Result<()> {
    let s = serde_json::to_string(val).unwrap_or_else(|_| r#"{"error":"serialize"}"#.to_string());
    writeln!(stream, "{s}")?;
    stream.flush()
}

pub fn execute_prepare(state: &DaemonState, paths: &[String]) -> Result<PrepareResponse, String> {
    let t0 = Instant::now();
    let (affected_sources, affected_specs, spec_invariants, active_locks, target_exports) = {
        let db = state.db.lock().unwrap();
        let (affected_sources, affected_specs) = db.transitive_dependents(paths)?;
        let spec_invariants = db.assertions_for_specs(&affected_specs)?;
        let active_locks = db.locks_for_paths(&affected_sources)?;

        let mut target_exports = Vec::new();
        for src in &affected_sources {
            for (sym, sig) in db.exports_for_file(src)? {
                target_exports.push((src.clone(), sym, sig));
            }
        }
        (
            affected_sources,
            affected_specs,
            spec_invariants,
            active_locks,
            target_exports,
        )
    };

    let mut files = Vec::new();
    for p in paths {
        let abs = state.repo_root.join(p);
        if let Ok(content) = fs::read_to_string(&abs) {
            files.push(FileEdit {
                path: p.clone(),
                content,
            });
        }
    }

    Ok(PrepareResponse {
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        target_exports,
        affected_sources,
        affected_specs,
        spec_invariants,
        active_locks,
        files,
    })
}

fn execute_apply(
    state: &DaemonState,
    edits: Vec<FileEdit>,
    branch: Option<&str>,
    message: Option<&str>,
    agent_id: Option<&str>,
) -> ApplyResponse {
    let total_t0 = Instant::now();

    // 1. Bounded Biome AST formatting (capped via fmt_sem so 128 agents never fork-bomb OS)
    let fmt_t0 = Instant::now();
    let mut formatted_pairs: Vec<(PathBuf, String)> = Vec::with_capacity(edits.len());
    let mut formatted_files: Vec<FileEdit> = Vec::with_capacity(edits.len());

    {
        let _permit = state.fmt_sem.acquire();
        for edit in edits {
            let formatted = format_with_biome(&state.repo_root, &edit.path, &edit.content)
                .unwrap_or(edit.content);
            formatted_pairs.push((PathBuf::from(&edit.path), formatted.clone()));
            formatted_files.push(FileEdit {
                path: edit.path,
                content: formatted,
            });
        }
    }
    let format_ms = fmt_t0.elapsed().as_secs_f64() * 1000.0;

    // 2. Discover transitive reverse-import cone (callers + affected specs) in <0.2ms
    let seed_paths: Vec<String> = formatted_files.iter().map(|f| f.path.clone()).collect();
    let (affected_sources, affected_specs) = match state
        .db
        .lock()
        .unwrap()
        .transitive_dependents(&seed_paths)
    {
        Ok(pair) => pair,
        Err(e) => {
            return fail_apply("spec_graph", vec![e], 0, format_ms, 0.0, 0.0, total_t0);
        }
    };

    // 3. Synchronous structural guardrail rules (<0.5ms)
    let guardrail_errors = check_compiled_guardrails(&formatted_files);
    if !guardrail_errors.is_empty() {
        return fail_apply(
            "guardrails",
            guardrail_errors,
            0,
            format_ms,
            0.0,
            0.0,
            total_t0,
        );
    }

    // 4. Warm tsserver semantic + syntactic typecheck across edits + callers
    let ts_t0 = Instant::now();
    let mut check_cone = affected_sources.clone();
    check_cone.extend(affected_specs.clone());
    let ts_errors = {
        let mut ts = state.ts.lock().unwrap();
        match ts.check_in_memory(&formatted_pairs, &check_cone) {
            Ok(errs) => errs,
            Err(e) => vec![e],
        }
    };
    let typecheck_ms = ts_t0.elapsed().as_secs_f64() * 1000.0;

    if !ts_errors.is_empty() {
        return fail_apply(
            "typecheck",
            ts_errors,
            0,
            format_ms,
            typecheck_ms,
            0.0,
            total_t0,
        );
    }

    // 5. Acquire bounded isolated CoW Slot + run ONLY affected specs in warm Vitest
    let spec_t0 = Instant::now();
    let mut slot = state.slots.acquire();
    let slot_used = slot.slot_id;
    let spec_res = slot.prepare_and_run_specs(&state.repo_root, &formatted_pairs, &affected_specs);
    let specs_ms = spec_t0.elapsed().as_secs_f64() * 1000.0;

    let outcome = match spec_res {
        Ok(o) => o,
        Err(e) => {
            return fail_apply(
                "specs_runner",
                vec![e],
                slot_used,
                format_ms,
                typecheck_ms,
                specs_ms,
                total_t0,
            );
        }
    };

    if !outcome.ok {
        return fail_apply(
            "specs",
            outcome.failures,
            slot_used,
            format_ms,
            typecheck_ms,
            specs_ms,
            total_t0,
        );
    }

    // 6. Compute TreeSHA, record cryptographic receipt in SQLite, and promote OR write branch ref
    let git_t0 = Instant::now();
    let touched_paths: Vec<PathBuf> = formatted_pairs.iter().map(|(p, _)| p.clone()).collect();

    let (tree_sha, commit_sha) = {
        let _guard = state.promote_lock.lock().unwrap();
        if let Some(br) = branch {
            let msg = message.unwrap_or("feat: verified agent transaction");
            match commit_sandbox_to_branch(
                &slot.repo_dir,
                &state.repo_root,
                &touched_paths,
                br,
                msg,
            ) {
                Ok((t_sha, c_sha)) => (t_sha, Some(c_sha)),
                Err(e) => {
                    return fail_apply(
                        "git_branch",
                        vec![e],
                        slot_used,
                        format_ms,
                        typecheck_ms,
                        specs_ms,
                        total_t0,
                    );
                }
            }
        } else {
            let t_sha = match compute_sandbox_tree_sha(&slot.repo_dir, &touched_paths) {
                Ok(s) => s,
                Err(e) => {
                    return fail_apply(
                        "git_tree",
                        vec![e],
                        slot_used,
                        format_ms,
                        typecheck_ms,
                        specs_ms,
                        total_t0,
                    );
                }
            };
            if let Err(e) = promote_files_atomic(&slot.repo_dir, &state.repo_root, &touched_paths) {
                return fail_apply(
                    "promote",
                    vec![e.to_string()],
                    slot_used,
                    format_ms,
                    typecheck_ms,
                    specs_ms,
                    total_t0,
                );
            }
            if let Ok(mut ts) = state.ts.lock() {
                let _ = ts.reload_disk_files(&touched_paths);
            }
            {
                let db = state.db.lock().unwrap();
                let _ = index_repository(&state.repo_root, &db);
            }
            (t_sha, None)
        }
    };

    {
        let db = state.db.lock().unwrap();
        let _ = db.record_receipt(&tree_sha, &state.lockfile_sha, affected_specs.len());
        if let Some(aid) = agent_id {
            let _ = db.release_agent_locks(aid);
        }
    }

    let git_receipt_ms = git_t0.elapsed().as_secs_f64() * 1000.0;
    let total_ms = total_t0.elapsed().as_secs_f64() * 1000.0;

    ApplyResponse {
        ok: true,
        stage_failed: None,
        errors: Vec::new(),
        slot_used,
        affected_specs_run: affected_specs,
        passed_tests: outcome.passed_tests,
        tree_sha: Some(tree_sha),
        commit_sha,
        branch: branch.map(String::from),
        formatted_files,
        timings: ApplyTimings {
            format_ms,
            typecheck_ms,
            specs_ms,
            git_receipt_ms,
            total_ms,
        },
    }
}

fn fail_apply(
    stage: &str,
    errors: Vec<String>,
    slot_used: usize,
    format_ms: f64,
    typecheck_ms: f64,
    specs_ms: f64,
    total_t0: Instant,
) -> ApplyResponse {
    ApplyResponse {
        ok: false,
        stage_failed: Some(stage.to_string()),
        errors,
        slot_used,
        affected_specs_run: Vec::new(),
        passed_tests: 0,
        tree_sha: None,
        commit_sha: None,
        branch: None,
        formatted_files: Vec::new(),
        timings: ApplyTimings {
            format_ms,
            typecheck_ms,
            specs_ms,
            git_receipt_ms: 0.0,
            total_ms: total_t0.elapsed().as_secs_f64() * 1000.0,
        },
    }
}

fn format_with_biome(repo_root: &Path, rel_path: &str, content: &str) -> Option<String> {
    let mut child = Command::new("biome")
        .current_dir(repo_root)
        .args(["format", "--stdin-file-path", rel_path])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(content.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    if out.status.success() && !out.stdout.is_empty() {
        String::from_utf8(out.stdout).ok()
    } else {
        None
    }
}

fn check_compiled_guardrails(edits: &[FileEdit]) -> Vec<String> {
    let mut errs = Vec::new();
    for edit in edits {
        if edit.path.starts_with("src/billing/") && edit.content.contains("db/client") {
            errs.push(format!(
                "{}: [ARCH_BOUNDARY] src/billing/* must remain pure domain math; do not import db/client directly",
                edit.path
            ));
        }
        if edit.path.starts_with("src/billing/") && edit.content.contains("parseFloat(") {
            errs.push(format!(
                "{}: [MONEY_SAFETY] integer cents required in src/billing/*; parseFloat() is forbidden",
                edit.path
            ));
        }
    }
    errs
}
