use crate::cow::promote_mutations_atomic;
use crate::db::{SpecAssertion, StateDb, SymbolLock};
use crate::git_tree::{
    DirtyWorktreePaths, GitPaths, commit_sandbox_to_branch, compute_lockfile_hash,
    compute_sandbox_tree_sha, list_worktree_dirty_paths,
};
use crate::invariants::{InvariantEngine, InvariantGuidance};
use crate::spec_index::{
    WorkspaceTestMeta, compute_impact_plan, discover_workspace_meta, index_repository,
};
use crate::warm_ts::{WarmTsServer, maybe_run_route_typegen};
use crate::warm_vitest::SlotPool;
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
pub struct HunkPatch {
    pub old: String,
    pub new: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileEdit {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub patches: Vec<HunkPatch>,
    #[serde(default)]
    pub delete: bool,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormattedFile {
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
    pub invariant_guidance: InvariantGuidance,
    pub files: Vec<FormattedFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyTimings {
    pub lint_ms: f64,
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
    pub verified_stages: Vec<String>,
    pub affected_specs_run: Vec<String>,
    pub passed_tests: usize,
    pub tree_sha: Option<String>,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
    pub formatted_files: Vec<FormattedFile>,
    pub deleted_files: Vec<String>,
    pub timings: ApplyTimings,
}

pub struct DaemonState {
    pub git_paths: GitPaths,
    pub db: Mutex<StateDb>,
    pub invariants: InvariantEngine,
    pub ws_meta: WorkspaceTestMeta,
    pub eslint_matcher: Option<GlobSet>,
    pub lockfile_sha: String,
    pub ts: Mutex<WarmTsServer>,
    pub slots: SlotPool,
    pub fmt_sem: CountingSemaphore,
    pub promote_lock: Mutex<()>,
    pub shutdown: AtomicBool,
}

pub fn sock_path_for_repo(worktree_root: &Path) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let repo_hash = &blake3::hash(worktree_root.to_string_lossy().as_bytes()).to_hex()[..12];
    PathBuf::from(home)
        .join(".txd/socks")
        .join(format!("{repo_hash}.sock"))
}

pub fn slots_root_for_repo(worktree_root: &Path) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/Users/shared".to_string());
    let repo_hash = &blake3::hash(worktree_root.to_string_lossy().as_bytes()).to_hex()[..12];
    PathBuf::from(home).join(".txd/slots").join(repo_hash)
}

pub fn run_daemon(git_paths: &GitPaths, slot_count: usize) -> Result<(), String> {
    let repo_root = git_paths.worktree_root.as_path();
    let db = StateDb::open(git_paths)?;
    index_repository(repo_root, &db)?;

    let invariants = InvariantEngine::load(repo_root);
    let ws_meta = discover_workspace_meta(repo_root);
    let eslint_matcher = build_eslint_matcher(repo_root);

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
    let slots = SlotPool::new(repo_root, &slots_root, slot_count, &ws_meta)?;
    let ts = ts_handle
        .join()
        .map_err(|_| "tsserver warm thread panicked".to_string())??;

    let state = Arc::new(DaemonState {
        git_paths: git_paths.clone(),
        db: Mutex::new(db),
        invariants,
        ws_meta: ws_meta.clone(),
        eslint_matcher,
        lockfile_sha: compute_lockfile_hash(repo_root),
        ts: Mutex::new(ts),
        slots,
        fmt_sem: CountingSemaphore::new(8),
        promote_lock: Mutex::new(()),
        shutdown: AtomicBool::new(false),
    });

    let listener = UnixListener::bind(&sock_path).map_err(|e| format!("bind sock: {e}"))?;
    eprintln!(
        "[txd] ready on {} ({} {} CoW slots + multi-tsconfig tsserver)",
        sock_path.display(),
        slot_count,
        if ws_meta.is_bun_runner { "bun" } else { "vitest" }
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

pub fn send_request(worktree_root: &Path, req: &DaemonRequest) -> Result<serde_json::Value, String> {
    // Auto-start background `txd daemon` on first `Prepare` / `Apply` / `LockSymbol` if not running!
    let sock = sock_path_for_repo(worktree_root);
    let can_autostart = !matches!(req, DaemonRequest::Ping | DaemonRequest::Shutdown);
    if can_autostart && UnixStream::connect(&sock).is_err() {
        spawn_detached_daemon(worktree_root)?;
    }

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

fn spawn_detached_daemon(worktree_root: &Path) -> Result<(), String> {
    let sock = sock_path_for_repo(worktree_root);
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let _child = Command::new(exe)
        .args([
            "daemon",
            "--repo",
            &worktree_root.to_string_lossy(),
            "--slots",
            "2",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to auto-start txd daemon: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        if sock.exists() && UnixStream::connect(&sock).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("timed out waiting for auto-started txd daemon".to_string())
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
    let repo_root = state.git_paths.worktree_root.as_path();

    let (impact, spec_invariants, active_locks, target_exports) = {
        let db = state.db.lock().unwrap();
        let impact = compute_impact_plan(&db, &state.ws_meta, paths)?;
        let spec_invariants = db.assertions_for_specs(&impact.affected_specs)?;
        let active_locks = db.locks_for_paths(&impact.affected_sources)?;

        let mut target_exports = Vec::new();
        for src in &impact.affected_sources {
            for (sym, sig) in db.exports_for_file(src)? {
                target_exports.push((src.clone(), sym, sig));
            }
        }
        (impact, spec_invariants, active_locks, target_exports)
    };

    let invariant_guidance = state.invariants.prepare_guidance(paths);

    let mut files = Vec::new();
    for p in paths {
        let abs = repo_root.join(p);
        if let Ok(content) = fs::read_to_string(&abs) {
            files.push(FormattedFile {
                path: p.clone(),
                content,
            });
        }
    }

    Ok(PrepareResponse {
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        target_exports,
        affected_sources: impact.affected_sources,
        affected_specs: impact.affected_specs,
        spec_invariants,
        active_locks,
        invariant_guidance,
        files,
    })
}

fn resolve_mutations(
    repo_root: &Path,
    edits: Vec<FileEdit>,
) -> Result<(Vec<(String, String)>, Vec<String>), String> {
    let mut virtual_fs: BTreeMap<String, String> = BTreeMap::new();
    let mut deleted_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for edit in edits {
        // 1. Rename / Move (`from` -> `to` or `path`)
        if let Some(src_raw) = edit.from {
            let src = src_raw.trim_start_matches("./").to_string();
            let dst = edit
                .to
                .or_else(|| {
                    if edit.path.is_empty() {
                        None
                    } else {
                        Some(edit.path)
                    }
                })
                .ok_or_else(|| format!("rename from '{src}' missing 'to' destination path"))?
                .trim_start_matches("./")
                .to_string();

            let mut base_text = if let Some(mem) = virtual_fs.remove(&src) {
                mem
            } else {
                fs::read_to_string(repo_root.join(&src))
                    .map_err(|e| format!("rename source '{src}' not found: {e}"))?
            };
            deleted_set.insert(src);
            deleted_set.remove(&dst);

            if let Some(full) = edit.content {
                base_text = full;
            }
            for (idx, patch) in edit.patches.iter().enumerate() {
                let count = base_text.matches(&patch.old).count();
                if count == 0 {
                    return Err(format!(
                        "{dst} (renamed): patch hunk #{} `old` snippet not found",
                        idx + 1
                    ));
                }
                if count > 1 {
                    return Err(format!(
                        "{dst} (renamed): patch hunk #{} `old` matched {count} locations — include 2-3 context lines to disambiguate",
                        idx + 1
                    ));
                }
                base_text = base_text.replacen(&patch.old, &patch.new, 1);
            }
            virtual_fs.insert(dst, base_text);
            continue;
        }

        let target = edit.path.trim_start_matches("./").to_string();
        if target.is_empty() {
            return Err("FileEdit missing `path`".to_string());
        }

        // 2. Delete (`delete: true`)
        if edit.delete {
            virtual_fs.remove(&target);
            deleted_set.insert(target);
            continue;
        }

        // 3. Patch Hunks (`patches: [{ old, new }]`)
        if !edit.patches.is_empty() {
            let mut buf = if let Some(mem) = virtual_fs.get(&target) {
                mem.clone()
            } else {
                fs::read_to_string(repo_root.join(&target))
                    .map_err(|e| format!("cannot patch '{target}': {e}"))?
            };
            for (idx, patch) in edit.patches.iter().enumerate() {
                let count = buf.matches(&patch.old).count();
                if count == 0 {
                    return Err(format!(
                        "{target}: patch hunk #{} target snippet not found — re-call tx_prepare for latest file text",
                        idx + 1
                    ));
                }
                if count > 1 {
                    return Err(format!(
                        "{target}: patch hunk #{} matched {count} locations — include 2-3 surrounding context lines in `old`",
                        idx + 1
                    ));
                }
                buf = buf.replacen(&patch.old, &patch.new, 1);
            }
            deleted_set.remove(&target);
            virtual_fs.insert(target, buf);
            continue;
        }

        // 4. Full File Content (`content: "..."`)
        if let Some(full) = edit.content {
            deleted_set.remove(&target);
            virtual_fs.insert(target, full);
        } else {
            return Err(format!(
                "{target}: FileEdit must specify `content`, `patches`, `delete: true`, or `from`/`to`"
            ));
        }
    }

    let written: Vec<(String, String)> = virtual_fs.into_iter().collect();
    let deleted: Vec<String> = deleted_set.into_iter().collect();
    Ok((written, deleted))
}

fn execute_apply(
    state: &DaemonState,
    edits: Vec<FileEdit>,
    branch: Option<&str>,
    message: Option<&str>,
    agent_id: Option<&str>,
) -> ApplyResponse {
    let total_t0 = Instant::now();
    let repo_root = state.git_paths.worktree_root.as_path();

    // 1. Resolve patches, renames, deletions, and full writes (<0.5ms)
    let (written_strings, deleted_strings) = match resolve_mutations(repo_root, edits) {
        Ok(pair) => pair,
        Err(e) => return fail_apply("patch", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
    };

    // 2. Synchronous `<1ms` `.claude/invariants.{yaml,json}` `pre_checks` + architectural guardrails
    let inv_errors = state.invariants.check_files(&written_strings);
    if !inv_errors.is_empty() {
        return fail_apply("guardrails", inv_errors, 0, 0.0, 0.0, 0.0, total_t0);
    }

    // 3. Compute impact plan BEFORE mutating graph so deleted files still pull in all importers!
    let mut all_seed_paths: Vec<String> = written_strings.iter().map(|(p, _)| p.clone()).collect();
    for d in &deleted_strings {
        if !all_seed_paths.contains(d) {
            all_seed_paths.push(d.clone());
        }
    }

    let impact = match state
        .db
        .lock()
        .unwrap()
        .pipe_impact(&state.ws_meta, &all_seed_paths)
    {
        Ok(plan) => plan,
        Err(e) => return fail_apply("spec_graph", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
    };

    let mut verified_stages: Vec<String> = Vec::new();

    // 4. Acquire bounded CoW Slot and stage mutations (plus uncommitted `live_dirty` in worktree mode)
    let live_dirty: Option<DirtyWorktreePaths> = if branch.is_none() {
        match list_worktree_dirty_paths(&state.git_paths) {
            Ok(d) => Some(d),
            Err(e) => return fail_apply("git_status", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
        }
    } else {
        None
    };

    let mut slot = state.slots.acquire();
    let slot_used = slot.slot_id;

    let initial_written_paths: Vec<(PathBuf, String)> = written_strings
        .iter()
        .map(|(p, c)| (PathBuf::from(p), c.clone()))
        .collect();
    let deleted_rel_paths: Vec<PathBuf> = deleted_strings.iter().map(PathBuf::from).collect();

    let invalidated = match slot.stage_mutations(
        repo_root,
        live_dirty.as_ref(),
        &initial_written_paths,
        &deleted_rel_paths,
    ) {
        Ok(inv) => inv,
        Err(e) => {
            return fail_apply("slot_stage", vec![e], slot_used, 0.0, 0.0, 0.0, total_t0);
        }
    };

    // 5. Run `biome check --write` + scoped `eslint` inside the CoW slot
    let lint_t0 = Instant::now();
    let mut formatted_pairs: Vec<(PathBuf, String)> = Vec::with_capacity(initial_written_paths.len());
    let mut formatted_files: Vec<FormattedFile> = Vec::with_capacity(initial_written_paths.len());

    {
        let _permit = state.fmt_sem.acquire();
        if let Err(biome_err) = run_biome_check_on_slot(&slot.repo_dir, &written_strings) {
            let lint_ms = lint_t0.elapsed().as_secs_f64() * 1000.0;
            return fail_apply(
                "biome-check",
                vec![biome_err],
                slot_used,
                lint_ms,
                0.0,
                0.0,
                total_t0,
            );
        }
        verified_stages.push("biome-check".to_string());

        if let Some(matcher) = &state.eslint_matcher {
            if let Err(eslint_err) = run_scoped_eslint_on_slot(&slot.repo_dir, matcher, &written_strings)
            {
                let lint_ms = lint_t0.elapsed().as_secs_f64() * 1000.0;
                return fail_apply(
                    "eslint",
                    vec![eslint_err],
                    slot_used,
                    lint_ms,
                    0.0,
                    0.0,
                    total_t0,
                );
            }
            verified_stages.push("eslint".to_string());
        }
    }

    // Read back Biome-formatted/fixed buffers from `slot.repo_dir`
    for (rel_str, _) in &written_strings {
        let rel_pb = PathBuf::from(rel_str);
        let text = fs::read_to_string(slot.repo_dir.join(&rel_pb)).unwrap_or_default();
        formatted_pairs.push((rel_pb, text.clone()));
        formatted_files.push(FormattedFile {
            path: rel_str.clone(),
            content: text,
        });
    }
    let lint_ms = lint_t0.elapsed().as_secs_f64() * 1000.0;

    // 6. Optional pre-typecheck route codegen (`react-router typegen`) + warm multi-tsconfig `tsserver`
    let ts_t0 = Instant::now();
    let mut all_changed_pb: Vec<PathBuf> =
        formatted_pairs.iter().map(|(p, _)| p.clone()).collect();
    all_changed_pb.extend(deleted_rel_paths.clone());

    let mut ts_overrides = formatted_pairs.clone();
    let generated_rel_paths: Vec<PathBuf> =
        match maybe_run_route_typegen(&slot.repo_dir, &all_changed_pb) {
            Ok(gen_files) => {
                let paths: Vec<PathBuf> = gen_files.iter().map(|(p, _)| p.clone()).collect();
                slot.track_generated_paths(&paths);
                ts_overrides.extend(gen_files);
                paths
            }
            Err(e) => {
                return fail_apply(
                    "typegen",
                    vec![e],
                    slot_used,
                    lint_ms,
                    ts_t0.elapsed().as_secs_f64() * 1000.0,
                    0.0,
                    total_t0,
                );
            }
        };

    let tx_touched_set: std::collections::BTreeSet<&Path> = formatted_pairs
        .iter()
        .map(|(p, _)| p.as_path())
        .chain(deleted_rel_paths.iter().map(|p| p.as_path()))
        .collect();
    let other_dirty_exists = live_dirty.as_ref().is_some_and(|ld| {
        ld.present
            .iter()
            .chain(ld.deleted.iter())
            .any(|p| !tx_touched_set.contains(p.as_path()))
    });

    let mut check_cone = impact.affected_sources.clone();
    check_cone.extend(impact.affected_specs.clone());
    let ts_errors = {
        let mut ts = state.ts.lock().unwrap();
        if let Some(ld) = &live_dirty {
            if other_dirty_exists {
                let _ = ts.reload_disk_files(&ld.present, &ld.deleted);
            }
        }
        match ts.check_in_memory(&ts_overrides, &deleted_rel_paths, &check_cone) {
            Ok(errs) => errs,
            Err(e) => vec![e],
        }
    };
    let typecheck_ms = ts_t0.elapsed().as_secs_f64() * 1000.0;

    if !ts_errors.is_empty() {
        return fail_apply(
            "typecheck",
            ts_errors,
            slot_used,
            lint_ms,
            typecheck_ms,
            0.0,
            total_t0,
        );
    }
    verified_stages.push("typecheck".to_string());

    // 7. Run affected suites (`Bun` with per-file isolated subprocesses OR warm `Vitest`)
    let spec_t0 = Instant::now();
    let spec_res = slot.run_specs(&invalidated, &impact.affected_specs);
    let specs_ms = spec_t0.elapsed().as_secs_f64() * 1000.0;

    let outcome = match spec_res {
        Ok(o) => o,
        Err(e) => {
            return fail_apply(
                "specs_runner",
                vec![e],
                slot_used,
                lint_ms,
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
            lint_ms,
            typecheck_ms,
            specs_ms,
            total_t0,
        );
    }
    verified_stages.push("tests:affected".to_string());
    if impact.run_all_suites {
        verified_stages.push("tests:all".to_string());
    }

    // 8. Compute TreeSHA, record stage-scoped receipts, and promote OR commit branch ref!
    let git_t0 = Instant::now();
    let written_only_pb: Vec<PathBuf> = formatted_pairs.iter().map(|(p, _)| p.clone()).collect();

    let (tree_sha, commit_sha) = {
        let _guard = state.promote_lock.lock().unwrap();
        if let Some(br) = branch {
            let msg = message.unwrap_or("feat: verified agent transaction");
            match commit_sandbox_to_branch(
                &state.git_paths,
                &slot.repo_dir,
                &slot.slot_dir,
                &written_only_pb,
                &deleted_rel_paths,
                br,
                msg,
            ) {
                Ok((t_sha, c_sha)) => (t_sha, Some(c_sha)),
                Err(e) => {
                    return fail_apply(
                        "git_branch",
                        vec![e],
                        slot_used,
                        lint_ms,
                        typecheck_ms,
                        specs_ms,
                        total_t0,
                    );
                }
            }
        } else {
            // If `live_repo` already had other uncommitted edits before this transaction:
            // - Chained `tx_apply` edits (`pre_tx_tree_sha` already has stage receipts) keep matching stages!
            // - Unverified direct disk edits (`pre_tx_tree_sha` has no receipts) fail closed (empty receipt stages)!
            if let Some(ld) = &live_dirty {
                if other_dirty_exists {
                    let pre_stages = compute_sandbox_tree_sha(
                        &state.git_paths,
                        repo_root,
                        &slot.slot_dir,
                        &ld.present,
                        &ld.deleted,
                    )
                    .ok()
                    .and_then(|pre_sha| {
                        state
                            .db
                            .lock()
                            .unwrap()
                            .verified_stages(&pre_sha, &state.lockfile_sha)
                            .ok()
                    })
                    .unwrap_or_default();

                    verified_stages.retain(|st| {
                        pre_stages.contains(st)
                            || (st == "tests:all"
                                && impact.run_all_suites
                                && (pre_stages.contains(&"tests:affected".to_string())
                                    || pre_stages.contains(&"tests:all".to_string()))
                                && pre_stages.contains(&"typecheck".to_string()))
                    });
                }
            }

            let (combined_written, combined_deleted) = if let Some(ld) = &live_dirty {
                let mut w_set: std::collections::BTreeSet<PathBuf> =
                    ld.present.iter().cloned().collect();
                let mut d_set: std::collections::BTreeSet<PathBuf> =
                    ld.deleted.iter().cloned().collect();
                for d in &deleted_rel_paths {
                    w_set.remove(d);
                    d_set.insert(d.clone());
                }
                for w in &written_only_pb {
                    d_set.remove(w);
                    w_set.insert(w.clone());
                }
                (w_set.into_iter().collect(), d_set.into_iter().collect())
            } else {
                (written_only_pb.clone(), deleted_rel_paths.clone())
            };

            let t_sha = match compute_sandbox_tree_sha(
                &state.git_paths,
                &slot.repo_dir,
                &slot.slot_dir,
                &combined_written,
                &combined_deleted,
            ) {
                Ok(s) => s,
                Err(e) => {
                    return fail_apply(
                        "git_tree",
                        vec![e],
                        slot_used,
                        lint_ms,
                        typecheck_ms,
                        specs_ms,
                        total_t0,
                    );
                }
            };
            if let Err(e) = promote_mutations_atomic(
                &slot.repo_dir,
                repo_root,
                &written_only_pb,
                &deleted_rel_paths,
            ) {
                return fail_apply(
                    "promote",
                    vec![e.to_string()],
                    slot_used,
                    lint_ms,
                    typecheck_ms,
                    specs_ms,
                    total_t0,
                );
            }
            if !generated_rel_paths.is_empty() {
                let _ =
                    promote_mutations_atomic(&slot.repo_dir, repo_root, &generated_rel_paths, &[]);
            }
            if let Ok(mut ts) = state.ts.lock() {
                let _ = ts.reload_disk_files(&written_only_pb, &deleted_rel_paths);
            }
            {
                let db = state.db.lock().unwrap();
                let _ = index_repository(repo_root, &db);
            }
            (t_sha, None)
        }
    };

    {
        let db = state.db.lock().unwrap();
        let _ = db.record_stage_receipts(
            &tree_sha,
            &state.lockfile_sha,
            &verified_stages,
            impact.affected_specs.len(),
        );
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
        verified_stages,
        affected_specs_run: impact.affected_specs,
        passed_tests: outcome.passed_tests,
        tree_sha: Some(tree_sha),
        commit_sha,
        branch: branch.map(String::from),
        formatted_files,
        deleted_files: deleted_strings,
        timings: ApplyTimings {
            lint_ms,
            typecheck_ms,
            specs_ms,
            git_receipt_ms,
            total_ms,
        },
    }
}

impl StateDb {
    fn pipe_impact(
        &self,
        meta: &WorkspaceTestMeta,
        paths: &[String],
    ) -> Result<crate::spec_index::ImpactPlan, String> {
        compute_impact_plan(self, meta, paths)
    }
}

fn fail_apply(
    stage: &str,
    errors: Vec<String>,
    slot_used: usize,
    lint_ms: f64,
    typecheck_ms: f64,
    specs_ms: f64,
    total_t0: Instant,
) -> ApplyResponse {
    ApplyResponse {
        ok: false,
        stage_failed: Some(stage.to_string()),
        errors,
        slot_used,
        verified_stages: Vec::new(),
        affected_specs_run: Vec::new(),
        passed_tests: 0,
        tree_sha: None,
        commit_sha: None,
        branch: None,
        formatted_files: Vec::new(),
        deleted_files: Vec::new(),
        timings: ApplyTimings {
            lint_ms,
            typecheck_ms,
            specs_ms,
            git_receipt_ms: 0.0,
            total_ms: total_t0.elapsed().as_secs_f64() * 1000.0,
        },
    }
}

fn run_biome_check_on_slot(slot_repo: &Path, written: &[(String, String)]) -> Result<(), String> {
    let targets: Vec<&str> = written
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| {
            p.ends_with(".ts")
                || p.ends_with(".tsx")
                || p.ends_with(".js")
                || p.ends_with(".jsx")
                || p.ends_with(".json")
                || p.ends_with(".css")
        })
        .collect();

    if targets.is_empty() {
        return Ok(());
    }

    let local_biome = slot_repo.join("node_modules/.bin/biome");
    let biome_bin = if local_biome.is_file() {
        local_biome
    } else {
        PathBuf::from("biome")
    };

    let mut cmd = Command::new(biome_bin);
    cmd.current_dir(slot_repo)
        .args(["check", "--write", "--no-errors-on-unmatched"])
        .args(&targets);
    for (k, _) in std::env::vars() {
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }

    let out = cmd.output().map_err(|e| format!("biome spawn: {e}"))?;
    if !out.status.success() {
        let diag = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return Err(diag.trim().to_string());
    }
    Ok(())
}

fn build_eslint_matcher(repo_root: &Path) -> Option<GlobSet> {
    let eslint_bin = repo_root.join("node_modules/.bin/eslint");
    if !eslint_bin.is_file() {
        return None;
    }
    let has_cfg = [
        "eslint.config.js",
        "eslint.config.mjs",
        "eslint.config.cjs",
        "eslint.config.ts",
        ".eslintrc.js",
        ".eslintrc.json",
        ".eslintrc.cjs",
    ]
    .iter()
    .any(|f| repo_root.join(f).is_file());
    if !has_cfg {
        return None;
    }

    let mut builder = GlobSetBuilder::new();
    // Match sovereign-decks scoped pre-commit ESLint gates when apps/web + server exist
    if repo_root.join("apps/web").is_dir() && repo_root.join("server").is_dir() {
        for pat in [
            "apps/web/app/components/**/*.tsx",
            "apps/web/app/routes/**/*.tsx",
            "server/src/**/*.ts",
        ] {
            if let Ok(g) = Glob::new(pat) {
                builder.add(g);
            }
        }
    } else {
        for pat in ["**/*.ts", "**/*.tsx"] {
            if let Ok(g) = Glob::new(pat) {
                builder.add(g);
            }
        }
    }
    builder.build().ok()
}

fn run_scoped_eslint_on_slot(
    slot_repo: &Path,
    matcher: &GlobSet,
    written: &[(String, String)],
) -> Result<(), String> {
    let targets: Vec<&str> = written
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| matcher.is_match(p))
        .collect();
    if targets.is_empty() {
        return Ok(());
    }

    let eslint_bin = slot_repo.join("node_modules/.bin/eslint");
    let mut cmd = Command::new(eslint_bin);
    cmd.current_dir(slot_repo)
        .arg("--no-warn-ignored")
        .args(&targets);
    for (k, _) in std::env::vars() {
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }

    let out = cmd.output().map_err(|e| format!("eslint spawn: {e}"))?;
    if !out.status.success() {
        let diag = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return Err(diag.trim().to_string());
    }
    Ok(())
}
