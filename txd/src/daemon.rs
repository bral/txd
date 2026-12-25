use crate::config::{LintConfig, RepoConfig};
use crate::cow::{promote_mutations_atomic, resolve_same_volume_slots_root};
use crate::db::{MetricsSummary, SpecAssertion, StateDb, SymbolLock, is_test_file_path};
use crate::git_tree::{
    DirtyWorktreePaths, GitPaths, checkout_index_paths_to_dir, commit_sandbox_to_branch,
    compute_lockfile_hash, compute_sandbox_tree_sha, head_commit_sha, list_worktree_dirty_paths,
    read_blob_at_commit, read_staged_snapshot, resolve_branch_tip, sync_slot_to_commit,
    validate_git_index_file,
};
use crate::invariants::{InvariantEngine, InvariantGuidance};
use crate::spec_index::{
    RunnerKind, WorkspaceTestMeta, compute_impact_plan, compute_impact_plan_with_untracked,
    detect_test_runner_kind, discover_workspace_meta, index_repository, update_files_in_graph,
};
use crate::warm_lint::{WarmLintWorker, resolve_fast_biome_bin};
use crate::warm_ts::{WarmTsServer, maybe_run_route_typegen, run_configured_codegen};
use crate::warm_vitest::{RunnerOptions, SlotPool, compute_node_modules_stamp};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc, Condvar, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
        #[serde(default)]
        dry_run: bool,
    },
    VerifyWorktree,
    VerifyStaged {
        #[serde(default)]
        index_file: Option<String>,
    },
    Status,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
    pub ok: bool,
    pub pid: u32,
    pub version: String,
    pub uptime_secs: u64,
    pub worktree_root: String,
    pub graph_db_path: String,
    pub shared_db_path: String,
    pub runner_backend: String,
    pub slot_count: usize,
    pub indexed_specs: usize,
    pub metrics: MetricsSummary,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoFingerprint {
    pub head_sha: String,
    pub lockfile_mtime_ns: Option<u128>,
    pub invariants_mtime_ns: Option<u128>,
    pub node_modules_stamp: Option<String>,
}

pub struct DaemonState {
    pub git_paths: GitPaths,
    pub repo_cfg: RepoConfig,
    pub runner_kind: RunnerKind,
    pub db: Mutex<StateDb>,
    pub invariants: Mutex<InvariantEngine>,
    pub ws_meta: Mutex<WorkspaceTestMeta>,
    pub eslint_matcher: Mutex<Option<GlobSet>>,
    pub lockfile_sha: Mutex<String>,
    pub fingerprint: Mutex<RepoFingerprint>,
    pub ts: Mutex<Option<WarmTsServer>>,
    pub warm_lint: Mutex<Option<WarmLintWorker>>,
    pub slots: SlotPool,
    pub slot_count: usize,
    pub fmt_sem: CountingSemaphore,
    pub promote_lock: Mutex<()>,
    pub verify_staged_lock: Mutex<()>,
    pub shutdown: AtomicBool,
    pub started_at: Instant,
    pub last_activity_ms: AtomicU64,
    pub in_flight: AtomicUsize,
}

impl DaemonState {
    fn shutdown_children(&self) {
        if let Ok(mut ts) = self.ts.lock() {
            *ts = None;
        }
        if let Ok(mut wl) = self.warm_lint.lock() {
            *wl = None;
        }
        self.slots.shutdown_all();
    }
}

pub fn runner_backend_label(kind: &RunnerKind) -> &'static str {
    match kind {
        RunnerKind::Bun => "bun",
        RunnerKind::Jest => "jest",
        RunnerKind::Custom(_) => "custom",
        RunnerKind::Vitest => "vitest",
    }
}

static VERIFIED_SOCKETS: OnceLock<Mutex<BTreeSet<PathBuf>>> = OnceLock::new();

fn verified_sockets() -> &'static Mutex<BTreeSet<PathBuf>> {
    VERIFIED_SOCKETS.get_or_init(|| Mutex::new(BTreeSet::new()))
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn repo_hash_12(worktree_root: &Path) -> String {
    blake3::hash(worktree_root.to_string_lossy().as_bytes()).to_hex()[..12].to_string()
}

fn socks_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join(".txd/socks")
}

pub fn sock_path_for_repo(worktree_root: &Path) -> PathBuf {
    socks_dir().join(format!("{}.sock", repo_hash_12(worktree_root)))
}

fn daemon_lock_path_for_repo(worktree_root: &Path) -> PathBuf {
    socks_dir().join(format!("{}.daemon.lock", repo_hash_12(worktree_root)))
}

fn boot_lock_path_for_repo(worktree_root: &Path) -> PathBuf {
    socks_dir().join(format!("{}.boot.lock", repo_hash_12(worktree_root)))
}

pub fn slots_root_for_repo(worktree_root: &Path) -> PathBuf {
    resolve_same_volume_slots_root(worktree_root)
}

enum TryLockResult {
    Acquired,
    WouldBlock,
}

fn flock_try_exclusive(file: &File) -> Result<TryLockResult, String> {
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(TryLockResult::Acquired);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.kind() == ErrorKind::WouldBlock {
            return Ok(TryLockResult::WouldBlock);
        }
        return Err(format!("flock LOCK_EX|LOCK_NB failed: {err}"));
    }
}

fn flock_blocking(file: &File) -> Result<(), String> {
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(format!("flock LOCK_EX failed: {err}"));
    }
}

fn is_daemon_lock_held(worktree_root: &Path) -> bool {
    let lock_path = daemon_lock_path_for_repo(worktree_root);
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
        return false;
    };
    match flock_try_exclusive(&file) {
        Ok(TryLockResult::Acquired) => {
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            false
        }
        Ok(TryLockResult::WouldBlock) => true,
        Err(_) => false,
    }
}

fn file_mtime_ns(path: &Path) -> Option<u128> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}

fn lockfile_mtime_ns(repo_root: &Path) -> Option<u128> {
    for name in [
        "bun.lock",
        "bun.lockb",
        "pnpm-lock.yaml",
        "package-lock.json",
        "Cargo.lock",
    ] {
        let p = repo_root.join(name);
        if let Some(ns) = file_mtime_ns(&p) {
            return Some(ns);
        }
    }
    None
}

fn invariants_mtime_ns(repo_root: &Path) -> Option<u128> {
    for rel in [".claude/invariants.json", ".claude/invariants.yaml"] {
        let p = repo_root.join(rel);
        if let Some(ns) = file_mtime_ns(&p) {
            return Some(ns);
        }
    }
    None
}

/// Reads current HEAD SHA via direct `.git/HEAD` + ref file reads (<0.05ms, no git subprocess on hot path).
fn fast_head_sha(git_paths: &GitPaths) -> String {
    let head_file = git_paths.git_dir.join("HEAD");
    if let Ok(raw) = fs::read_to_string(&head_file) {
        let trimmed = raw.trim();
        if let Some(ref_name) = trimmed.strip_prefix("ref:") {
            let ref_name = ref_name.trim();
            for base in [&git_paths.git_dir, &git_paths.common_dir] {
                let ref_path = base.join(ref_name);
                if let Ok(sha) = fs::read_to_string(&ref_path) {
                    let s = sha.trim();
                    if !s.is_empty() {
                        return s.to_string();
                    }
                }
            }
            let packed = git_paths.common_dir.join("packed-refs");
            if let Ok(content) = fs::read_to_string(&packed) {
                for line in content.lines() {
                    if line.starts_with('#') || line.starts_with('^') {
                        continue;
                    }
                    if let Some((sha, name)) = line.split_once(' ') {
                        if name.trim() == ref_name {
                            return sha.trim().to_string();
                        }
                    }
                }
            }
        } else if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    head_commit_sha(&git_paths.worktree_root)
}

fn capture_repo_fingerprint(git_paths: &GitPaths) -> RepoFingerprint {
    let repo_root = git_paths.worktree_root.as_path();
    RepoFingerprint {
        head_sha: fast_head_sha(git_paths),
        lockfile_mtime_ns: lockfile_mtime_ns(repo_root),
        invariants_mtime_ns: invariants_mtime_ns(repo_root),
        node_modules_stamp: compute_node_modules_stamp(repo_root, ""),
    }
}

fn refresh_repo_state_if_stale(state: &DaemonState) {
    let current = capture_repo_fingerprint(&state.git_paths);
    let mut fp = state.fingerprint.lock().unwrap();
    let head_changed = current.head_sha != fp.head_sha;
    let lockfile_changed = current.lockfile_mtime_ns != fp.lockfile_mtime_ns;
    let invariants_changed = current.invariants_mtime_ns != fp.invariants_mtime_ns;
    let node_modules_changed = current.node_modules_stamp != fp.node_modules_stamp;
    if !head_changed && !lockfile_changed && !invariants_changed && !node_modules_changed {
        return;
    }

    let repo_root = state.git_paths.worktree_root.as_path();
    if lockfile_changed || node_modules_changed {
        *state.lockfile_sha.lock().unwrap() = compute_lockfile_hash(repo_root);
    }
    if invariants_changed {
        *state.invariants.lock().unwrap() = InvariantEngine::load(repo_root);
    }
    if node_modules_changed {
        *state.eslint_matcher.lock().unwrap() =
            build_eslint_matcher(repo_root, &state.repo_cfg.lint);
        *state.ts.lock().unwrap() = None;
        *state.warm_lint.lock().unwrap() = None;
    }
    if head_changed || node_modules_changed {
        *state.ws_meta.lock().unwrap() = discover_workspace_meta(repo_root);
        let db = state.db.lock().unwrap();
        let _ = index_repository(repo_root, &db);
    }
    *fp = current;
}

pub fn run_daemon(git_paths: &GitPaths, slots_opt: Option<usize>) -> Result<(), String> {
    let repo_root = git_paths.worktree_root.as_path();
    let sock_path = sock_path_for_repo(repo_root);
    if let Some(p) = sock_path.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }

    // Acquire singleton daemon flock BEFORE touching sock_path or spawning workers.
    let daemon_lock_path = daemon_lock_path_for_repo(repo_root);
    let _daemon_lock = OpenOptions::new()
        .create(true)
        .write(true)
        .open(&daemon_lock_path)
        .map_err(|e| format!("open daemon lock: {e}"))?;
    if matches!(flock_try_exclusive(&_daemon_lock)?, TryLockResult::WouldBlock) {
        return Ok(());
    }

    let repo_cfg = RepoConfig::load(git_paths);
    let slot_count = slots_opt.or(repo_cfg.daemon.slots).unwrap_or(2).max(1);
    let runner_kind = detect_test_runner_kind(repo_root, &repo_cfg);
    let runner_options = RunnerOptions {
        runner: runner_kind.clone(),
        timeout: Duration::from_secs(repo_cfg.daemon.test_timeout_secs),
    };

    let db = StateDb::open(git_paths)?;
    index_repository(repo_root, &db)?;

    let invariants = InvariantEngine::load(repo_root);
    let ws_meta = discover_workspace_meta(repo_root);
    let eslint_matcher = build_eslint_matcher(repo_root, &repo_cfg.lint);
    let lockfile_sha = compute_lockfile_hash(repo_root);
    let fingerprint = capture_repo_fingerprint(git_paths);

    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }

    let slots_root = slots_root_for_repo(repo_root);
    let slots = SlotPool::new_with_options(
        repo_root,
        &slots_root,
        slot_count,
        &ws_meta,
        &runner_options,
    )?;
    let has_ts = WarmTsServer::has_tsserver(repo_root);

    let state = Arc::new(DaemonState {
        git_paths: git_paths.clone(),
        repo_cfg: repo_cfg.clone(),
        runner_kind: runner_kind.clone(),
        db: Mutex::new(db),
        invariants: Mutex::new(invariants),
        ws_meta: Mutex::new(ws_meta),
        eslint_matcher: Mutex::new(eslint_matcher),
        lockfile_sha: Mutex::new(lockfile_sha),
        fingerprint: Mutex::new(fingerprint),
        ts: Mutex::new(None),
        warm_lint: Mutex::new(None),
        slots,
        slot_count,
        fmt_sem: CountingSemaphore::new(8),
        promote_lock: Mutex::new(()),
        verify_staged_lock: Mutex::new(()),
        shutdown: AtomicBool::new(false),
        started_at: Instant::now(),
        last_activity_ms: AtomicU64::new(now_epoch_ms()),
        in_flight: AtomicUsize::new(0),
    });

    let listener = UnixListener::bind(&sock_path).map_err(|e| format!("bind sock: {e}"))?;
    eprintln!(
        "[txd] ready on {} ({} {} CoW slots + {})",
        sock_path.display(),
        slot_count,
        runner_backend_label(&runner_kind),
        if has_ts {
            "lazy multi-tsconfig tsserver"
        } else {
            "no tsserver"
        }
    );

    let idle_timeout_secs: u64 = std::env::var("TXD_IDLE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(repo_cfg.daemon.idle_timeout_secs);
    let worker_idle_secs: u64 = std::env::var("TXD_WORKER_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(300);
    if idle_timeout_secs > 0 || worker_idle_secs > 0 {
        let wd_state: Weak<DaemonState> = Arc::downgrade(&state);
        let wd_sock = sock_path.clone();
        let timeout_ms = idle_timeout_secs.saturating_mul(1000);
        let worker_idle_ms = worker_idle_secs.saturating_mul(1000);
        let mut min_secs = 10u64;
        if idle_timeout_secs > 0 {
            min_secs = min_secs.min(idle_timeout_secs);
        }
        if worker_idle_secs > 0 {
            min_secs = min_secs.min(worker_idle_secs);
        }
        let poll = Duration::from_secs(min_secs.max(1));
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(poll);
                let Some(st) = wd_state.upgrade() else {
                    break;
                };
                if st.shutdown.load(Ordering::Relaxed) {
                    break;
                }
                let in_flight = st.in_flight.load(Ordering::Acquire);
                let last = st.last_activity_ms.load(Ordering::Relaxed);
                let idle_ms = now_epoch_ms().saturating_sub(last);
                if in_flight == 0 && idle_timeout_secs > 0 && idle_ms >= timeout_ms {
                    eprintln!(
                        "[txd] idle timeout ({idle_timeout_secs}s) reached; shutting down cleanly"
                    );
                    st.shutdown.store(true, Ordering::Relaxed);
                    let _ = UnixStream::connect(&wd_sock);
                    break;
                }
                if in_flight == 0 && worker_idle_secs > 0 && idle_ms >= worker_idle_ms {
                    if let Ok(mut ts) = st.ts.try_lock() {
                        *ts = None;
                    }
                    if let Ok(mut wl) = st.warm_lint.try_lock() {
                        *wl = None;
                    }
                }
            }
        });
    }

    for stream in listener.incoming() {
        match stream {
            Ok(conn) => {
                if state.shutdown.load(Ordering::Relaxed) {
                    break;
                }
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
    state.shutdown_children();
    drop(listener);
    let _ = fs::remove_file(&sock_path);
    drop(_daemon_lock);
    Ok(())
}

pub fn send_request(worktree_root: &Path, req: &DaemonRequest) -> Result<serde_json::Value, String> {
    let sock = sock_path_for_repo(worktree_root);
    if matches!(req, DaemonRequest::Shutdown) {
        verified_sockets().lock().unwrap().remove(&sock);
        return send_request_on_sock(&sock, req, None);
    }

    let can_autostart = !matches!(
        req,
        DaemonRequest::Ping | DaemonRequest::Shutdown | DaemonRequest::Status
    );
    if can_autostart {
        ensure_daemon_ready(worktree_root, &sock)?;
    }

    send_request_on_sock(&sock, req, None)
}

fn daemon_version_matches(sock: &Path) -> bool {
    match send_request_on_sock(sock, &DaemonRequest::Ping, Some(Duration::from_secs(3))) {
        Ok(resp) => {
            resp.get("version").and_then(|v| v.as_str()) == Some(env!("CARGO_PKG_VERSION"))
        }
        Err(_) => false,
    }
}

fn ensure_daemon_ready(worktree_root: &Path, sock: &Path) -> Result<(), String> {
    let already_verified = verified_sockets().lock().unwrap().contains(sock);
    if already_verified {
        if UnixStream::connect(sock).is_ok() {
            return Ok(());
        }
        verified_sockets().lock().unwrap().remove(sock);
        spawn_detached_daemon(worktree_root)?;
        verified_sockets().lock().unwrap().insert(sock.to_path_buf());
        return Ok(());
    }

    let skip_version_check =
        std::env::var("TXD_SKIP_VERSION_CHECK").ok().as_deref() == Some("1");
    if UnixStream::connect(sock).is_ok() {
        if !skip_version_check && !daemon_version_matches(sock) {
            upgrade_daemon_under_boot_lock(worktree_root, sock)?;
        }
        verified_sockets().lock().unwrap().insert(sock.to_path_buf());
        return Ok(());
    }

    spawn_detached_daemon(worktree_root)?;
    verified_sockets().lock().unwrap().insert(sock.to_path_buf());
    Ok(())
}

fn upgrade_daemon_under_boot_lock(worktree_root: &Path, sock: &Path) -> Result<(), String> {
    if let Some(p) = sock.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let boot_lock = OpenOptions::new()
        .create(true)
        .write(true)
        .open(boot_lock_path_for_repo(worktree_root))
        .map_err(|e| format!("open boot lock: {e}"))?;
    flock_blocking(&boot_lock)?;

    let res = (|| -> Result<(), String> {
        if UnixStream::connect(sock).is_ok() {
            if daemon_version_matches(sock) {
                return Ok(());
            }
            let _ = send_request_on_sock(
                sock,
                &DaemonRequest::Shutdown,
                Some(Duration::from_secs(2)),
            );
            let close_deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < close_deadline {
                if UnixStream::connect(sock).is_err() && !is_daemon_lock_held(worktree_root) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        spawn_detached_daemon_locked(worktree_root, sock)
    })();

    unsafe {
        libc::flock(boot_lock.as_raw_fd(), libc::LOCK_UN);
    }
    drop(boot_lock);
    res
}

fn send_request_on_sock(
    sock: &Path,
    req: &DaemonRequest,
    timeout: Option<Duration>,
) -> Result<serde_json::Value, String> {
    let mut last_err = String::new();
    let mut stream_opt = None;

    for attempt in 0..60u64 {
        match UnixStream::connect(sock) {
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

    if let Some(dur) = timeout {
        let _ = stream.set_read_timeout(Some(dur));
        let _ = stream.set_write_timeout(Some(dur));
    }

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
    if let Some(p) = sock.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }

    let boot_lock_path = boot_lock_path_for_repo(worktree_root);
    let boot_lock = OpenOptions::new()
        .create(true)
        .write(true)
        .open(&boot_lock_path)
        .map_err(|e| format!("open boot lock: {e}"))?;
    flock_blocking(&boot_lock)?;

    let res = spawn_detached_daemon_locked(worktree_root, &sock);

    unsafe {
        libc::flock(boot_lock.as_raw_fd(), libc::LOCK_UN);
    }
    drop(boot_lock);
    res
}

fn spawn_detached_daemon_locked(worktree_root: &Path, sock: &Path) -> Result<(), String> {
    // Re-check inside boot lock: a prior queued caller may have already started the daemon.
    if UnixStream::connect(sock).is_ok()
        && send_request_on_sock(sock, &DaemonRequest::Ping, Some(Duration::from_secs(2))).is_ok()
    {
        return Ok(());
    }

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = Command::new(&exe)
        .args(["daemon", "--repo", &worktree_root.to_string_lossy()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to auto-start txd daemon: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(25);
    let mut respawned = false;
    while Instant::now() < deadline {
        if sock.exists()
            && UnixStream::connect(sock).is_ok()
            && send_request_on_sock(sock, &DaemonRequest::Ping, Some(Duration::from_secs(2)))
                .is_ok()
        {
            return Ok(());
        }
        if !respawned {
            if let Ok(Some(status)) = child.try_wait() {
                if status.success() && !is_daemon_lock_held(worktree_root) {
                    // Prior exiting daemon released daemon.lock right after our spawn; retry once.
                    respawned = true;
                    child = Command::new(&exe)
                        .args(["daemon", "--repo", &worktree_root.to_string_lossy()])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .map_err(|e| format!("failed to auto-start txd daemon: {e}"))?;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("timed out waiting for auto-started txd daemon".to_string())
}

struct InFlightGuard<'a>(&'a DaemonState);

impl<'a> InFlightGuard<'a> {
    fn enter(state: &'a DaemonState) -> Self {
        state.in_flight.fetch_add(1, Ordering::AcqRel);
        state
            .last_activity_ms
            .store(now_epoch_ms(), Ordering::Relaxed);
        Self(state)
    }
}

impl<'a> Drop for InFlightGuard<'a> {
    fn drop(&mut self) {
        self.0
            .last_activity_ms
            .store(now_epoch_ms(), Ordering::Relaxed);
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

fn parse_daemon_request_json(raw: &str) -> Result<DaemonRequest, String> {
    let mut raw_val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| e.to_string())?;
    // Backwards-compatible wire normalization for callers sending `op: "apply_dry_run"`.
    if raw_val.get("op").and_then(|v| v.as_str()) == Some("apply_dry_run") {
        if let Some(obj) = raw_val.as_object_mut() {
            obj.insert("op".to_string(), serde_json::json!("apply"));
            obj.insert("dry_run".to_string(), serde_json::json!(true));
        }
    }
    serde_json::from_value(raw_val).map_err(|e| e.to_string())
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

    let _in_flight = InFlightGuard::enter(state);

    let req = match parse_daemon_request_json(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            let _ = write_json(&mut stream, &serde_json::json!({ "error": e }));
            return;
        }
    };

    match req {
        DaemonRequest::Ping => {
            let _ = write_json(
                &mut stream,
                &serde_json::json!({
                    "pong": true,
                    "version": env!("CARGO_PKG_VERSION"),
                    "pid": std::process::id(),
                }),
            );
        }
        DaemonRequest::Shutdown => {
            state.shutdown.store(true, Ordering::Relaxed);
            let _ = writeln!(stream, r#"{{"shutting_down":true}}"#);
            let _ = UnixStream::connect(sock_path);
        }
        DaemonRequest::Status => {
            let resp = execute_status(state);
            let _ = write_json(&mut stream, &resp);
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
            let safe_path = match validate_safe_rel_path(&path) {
                Ok(p) => p,
                Err(e) => {
                    let _ = write_json(&mut stream, &serde_json::json!({ "error": e }));
                    return;
                }
            };
            let res = state
                .db
                .lock()
                .unwrap()
                .acquire_symbol_lock(&safe_path, &symbol, &agent_id);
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
            dry_run,
        } => {
            let resp = execute_apply(
                state,
                edits,
                branch.as_deref(),
                message.as_deref(),
                agent_id.as_deref(),
                dry_run,
            );
            let _ = write_json(&mut stream, &resp);
        }
        DaemonRequest::VerifyWorktree => {
            let resp = execute_verify_worktree(state);
            let _ = write_json(&mut stream, &resp);
        }
        DaemonRequest::VerifyStaged { index_file } => {
            let resp = execute_verify_staged(state, index_file.as_deref());
            let _ = write_json(&mut stream, &resp);
        }
    }
}

fn write_json<T: Serialize>(stream: &mut UnixStream, val: &T) -> std::io::Result<()> {
    let s = serde_json::to_string(val).unwrap_or_else(|_| r#"{"error":"serialize"}"#.to_string());
    writeln!(stream, "{s}")?;
    stream.flush()
}

/// Validates and normalizes a repo-relative path across trust boundaries.
/// Strips leading `./`; rejects empty paths, NUL bytes, leading `/`, Windows drive letters,
/// any `..` traversal component, and `.git` or `.git/...` segments.
pub fn validate_safe_rel_path(raw: &str) -> Result<String, String> {
    if raw.contains('\0') {
        return Err("invalid path: NUL byte not allowed".to_string());
    }

    let mut s = raw;
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }

    if s.is_empty() {
        return Err("invalid path: path must not be empty".to_string());
    }
    if s.starts_with('/') || s.starts_with('\\') {
        return Err(format!("invalid path '{raw}': absolute path not allowed"));
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!(
            "invalid path '{raw}': Windows drive path not allowed"
        ));
    }

    // Defense-in-depth on mixed `/` and `\` segments (e.g. `src/..\foo` or `.git\config` on Unix).
    if s.contains('\\') {
        for piece in s.split(['/', '\\']) {
            if piece == ".." {
                return Err(format!(
                    "invalid path '{raw}': parent traversal '..' not allowed"
                ));
            }
            if piece == ".git" {
                return Err(format!("invalid path '{raw}': '.git' segment not allowed"));
            }
        }
    }

    let mut parts: Vec<&str> = Vec::new();
    for comp in Path::new(s).components() {
        match comp {
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("invalid path '{raw}': absolute path not allowed"));
            }
            Component::ParentDir => {
                return Err(format!(
                    "invalid path '{raw}': parent traversal '..' not allowed"
                ));
            }
            Component::CurDir => continue,
            Component::Normal(os) => {
                let seg = os
                    .to_str()
                    .ok_or_else(|| format!("invalid path '{raw}': non-UTF-8 segment"))?;
                if seg == ".git" {
                    return Err(format!("invalid path '{raw}': '.git' segment not allowed"));
                }
                parts.push(seg);
            }
        }
    }

    if parts.is_empty() {
        return Err(format!("invalid path '{raw}': path must not be empty"));
    }

    Ok(parts.join("/"))
}

struct LineSpan<'a> {
    start: usize,
    end_no_nl: usize,
    end_with_nl: usize,
    text: &'a str,
}

fn split_line_spans(buf: &str) -> Vec<LineSpan<'_>> {
    let mut spans = Vec::new();
    let bytes = buf.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && bytes[i] != b'\n' {
            i += 1;
        }
        let end_no_nl = if i > start && bytes[i - 1] == b'\r' {
            i - 1
        } else {
            i
        };
        let end_with_nl = if i < bytes.len() && bytes[i] == b'\n' {
            i += 1;
            i
        } else {
            i
        };
        spans.push(LineSpan {
            start,
            end_no_nl,
            end_with_nl,
            text: &buf[start..end_no_nl],
        });
    }
    spans
}

fn extract_tokens(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|tok| !tok.is_empty())
        .map(String::from)
        .collect()
}

fn find_closest_line_window(buf: &str, old: &str) -> Option<(usize, usize, String)> {
    let buf_lines: Vec<&str> = buf.lines().collect();
    if buf_lines.is_empty() {
        return None;
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let old_tokens = extract_tokens(old);
    let first_non_empty = old_lines
        .iter()
        .map(|l| l.trim())
        .find(|l| !l.is_empty());

    let win_len = old_lines.len().clamp(1, 12).min(buf_lines.len());
    let mut best_start = 0usize;
    let mut best_score = 0usize;

    for i in 0..=(buf_lines.len() - win_len) {
        let mut score = 0usize;
        let mut win_tokens: BTreeSet<String> = BTreeSet::new();
        for j in 0..win_len {
            let line = buf_lines[i + j];
            let trimmed = line.trim();
            if j < old_lines.len() {
                let old_trimmed = old_lines[j].trim();
                if !old_trimmed.is_empty() && trimmed == old_trimmed {
                    score += 10;
                }
            }
            if let Some(fne) = first_non_empty {
                if !trimmed.is_empty() && trimmed.contains(fne) {
                    score += if j == 0 { 12 } else { 8 };
                }
            }
            for tok in extract_tokens(line) {
                win_tokens.insert(tok);
            }
        }
        for tok in &old_tokens {
            if win_tokens.contains(tok) {
                score += 2;
            }
        }
        if score > best_score {
            best_score = score;
            best_start = i;
        }
    }

    let best_end = best_start + win_len;
    let snippet = buf_lines[best_start..best_end]
        .iter()
        .enumerate()
        .map(|(offset, line)| format!("{:>4} | {line}", best_start + offset + 1))
        .collect::<Vec<_>>()
        .join("\n");
    Some((best_start + 1, best_end, snippet))
}

/// 3-tier resilient hunk patcher:
/// - Tier 1: exact substring match
/// - Tier 2: CRLF-normalized substring match (restoring CRLF if `buf` uses `\r\n`)
/// - Tier 3: line-by-line `trim_end()` match across contiguous spans (unique match only)
/// On 0 matches, includes `closest lines L<start>-L<end>:\n<snippet>` for fast recovery.
pub fn apply_single_hunk(
    buf: &str,
    patch: &HunkPatch,
    label: &str,
    hunk_idx: usize,
) -> Result<String, String> {
    if patch.old.is_empty() {
        return Err(format!(
            "{label}: patch hunk #{} `old` snippet must not be empty",
            hunk_idx + 1
        ));
    }

    // Tier 1: Exact substring match
    let exact_count = buf.matches(&patch.old).count();
    if exact_count == 1 {
        return Ok(buf.replacen(&patch.old, &patch.new, 1));
    }
    if exact_count > 1 {
        return Err(format!(
            "{label}: patch hunk #{} matched {exact_count} locations — include 2-3 surrounding context lines in `old`",
            hunk_idx + 1
        ));
    }

    // Tier 2: CRLF normalization when line endings differ
    let buf_uses_crlf = buf.contains("\r\n");
    if buf_uses_crlf || patch.old.contains("\r\n") {
        let norm_buf = buf.replace("\r\n", "\n");
        let norm_old = patch.old.replace("\r\n", "\n");
        let norm_new = patch.new.replace("\r\n", "\n");
        let crlf_count = norm_buf.matches(&norm_old).count();
        if crlf_count == 1 {
            let replaced = norm_buf.replacen(&norm_old, &norm_new, 1);
            return Ok(if buf_uses_crlf {
                replaced.replace('\n', "\r\n")
            } else {
                replaced
            });
        }
        if crlf_count > 1 {
            return Err(format!(
                "{label}: patch hunk #{} matched {crlf_count} locations (after CRLF normalization) — include 2-3 surrounding context lines in `old`",
                hunk_idx + 1
            ));
        }
    }

    // Tier 3: Line-by-line `trim_end()` contiguous span match
    let norm_old = patch.old.replace("\r\n", "\n");
    let old_has_trailing_nl = norm_old.ends_with('\n');
    let old_lines: Vec<&str> = norm_old.lines().collect();
    let buf_spans = split_line_spans(buf);

    if !old_lines.is_empty() && buf_spans.len() >= old_lines.len() {
        let mut span_matches: Vec<usize> = Vec::new();
        for i in 0..=(buf_spans.len() - old_lines.len()) {
            let matched = old_lines
                .iter()
                .enumerate()
                .all(|(j, old_l)| buf_spans[i + j].text.trim_end() == old_l.trim_end());
            if matched {
                span_matches.push(i);
            }
        }

        if span_matches.len() == 1 {
            let start_idx = span_matches[0];
            let end_idx = start_idx + old_lines.len() - 1;
            let byte_start = buf_spans[start_idx].start;
            let byte_end = if old_has_trailing_nl {
                buf_spans[end_idx].end_with_nl
            } else {
                buf_spans[end_idx].end_no_nl
            };
            let norm_new = patch.new.replace("\r\n", "\n");
            let replacement = if buf_uses_crlf {
                norm_new.replace('\n', "\r\n")
            } else {
                norm_new
            };
            let mut out = String::with_capacity(buf.len() + replacement.len());
            out.push_str(&buf[..byte_start]);
            out.push_str(&replacement);
            out.push_str(&buf[byte_end..]);
            return Ok(out);
        }
        if span_matches.len() > 1 {
            return Err(format!(
                "{label}: patch hunk #{} matched {} locations (ignoring trailing whitespace) — include 2-3 surrounding context lines in `old`",
                hunk_idx + 1,
                span_matches.len()
            ));
        }
    }

    if let Some((start_line, end_line, snippet)) = find_closest_line_window(buf, &patch.old) {
        Err(format!(
            "{label}: patch hunk #{} target snippet not found — closest lines L{start_line}-L{end_line}:\n{snippet}",
            hunk_idx + 1
        ))
    } else {
        Err(format!(
            "{label}: patch hunk #{} target snippet not found (file is empty)",
            hunk_idx + 1
        ))
    }
}

pub fn execute_prepare(state: &Arc<DaemonState>, paths: &[String]) -> Result<PrepareResponse, String> {
    let t0 = Instant::now();
    refresh_repo_state_if_stale(state);
    let repo_root = state.git_paths.worktree_root.as_path();

    let clean_paths: Vec<String> = match paths.iter().map(|p| validate_safe_rel_path(p)).collect() {
        Ok(v) => v,
        Err(e) => {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let _ = state.db.lock().unwrap().record_tx_metric(
                "prepare",
                false,
                Some("path"),
                elapsed_ms,
                0.0,
                0,
            );
            return Err(e);
        }
    };

    let ws_meta = state.ws_meta.lock().unwrap().clone();
    let (impact, spec_invariants, active_locks, target_exports) = {
        let db = state.db.lock().unwrap();
        let impact = match compute_impact_plan(&db, &ws_meta, &clean_paths) {
            Ok(imp) => imp,
            Err(e) => {
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let _ = db.record_tx_metric(
                    "prepare",
                    false,
                    Some("spec_graph"),
                    elapsed_ms,
                    0.0,
                    0,
                );
                return Err(e);
            }
        };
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

    let invariant_guidance = state.invariants.lock().unwrap().prepare_guidance(&clean_paths);

    let mut files = Vec::new();
    for p in &clean_paths {
        let abs = repo_root.join(p);
        if let Ok(content) = fs::read_to_string(&abs) {
            files.push(FormattedFile {
                path: p.clone(),
                content,
            });
        }
    }

    // Lazily pre-warm the touched workspace's tsserver anchor + lint worker in background
    // while the caller reads `prepare` output, leaving untouched workspaces cold.
    if clean_paths
        .iter()
        .any(|p| p.ends_with(".ts") || p.ends_with(".tsx"))
        && !state.shutdown.load(Ordering::Relaxed)
    {
        let bg_weak = Arc::downgrade(state);
        let bg_paths = clean_paths.clone();
        std::thread::spawn(move || {
            let Some(st) = bg_weak.upgrade() else {
                return;
            };
            if st.shutdown.load(Ordering::Relaxed) {
                return;
            }
            let repo_root = st.git_paths.worktree_root.as_path();
            if WarmTsServer::has_tsserver(repo_root) {
                if let Ok(mut ts_guard) = st.ts.lock() {
                    if ts_guard.is_none() {
                        *ts_guard = WarmTsServer::try_spawn_and_warm(repo_root);
                    }
                    if let Some(ts) = ts_guard.as_mut() {
                        ts.warm_for_paths(&bg_paths);
                    }
                }
            }
            ensure_warm_lint_ready(&st);
        });
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let _ = state
        .db
        .lock()
        .unwrap()
        .record_tx_metric("prepare", true, None, elapsed_ms, 0.0, 0);

    Ok(PrepareResponse {
        elapsed_ms,
        target_exports,
        affected_sources: impact.affected_sources,
        affected_specs: impact.affected_specs,
        spec_invariants,
        active_locks,
        invariant_guidance,
        files,
    })
}

#[cfg(test)]
fn resolve_mutations(
    repo_root: &Path,
    edits: Vec<FileEdit>,
) -> Result<(Vec<(String, String)>, Vec<String>), String> {
    resolve_mutations_with_reader(edits, |rel| {
        fs::read_to_string(repo_root.join(rel)).map_err(|e| e.to_string())
    })
}

fn resolve_mutations_from_base(
    git_paths: &GitPaths,
    edits: Vec<FileEdit>,
    base_commit: Option<&str>,
) -> Result<(Vec<(String, String)>, Vec<String>), String> {
    resolve_mutations_with_reader(edits, |rel| match base_commit {
        Some(oid) => read_blob_at_commit(git_paths, oid, rel),
        None => fs::read_to_string(git_paths.worktree_root.join(rel)).map_err(|e| e.to_string()),
    })
}

fn resolve_mutations_with_reader<F>(
    edits: Vec<FileEdit>,
    read_base: F,
) -> Result<(Vec<(String, String)>, Vec<String>), String>
where
    F: Fn(&str) -> Result<String, String>,
{
    let mut virtual_fs: BTreeMap<String, String> = BTreeMap::new();
    let mut deleted_set: BTreeSet<String> = BTreeSet::new();

    for edit in edits {
        // 1. Rename / Move (`from` -> `to` or `path`)
        if let Some(src_raw) = edit.from {
            let src = validate_safe_rel_path(&src_raw)?;
            let dst_raw = edit
                .to
                .or_else(|| {
                    if edit.path.is_empty() {
                        None
                    } else {
                        Some(edit.path)
                    }
                })
                .ok_or_else(|| format!("rename from '{src}' missing 'to' destination path"))?;
            let dst = validate_safe_rel_path(&dst_raw)?;

            let mut base_text = if let Some(mem) = virtual_fs.remove(&src) {
                mem
            } else {
                read_base(&src).map_err(|e| format!("rename source '{src}' not found: {e}"))?
            };
            deleted_set.insert(src);
            deleted_set.remove(&dst);

            if let Some(full) = edit.content {
                base_text = full;
            }
            let rename_label = format!("{dst} (renamed)");
            for (idx, patch) in edit.patches.iter().enumerate() {
                base_text = apply_single_hunk(&base_text, patch, &rename_label, idx)?;
            }
            virtual_fs.insert(dst, base_text);
            continue;
        }

        let target = validate_safe_rel_path(&edit.path)?;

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
                read_base(&target).map_err(|e| format!("cannot patch '{target}': {e}"))?
            };
            for (idx, patch) in edit.patches.iter().enumerate() {
                buf = apply_single_hunk(&buf, patch, &target, idx)?;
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

struct WorktreeSnapshot {
    head_sha: String,
    dirty_hashes: BTreeMap<PathBuf, Option<[u8; 32]>>,
    target_hashes: BTreeMap<PathBuf, Option<[u8; 32]>>,
}

fn hash_live_path(path: &Path) -> Option<[u8; 32]> {
    let meta = fs::symlink_metadata(path).ok()?;
    let mut hasher = blake3::Hasher::new();
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path).ok()?;
        hasher.update(b"symlink\0");
        hasher.update(target.to_string_lossy().as_bytes());
        Some(*hasher.finalize().as_bytes())
    } else if meta.is_file() {
        let bytes = fs::read(path).ok()?;
        hasher.update(b"file\0");
        hasher.update(&bytes);
        Some(*hasher.finalize().as_bytes())
    } else {
        None
    }
}

fn capture_worktree_snapshot(
    git_paths: &GitPaths,
    dirty: &DirtyWorktreePaths,
    target_written: &[PathBuf],
    target_deleted: &[PathBuf],
) -> WorktreeSnapshot {
    let root = git_paths.worktree_root.as_path();
    let mut dirty_hashes = BTreeMap::new();
    for p in &dirty.present {
        dirty_hashes.insert(p.clone(), hash_live_path(&root.join(p)));
    }
    for d in &dirty.deleted {
        dirty_hashes.insert(d.clone(), None);
    }
    let mut target_hashes = BTreeMap::new();
    for p in target_written.iter().chain(target_deleted.iter()) {
        target_hashes.insert(p.clone(), hash_live_path(&root.join(p)));
    }
    WorktreeSnapshot {
        head_sha: head_commit_sha(root),
        dirty_hashes,
        target_hashes,
    }
}

fn verify_worktree_snapshot_unchanged(
    git_paths: &GitPaths,
    expected: &WorktreeSnapshot,
    target_written: &[PathBuf],
    target_deleted: &[PathBuf],
) -> Result<(), String> {
    let current_dirty = list_worktree_dirty_paths(git_paths)?;
    let current = capture_worktree_snapshot(
        git_paths,
        &current_dirty,
        target_written,
        target_deleted,
    );
    if current.head_sha != expected.head_sha {
        return Err(
            "worktree conflict: HEAD moved during transaction verification; retry apply".to_string(),
        );
    }
    if current.target_hashes != expected.target_hashes {
        let changed = current
            .target_hashes
            .iter()
            .find(|(k, v)| expected.target_hashes.get(*k) != Some(*v))
            .map(|(k, _)| k.display().to_string())
            .unwrap_or_else(|| "target file".to_string());
        return Err(format!(
            "worktree conflict: '{changed}' changed on disk during verification; retry apply"
        ));
    }
    if current.dirty_hashes != expected.dirty_hashes {
        let changed = current
            .dirty_hashes
            .iter()
            .find(|(k, v)| expected.dirty_hashes.get(*k) != Some(*v))
            .or_else(|| {
                expected
                    .dirty_hashes
                    .iter()
                    .find(|(k, v)| current.dirty_hashes.get(*k) != Some(*v))
            })
            .map(|(k, _)| k.display().to_string())
            .unwrap_or_else(|| "worktree".to_string());
        return Err(format!(
            "worktree conflict: live worktree changed ('{changed}') during verification; retry apply"
        ));
    }
    Ok(())
}

fn check_symbol_lock_conflicts(
    state: &DaemonState,
    paths: &[String],
    agent_id: Option<&str>,
) -> Result<(), Vec<String>> {
    if paths.is_empty() {
        return Ok(());
    }
    let conflicts = state
        .db
        .lock()
        .unwrap()
        .conflicting_locks_for_paths(paths, agent_id)
        .map_err(|e| vec![e])?;
    if conflicts.is_empty() {
        return Ok(());
    }
    Err(conflicts
        .into_iter()
        .map(|l| {
            format!(
                "symbol lock conflict: '{}::{}' is locked by agent '{}'",
                l.target_path, l.symbol_name, l.agent_id
            )
        })
        .collect())
}

fn execute_apply(
    state: &DaemonState,
    edits: Vec<FileEdit>,
    branch: Option<&str>,
    message: Option<&str>,
    agent_id: Option<&str>,
    dry_run: bool,
) -> ApplyResponse {
    let op = if dry_run { "apply_dry_run" } else { "apply" };
    let resp = execute_apply_inner(state, edits, branch, message, agent_id, dry_run);
    record_apply_response_metric(state, op, &resp);
    resp
}

fn execute_apply_inner(
    state: &DaemonState,
    edits: Vec<FileEdit>,
    branch: Option<&str>,
    message: Option<&str>,
    agent_id: Option<&str>,
    dry_run: bool,
) -> ApplyResponse {
    let total_t0 = Instant::now();
    refresh_repo_state_if_stale(state);
    let repo_root = state.git_paths.worktree_root.as_path();
    let lockfile_sha = state.lockfile_sha.lock().unwrap().clone();

    // 0. In branch mode, resolve existing tip (or HEAD) up front so patches, slot base, and CAS share one commit.
    let (branch_old_oid, branch_base_oid) = if let Some(br) = branch {
        let old = match resolve_branch_tip(&state.git_paths, br) {
            Ok(v) => v,
            Err(e) => return fail_apply("git_branch", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
        };
        let base = match &old {
            Some(oid) => oid.clone(),
            None => {
                let h = head_commit_sha(repo_root);
                if h.is_empty() {
                    return fail_apply(
                        "git_branch",
                        vec!["cannot commit to branch: repository has no HEAD commit".to_string()],
                        0,
                        0.0,
                        0.0,
                        0.0,
                        total_t0,
                    );
                }
                h
            }
        };
        (old, Some(base))
    } else {
        (None, None)
    };

    // 1. Resolve patches, renames, deletions, and full writes (<0.5ms)
    let (written_strings, deleted_strings) =
        match resolve_mutations_from_base(&state.git_paths, edits, branch_base_oid.as_deref()) {
            Ok(pair) => pair,
            Err(e) => return fail_apply("patch", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
        };

    // 1.5. Enforce active SSI symbol locks before spending slot/verifier budget (re-checked under promote_lock).
    let mut all_seed_paths: Vec<String> = written_strings.iter().map(|(p, _)| p.clone()).collect();
    for d in &deleted_strings {
        if !all_seed_paths.contains(d) {
            all_seed_paths.push(d.clone());
        }
    }
    if let Err(lock_errs) = check_symbol_lock_conflicts(state, &all_seed_paths, agent_id) {
        return fail_apply("lock_conflict", lock_errs, 0, 0.0, 0.0, 0.0, total_t0);
    }

    // 2. Synchronous `<1ms` `.claude/invariants.{yaml,json}` `pre_checks` + architectural guardrails
    let inv_errors = state.invariants.lock().unwrap().check_files(&written_strings);
    if !inv_errors.is_empty() {
        return fail_apply("guardrails", inv_errors, 0, 0.0, 0.0, 0.0, total_t0);
    }

    // 3. Compute impact plan BEFORE mutating graph so deleted files still pull in all importers!
    let ws_meta = state.ws_meta.lock().unwrap().clone();
    let impact = match state
        .db
        .lock()
        .unwrap()
        .pipe_impact(&ws_meta, &all_seed_paths)
    {
        Ok(plan) => plan,
        Err(e) => return fail_apply("spec_graph", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
    };

    let mut verified_stages: Vec<String> = Vec::new();

    // 4. Snapshot dirty live worktree and acquire bounded CoW Slot.
    // - Worktree mode: mirror live_dirty into the slot and capture base-state CAS hashes.
    // - Branch mode: scrub dirty live files back to `branch_base_oid` in the slot (and tsserver) so
    //   branch verification never passes against uncommitted worktree edits dropped by `read-tree`.
    let current_live_dirty = match list_worktree_dirty_paths(&state.git_paths) {
        Ok(d) => d,
        Err(e) => return fail_apply("git_status", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
    };
    let live_dirty: Option<DirtyWorktreePaths> = if branch.is_none() {
        Some(current_live_dirty.clone())
    } else {
        None
    };

    let initial_written_paths: Vec<(PathBuf, String)> = written_strings
        .iter()
        .map(|(p, c)| (PathBuf::from(p), c.clone()))
        .collect();
    let written_pb_list: Vec<PathBuf> = initial_written_paths
        .iter()
        .map(|(p, _)| p.clone())
        .collect();
    let deleted_rel_paths: Vec<PathBuf> = deleted_strings.iter().map(PathBuf::from).collect();

    let pre_apply_snapshot: Option<WorktreeSnapshot> = live_dirty.as_ref().map(|ld| {
        capture_worktree_snapshot(&state.git_paths, ld, &written_pb_list, &deleted_rel_paths)
    });

    let mut slot = state.slots.acquire();
    let slot_used = slot.slot_id;

    let mut pre_edit_disk_texts: BTreeMap<String, String> = BTreeMap::new();
    for (rel_str, _) in &written_strings {
        let orig = match branch_base_oid.as_deref() {
            Some(oid) => read_blob_at_commit(&state.git_paths, oid, rel_str).ok(),
            None => fs::read_to_string(repo_root.join(rel_str)).ok(),
        };
        if let Some(orig) = orig {
            pre_edit_disk_texts.insert(rel_str.clone(), orig);
        }
    }

    let mut branch_ts_context_overrides: Vec<(PathBuf, String)> = Vec::new();
    let mut branch_ts_deleted: Vec<PathBuf> = Vec::new();

    let invalidated = if let Some(base_oid) = branch_base_oid.as_deref() {
        let mut inv = match slot.stage_mutations(repo_root, None, &[], &[]) {
            Ok(inv) => inv,
            Err(e) => return fail_apply("slot_stage", vec![e], slot_used, 0.0, 0.0, 0.0, total_t0),
        };
        let ref_sync = match sync_slot_to_commit(
            &state.git_paths,
            base_oid,
            &current_live_dirty,
            &slot.repo_dir,
            &slot.slot_dir,
        ) {
            Ok(plan) => plan,
            Err(e) => return fail_apply("slot_stage", vec![e], slot_used, 0.0, 0.0, 0.0, total_t0),
        };
        slot.track_generated_paths(&ref_sync.checkout_paths);
        slot.track_generated_paths(&ref_sync.remove_paths);

        let written_set: BTreeSet<&Path> = written_pb_list.iter().map(PathBuf::as_path).collect();
        let deleted_set: BTreeSet<&Path> = deleted_rel_paths.iter().map(PathBuf::as_path).collect();
        for p in &ref_sync.checkout_paths {
            let s = p.to_string_lossy().replace('\\', "/");
            if !inv.contains(&s) {
                inv.push(s);
            }
            if !written_set.contains(p.as_path()) && !deleted_set.contains(p.as_path()) {
                if let Ok(text) = fs::read_to_string(slot.repo_dir.join(p)) {
                    branch_ts_context_overrides.push((p.clone(), text));
                }
            }
        }
        for p in &ref_sync.remove_paths {
            let s = p.to_string_lossy().replace('\\', "/");
            if !inv.contains(&s) {
                inv.push(s);
            }
            if !written_set.contains(p.as_path()) && !deleted_set.contains(p.as_path()) {
                branch_ts_deleted.push(p.clone());
            }
        }

        if let Err(e) = slot.apply_overlay(&initial_written_paths, &deleted_rel_paths, &mut inv) {
            return fail_apply("slot_stage", vec![e], slot_used, 0.0, 0.0, 0.0, total_t0);
        }
        inv
    } else {
        match slot.stage_mutations(
            repo_root,
            live_dirty.as_ref(),
            &initial_written_paths,
            &deleted_rel_paths,
        ) {
            Ok(inv) => inv,
            Err(e) => {
                return fail_apply("slot_stage", vec![e], slot_used, 0.0, 0.0, 0.0, total_t0);
            }
        }
    };

    // 5. Run auto-detected formatters/linters (`biome`/`prettier`, `oxlint`, scoped `eslint`) inside CoW slot
    let lint_t0 = Instant::now();
    let mut formatted_pairs: Vec<(PathBuf, String)> = Vec::with_capacity(initial_written_paths.len());
    let mut formatted_files: Vec<FormattedFile> = Vec::with_capacity(initial_written_paths.len());

    if let Err((stage, err)) = run_slot_linters_and_formatters(
        state,
        &slot.repo_dir,
        &written_strings,
        false,
        &mut verified_stages,
    ) {
        let lint_ms = lint_t0.elapsed().as_secs_f64() * 1000.0;
        return fail_apply(stage, vec![err], slot_used, lint_ms, 0.0, 0.0, total_t0);
    }

    // Read back formatted/fixed buffers from `slot.repo_dir`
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

    // 6. Optional pre-typecheck codegen (`react-router typegen`, Next.js `next typegen`, `txd.toml`
    //    `[[codegen]]`) + warm multi-tsconfig `tsserver` (skipped cleanly on JS-only repos).
    let ts_t0 = Instant::now();
    let mut all_changed_pb: Vec<PathBuf> =
        formatted_pairs.iter().map(|(p, _)| p.clone()).collect();
    all_changed_pb.extend(deleted_rel_paths.clone());

    let ts_overrides = formatted_pairs.clone();
    let mut generated_overrides: Vec<(PathBuf, String)> = Vec::new();
    let mut generated_rel_paths: Vec<PathBuf> = Vec::new();
    match maybe_run_route_typegen(&slot.repo_dir, &all_changed_pb) {
        Ok(mut gen_files) => {
            gen_files.retain(|(rel, text)| {
                fs::read_to_string(repo_root.join(rel)).ok().as_deref() != Some(text.as_str())
            });
            let paths: Vec<PathBuf> = gen_files.iter().map(|(p, _)| p.clone()).collect();
            slot.track_generated_paths(&paths);
            generated_rel_paths.extend(paths);
            generated_overrides.extend(gen_files);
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
    }
    match run_configured_codegen(&slot.repo_dir, &all_changed_pb, &state.repo_cfg.codegen) {
        Ok(gen_files) => {
            let paths: Vec<PathBuf> = gen_files.iter().map(|(p, _)| p.clone()).collect();
            slot.track_generated_paths(&paths);
            for p in paths {
                if !generated_rel_paths.contains(&p) {
                    generated_rel_paths.push(p);
                }
            }
            generated_overrides.extend(gen_files);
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
    }

    let tx_touched_set: BTreeSet<&Path> = formatted_pairs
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

    let ts_available = state
        .ts
        .lock()
        .map(|g| g.is_some())
        .unwrap_or(false)
        || WarmTsServer::has_tsserver(repo_root);
    let typecheck_ms = if ts_available {
        // Fast path: when no files were deleted/generated, every edited file already existed on disk,
        // and `ts.transpileDeclaration` proves zero isolated-declaration diagnostics + identical `.d.ts`
        // output before and after, downstream importers cannot change diagnostics—check edited files only.
        let can_skip_caller_cone = deleted_rel_paths.is_empty()
            && generated_overrides.is_empty()
            && branch_ts_context_overrides.is_empty()
            && branch_ts_deleted.is_empty()
            && branch_old_oid.is_none()
            && ts_overrides.iter().any(|(p, _)| is_ts_source_path(p))
            && {
                let mut pairs: Vec<(String, &str, &str)> = Vec::with_capacity(ts_overrides.len());
                let mut eligible = true;
                for (rel_pb, new_code) in &ts_overrides {
                    let rel_s = rel_pb.to_string_lossy().replace('\\', "/");
                    if rel_s.ends_with(".d.ts") {
                        eligible = false;
                        break;
                    }
                    if rel_s.ends_with(".ts") || rel_s.ends_with(".tsx") {
                        let Some(old_code) = pre_edit_disk_texts.get(&rel_s) else {
                            eligible = false;
                            break;
                        };
                        pairs.push((rel_s, old_code.as_str(), new_code.as_str()));
                    } else if rel_s.ends_with(".js")
                        || rel_s.ends_with(".jsx")
                        || rel_s.ends_with(".mjs")
                        || rel_s.ends_with(".cjs")
                    {
                        eligible = false;
                        break;
                    }
                }
                if eligible && !pairs.is_empty() {
                    ensure_warm_lint_ready(state);
                    let ref_triples: Vec<(&str, &str, &str)> = pairs
                        .iter()
                        .map(|(p, o, n)| (p.as_str(), *o, *n))
                        .collect();
                    state
                        .warm_lint
                        .lock()
                        .ok()
                        .and_then(|mut g| {
                            g.as_mut()
                                .map(|wl| wl.declarations_unchanged(&ref_triples))
                        })
                        .unwrap_or(false)
                } else {
                    false
                }
            };

        let check_cone: &[String] = if can_skip_caller_cone {
            &[]
        } else {
            &impact.typecheck_cone
        };
        let disk_sync = live_dirty
            .as_ref()
            .filter(|_| other_dirty_exists)
            .map(|ld| (ld.present.as_slice(), ld.deleted.as_slice()));

        let mut ts_context_all = generated_overrides;
        ts_context_all.extend(branch_ts_context_overrides);
        let mut ts_deleted_all = deleted_rel_paths.clone();
        ts_deleted_all.extend(branch_ts_deleted);

        let (elapsed, verified_tc) = match run_typecheck_stage(
            state,
            slot_used,
            lint_ms,
            total_t0,
            ts_t0,
            &ts_overrides,
            &ts_context_all,
            &ts_deleted_all,
            check_cone,
            disk_sync,
        ) {
            Ok(res) => res,
            Err(resp) => return resp,
        };
        if verified_tc {
            verified_stages.push("typecheck".to_string());
        }
        elapsed
    } else {
        ts_t0.elapsed().as_secs_f64() * 1000.0
    };

    // 7. Run affected suites (`Bun` with per-file isolated subprocesses OR warm `Vitest`)
    let spec_t0 = Instant::now();
    let spec_res =
        slot.run_specs_with_scope(&invalidated, &impact.affected_specs, impact.run_all_suites);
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

    if dry_run {
        let total_ms = total_t0.elapsed().as_secs_f64() * 1000.0;
        return ApplyResponse {
            ok: true,
            stage_failed: None,
            errors: Vec::new(),
            slot_used,
            verified_stages,
            affected_specs_run: impact.affected_specs,
            passed_tests: outcome.passed_tests,
            tree_sha: None,
            commit_sha: None,
            branch: None,
            formatted_files,
            deleted_files: deleted_strings,
            timings: ApplyTimings {
                lint_ms,
                typecheck_ms,
                specs_ms,
                git_receipt_ms: 0.0,
                total_ms,
            },
        };
    }

    // 8. Compute TreeSHA, record stage-scoped receipts, and promote OR commit branch ref!
    let git_t0 = Instant::now();
    let written_only_pb: Vec<PathBuf> = formatted_pairs.iter().map(|(p, _)| p.clone()).collect();

    let (tree_sha, commit_sha) = {
        let _guard = state.promote_lock.lock().unwrap();
        // Re-check active symbol locks under promote_lock so a lock acquired while this slot ran
        // cannot be bypassed at promote/commit time.
        if let Err(lock_errs) = check_symbol_lock_conflicts(state, &all_seed_paths, agent_id) {
            return fail_apply(
                "lock_conflict",
                lock_errs,
                slot_used,
                lint_ms,
                typecheck_ms,
                specs_ms,
                total_t0,
            );
        }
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
                branch_old_oid.as_deref(),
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
            // Verify live worktree base state did not drift during verification (blocks lost updates
            // and cross-file write skew before promoting a single byte or minting receipts).
            if let Some(ref expected_snap) = pre_apply_snapshot {
                if let Err(e) = verify_worktree_snapshot_unchanged(
                    &state.git_paths,
                    expected_snap,
                    &written_only_pb,
                    &deleted_rel_paths,
                ) {
                    return fail_apply(
                        "conflict",
                        vec![e],
                        slot_used,
                        lint_ms,
                        typecheck_ms,
                        specs_ms,
                        total_t0,
                    );
                }
            }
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
                            .verified_stages(&pre_sha, &lockfile_sha)
                            .ok()
                    })
                    .unwrap_or_default();

                    verified_stages.retain(|st| {
                        pre_stages.contains(st)
                            || (st == "tests:all"
                                && impact.run_all_suites
                                && (pre_stages.contains(&"tests:affected".to_string())
                                    || pre_stages.contains(&"tests:all".to_string()))
                                && (!WarmTsServer::has_tsserver(repo_root)
                                    || pre_stages.contains(&"typecheck".to_string())))
                    });
                }
            }

            let (combined_written, combined_deleted) = if let Some(ld) = &live_dirty {
                let mut w_set: BTreeSet<PathBuf> = ld.present.iter().cloned().collect();
                let mut d_set: BTreeSet<PathBuf> = ld.deleted.iter().cloned().collect();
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
            let all_written_existed = written_only_pb
                .iter()
                .all(|rel| repo_root.join(rel).is_file());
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
            if let Ok(mut ts_guard) = state.ts.lock() {
                if let Some(ts) = ts_guard.as_mut() {
                    let _ = ts.reload_disk_files(&written_only_pb, &deleted_rel_paths);
                }
            }
            {
                let db = state.db.lock().unwrap();
                if deleted_rel_paths.is_empty() && all_written_existed && !impact.run_all_suites {
                    let updated_rel_strings: Vec<String> = written_only_pb
                        .iter()
                        .map(|p| p.to_string_lossy().replace('\\', "/"))
                        .collect();
                    let _ = update_files_in_graph(repo_root, &db, &updated_rel_strings);
                } else {
                    let _ = index_repository(repo_root, &db);
                }
            }
            (t_sha, None)
        }
    };

    {
        let db = state.db.lock().unwrap();
        let _ = db.record_stage_receipts(
            &tree_sha,
            &lockfile_sha,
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

fn head_tree_sha(git_paths: &GitPaths) -> Result<String, String> {
    let out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .args(["rev-parse", "HEAD^{tree}"])
        .output()
        .map_err(|e| format!("git rev-parse HEAD^{{tree}} failed: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn empty_verify_receipt_response(
    state: &DaemonState,
    tree_sha: String,
    lockfile_sha: &str,
    git_t0: Instant,
    total_t0: Instant,
) -> ApplyResponse {
    let verified_stages = state
        .db
        .lock()
        .unwrap()
        .verified_stages(&tree_sha, lockfile_sha)
        .unwrap_or_default();
    ApplyResponse {
        ok: true,
        stage_failed: None,
        errors: Vec::new(),
        slot_used: 0,
        verified_stages,
        affected_specs_run: Vec::new(),
        passed_tests: 0,
        tree_sha: Some(tree_sha),
        commit_sha: None,
        branch: None,
        formatted_files: Vec::new(),
        deleted_files: Vec::new(),
        timings: ApplyTimings {
            lint_ms: 0.0,
            typecheck_ms: 0.0,
            specs_ms: 0.0,
            git_receipt_ms: git_t0.elapsed().as_secs_f64() * 1000.0,
            total_ms: total_t0.elapsed().as_secs_f64() * 1000.0,
        },
    }
}

fn execute_verify_worktree(state: &DaemonState) -> ApplyResponse {
    let resp = execute_verify_worktree_inner(state);
    record_apply_response_metric(state, "verify_worktree", &resp);
    resp
}

fn execute_verify_staged(state: &DaemonState, raw_index_file: Option<&str>) -> ApplyResponse {
    let resp = execute_verify_staged_inner(state, raw_index_file);
    record_apply_response_metric(state, "verify_staged", &resp);
    resp
}

fn execute_verify_worktree_inner(state: &DaemonState) -> ApplyResponse {
    let total_t0 = Instant::now();
    refresh_repo_state_if_stale(state);
    let repo_root = state.git_paths.worktree_root.as_path();
    let lockfile_sha = state.lockfile_sha.lock().unwrap().clone();

    let dirty = match list_worktree_dirty_paths(&state.git_paths) {
        Ok(d) => d,
        Err(e) => return fail_apply("git_status", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
    };

    if dirty.present.is_empty() && dirty.deleted.is_empty() {
        let git_t0 = Instant::now();
        let tree_sha = match head_tree_sha(&state.git_paths) {
            Ok(s) => s,
            Err(e) => return fail_apply("git_tree", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
        };
        return empty_verify_receipt_response(state, tree_sha, &lockfile_sha, git_t0, total_t0);
    }

    let mut present_text_files: Vec<(String, String)> = Vec::with_capacity(dirty.present.len());
    for rel in &dirty.present {
        if let Ok(content) = fs::read_to_string(repo_root.join(rel)) {
            present_text_files.push((rel.to_string_lossy().replace('\\', "/"), content));
        }
    }

    let mut slot = state.slots.acquire();
    let slot_used = slot.slot_id;
    let invalidated = match slot.stage_mutations(repo_root, Some(&dirty), &[], &[]) {
        Ok(inv) => inv,
        Err(e) => return fail_apply("slot_stage", vec![e], slot_used, 0.0, 0.0, 0.0, total_t0),
    };

    let ts_overrides: Vec<(PathBuf, String)> = present_text_files
        .iter()
        .map(|(p, c)| (PathBuf::from(p), c.clone()))
        .collect();

    run_verify_pipeline(
        state,
        &mut slot,
        &invalidated,
        &dirty.present,
        &dirty.deleted,
        &dirty.untracked,
        &present_text_files,
        &dirty.present,
        &dirty.deleted,
        ts_overrides,
        Vec::new(),
        &dirty.deleted,
        None,
        &lockfile_sha,
        total_t0,
    )
}

fn execute_verify_staged_inner(state: &DaemonState, raw_index_file: Option<&str>) -> ApplyResponse {
    let total_t0 = Instant::now();
    let _vs_guard = state.verify_staged_lock.lock().unwrap();
    refresh_repo_state_if_stale(state);
    let repo_root = state.git_paths.worktree_root.as_path();
    let lockfile_sha = state.lockfile_sha.lock().unwrap().clone();

    let index_file = match validate_git_index_file(&state.git_paths, raw_index_file) {
        Ok(f) => f,
        Err(e) => return fail_apply("git_index", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
    };
    let snap = match read_staged_snapshot(&state.git_paths, index_file.as_deref()) {
        Ok(s) => s,
        Err(e) => return fail_apply("git_status", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
    };
    if snap.staged_present.is_empty() && snap.staged_deleted.is_empty() {
        return empty_verify_receipt_response(
            state,
            snap.tree_sha,
            &lockfile_sha,
            Instant::now(),
            total_t0,
        );
    }

    // Singleflight deduplication: if concurrent callers verify the exact same staged tree,
    // return immediately once required verification stages are already recorded.
    let existing_stages = state
        .db
        .lock()
        .unwrap()
        .verified_stages(&snap.tree_sha, &lockfile_sha)
        .unwrap_or_default();
    let biome_enabled = state
        .repo_cfg
        .lint
        .biome
        .unwrap_or_else(|| has_biome_config(repo_root));
    let eslint_enabled = state.eslint_matcher.lock().unwrap().is_some();
    let ts_ok = !WarmTsServer::has_tsserver(repo_root)
        || existing_stages.iter().any(|s| s == "typecheck");
    let biome_ok = !biome_enabled || existing_stages.iter().any(|s| s == "biome-check");
    let eslint_ok = !eslint_enabled || existing_stages.iter().any(|s| s == "eslint");
    if ts_ok
        && biome_ok
        && eslint_ok
        && existing_stages.iter().any(|s| s == "tests:affected")
    {
        return empty_verify_receipt_response(
            state,
            snap.tree_sha,
            &lockfile_sha,
            Instant::now(),
            total_t0,
        );
    }

    let worktree_dirty = match list_worktree_dirty_paths(&state.git_paths) {
        Ok(d) => d,
        Err(e) => return fail_apply("git_status", vec![e], 0, 0.0, 0.0, 0.0, total_t0),
    };

    let staged_set: BTreeSet<&Path> = snap
        .staged_present
        .iter()
        .chain(snap.staged_deleted.iter())
        .map(PathBuf::as_path)
        .collect();

    let mut index_restore_pb: Vec<PathBuf> = Vec::new();
    let mut untracked_remove_pb: Vec<PathBuf> = Vec::new();
    for p in worktree_dirty
        .present
        .iter()
        .chain(worktree_dirty.deleted.iter())
    {
        if staged_set.contains(p.as_path()) {
            continue;
        }
        if snap.index_all.contains(p) {
            index_restore_pb.push(p.clone());
        } else {
            untracked_remove_pb.push(p.clone());
        }
    }

    let mut slot = state.slots.acquire();
    let slot_used = slot.slot_id;
    let mut invalidated = match slot.stage_mutations(repo_root, None, &[], &snap.staged_deleted) {
        Ok(inv) => inv,
        Err(e) => return fail_apply("slot_stage", vec![e], slot_used, 0.0, 0.0, 0.0, total_t0),
    };

    for p in &untracked_remove_pb {
        let _ = fs::remove_file(slot.repo_dir.join(p));
        let s = p.to_string_lossy().replace('\\', "/");
        if !invalidated.contains(&s) {
            invalidated.push(s);
        }
    }

    let mut checkout_paths = snap.staged_present.clone();
    checkout_paths.extend(index_restore_pb.iter().cloned());
    if let Err(e) = checkout_index_paths_to_dir(
        &state.git_paths,
        index_file.as_deref(),
        &slot.repo_dir,
        &checkout_paths,
    ) {
        return fail_apply("slot_stage", vec![e], slot_used, 0.0, 0.0, 0.0, total_t0);
    }
    slot.track_generated_paths(&checkout_paths);
    slot.track_generated_paths(&untracked_remove_pb);
    for p in &checkout_paths {
        let s = p.to_string_lossy().replace('\\', "/");
        if !invalidated.contains(&s) {
            invalidated.push(s);
        }
    }

    let mut present_text_files: Vec<(String, String)> =
        Vec::with_capacity(snap.staged_present.len());
    for rel in &snap.staged_present {
        if let Ok(content) = fs::read_to_string(slot.repo_dir.join(rel)) {
            present_text_files.push((rel.to_string_lossy().replace('\\', "/"), content));
        }
    }

    let ts_overrides: Vec<(PathBuf, String)> = present_text_files
        .iter()
        .map(|(p, c)| (PathBuf::from(p), c.clone()))
        .collect();
    let mut ts_context_overrides: Vec<(PathBuf, String)> = Vec::new();
    for rel in &index_restore_pb {
        if let Ok(content) = fs::read_to_string(slot.repo_dir.join(rel)) {
            ts_context_overrides.push((rel.clone(), content));
        }
    }
    let mut ts_deleted = snap.staged_deleted.clone();
    ts_deleted.extend(untracked_remove_pb);

    run_verify_pipeline(
        state,
        &mut slot,
        &invalidated,
        &snap.staged_present,
        &snap.staged_deleted,
        &BTreeSet::new(),
        &present_text_files,
        &snap.staged_present,
        &snap.staged_deleted,
        ts_overrides,
        ts_context_overrides,
        &ts_deleted,
        Some(snap.tree_sha),
        &lockfile_sha,
        total_t0,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_verify_pipeline(
    state: &DaemonState,
    slot: &mut crate::warm_vitest::SlotGuard<'_>,
    invalidated: &[String],
    changed_present: &[PathBuf],
    changed_deleted: &[PathBuf],
    untracked_set: &BTreeSet<String>,
    present_text_files: &[(String, String)],
    disk_sync_present: &[PathBuf],
    disk_sync_deleted: &[PathBuf],
    ts_overrides: Vec<(PathBuf, String)>,
    mut generated_overrides: Vec<(PathBuf, String)>,
    ts_deleted: &[PathBuf],
    known_tree_sha: Option<String>,
    lockfile_sha: &str,
    total_t0: Instant,
) -> ApplyResponse {
    let repo_root = state.git_paths.worktree_root.as_path();
    let slot_used = slot.slot_id;

    let mut all_seed_paths: Vec<String> =
        Vec::with_capacity(changed_present.len() + changed_deleted.len());
    let mut dirty_spec_files: Vec<String> = Vec::new();
    for rel in changed_present {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if is_test_file_path(&rel_str) {
            dirty_spec_files.push(rel_str.clone());
        }
        all_seed_paths.push(rel_str);
    }
    let deleted_strings: Vec<String> = changed_deleted
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    for d in &deleted_strings {
        if !all_seed_paths.contains(d) {
            all_seed_paths.push(d.clone());
        }
    }

    // 1. Synchronous `<1ms` invariant pre_checks
    let inv_errors = state
        .invariants
        .lock()
        .unwrap()
        .check_files(present_text_files);
    if !inv_errors.is_empty() {
        return fail_apply("guardrails", inv_errors, slot_used, 0.0, 0.0, 0.0, total_t0);
    }

    // 2. Compute impact plan BEFORE re-indexing so deleted files pull in importers
    let ws_meta = state.ws_meta.lock().unwrap().clone();
    let mut impact = match compute_impact_plan_with_untracked(
        &state.db.lock().unwrap(),
        &ws_meta,
        &all_seed_paths,
        untracked_set,
    ) {
        Ok(plan) => plan,
        Err(e) => return fail_apply("spec_graph", vec![e], slot_used, 0.0, 0.0, 0.0, total_t0),
    };
    for sp in dirty_spec_files {
        if !impact.affected_specs.contains(&sp) {
            impact.affected_specs.push(sp);
        }
    }

    let mut verified_stages: Vec<String> = Vec::new();

    // 3. Run check-only formatters + linters so slot TreeSHA matches target tree verbatim
    let lint_t0 = Instant::now();
    if let Err((stage, err)) = run_slot_linters_and_formatters(
        state,
        &slot.repo_dir,
        present_text_files,
        true,
        &mut verified_stages,
    ) {
        let lint_ms = lint_t0.elapsed().as_secs_f64() * 1000.0;
        return fail_apply(stage, vec![err], slot_used, lint_ms, 0.0, 0.0, total_t0);
    }
    let lint_ms = lint_t0.elapsed().as_secs_f64() * 1000.0;

    // 4. Route/configured codegen + warm tsserver check (skipped cleanly on JS-only repos)
    let ts_t0 = Instant::now();
    let mut all_changed_pb: Vec<PathBuf> = changed_present.to_vec();
    all_changed_pb.extend(changed_deleted.iter().cloned());

    match maybe_run_route_typegen(&slot.repo_dir, &all_changed_pb) {
        Ok(mut gen_files) => {
            gen_files.retain(|(rel, text)| {
                fs::read_to_string(repo_root.join(rel)).ok().as_deref() != Some(text.as_str())
            });
            let paths: Vec<PathBuf> = gen_files.iter().map(|(p, _)| p.clone()).collect();
            slot.track_generated_paths(&paths);
            generated_overrides.extend(gen_files);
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
    }
    match run_configured_codegen(&slot.repo_dir, &all_changed_pb, &state.repo_cfg.codegen) {
        Ok(gen_files) => {
            let paths: Vec<PathBuf> = gen_files.iter().map(|(p, _)| p.clone()).collect();
            slot.track_generated_paths(&paths);
            generated_overrides.extend(gen_files);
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
    }

    let (typecheck_ms, verified_tc) = match run_typecheck_stage(
        state,
        slot_used,
        lint_ms,
        total_t0,
        ts_t0,
        &ts_overrides,
        &generated_overrides,
        ts_deleted,
        &impact.typecheck_cone,
        Some((disk_sync_present, disk_sync_deleted)),
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };
    if verified_tc {
        verified_stages.push("typecheck".to_string());
    }

    // 5. Run affected suites
    let spec_t0 = Instant::now();
    let spec_res =
        slot.run_specs_with_scope(invalidated, &impact.affected_specs, impact.run_all_suites);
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

    // 6. Compute TreeSHA (when not already known from staged index) and stamp stage receipts
    let git_t0 = Instant::now();
    let tree_sha = match known_tree_sha {
        Some(sha) => sha,
        None => {
            let _guard = state.promote_lock.lock().unwrap();
            match compute_sandbox_tree_sha(
                &state.git_paths,
                &slot.repo_dir,
                &slot.slot_dir,
                changed_present,
                changed_deleted,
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
            }
        }
    };

    let all_present_existed = changed_present.iter().all(|rel| repo_root.join(rel).is_file());
    {
        let db = state.db.lock().unwrap();
        let _ = db.record_stage_receipts(
            &tree_sha,
            lockfile_sha,
            &verified_stages,
            impact.affected_specs.len(),
        );
        if changed_deleted.is_empty() && all_present_existed && !impact.run_all_suites {
            let updated_rels: Vec<String> = changed_present
                .iter()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .collect();
            let _ = update_files_in_graph(repo_root, &db, &updated_rels);
        } else {
            let _ = index_repository(repo_root, &db);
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
        commit_sha: None,
        branch: None,
        formatted_files: Vec::new(),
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

fn execute_status(state: &DaemonState) -> StatusResponse {
    let (indexed_specs, metrics) = {
        let db = state.db.lock().unwrap();
        let specs = db.all_indexed_specs().map(|v| v.len()).unwrap_or(0);
        let summary = db.query_metrics_summary().unwrap_or_default();
        (specs, summary)
    };

    StatusResponse {
        ok: true,
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_secs: state.started_at.elapsed().as_secs(),
        worktree_root: state
            .git_paths
            .worktree_root
            .to_string_lossy()
            .into_owned(),
        graph_db_path: state
            .git_paths
            .graph_db_path()
            .to_string_lossy()
            .into_owned(),
        shared_db_path: state
            .git_paths
            .shared_db_path()
            .to_string_lossy()
            .into_owned(),
        runner_backend: runner_backend_label(&state.runner_kind).to_string(),
        slot_count: state.slot_count,
        indexed_specs,
        metrics,
    }
}

fn estimate_saved_ms(
    ok: bool,
    stage_failed: Option<&str>,
    elapsed_ms: f64,
    specs_run: usize,
) -> f64 {
    // Conservative cold-run baseline estimate minus warm elapsed_ms
    if ok {
        (3500.0 + (specs_run as f64) * 400.0 - elapsed_ms).max(0.0)
    } else if matches!(
        stage_failed,
        Some(
            "path"
                | "patch"
                | "guardrails"
                | "biome-check"
                | "prettier"
                | "oxlint"
                | "eslint"
                | "typegen"
                | "typecheck"
        )
    ) {
        (2500.0 - elapsed_ms).max(0.0)
    } else {
        0.0
    }
}

fn record_apply_response_metric(state: &DaemonState, op: &str, resp: &ApplyResponse) {
    let specs_run = resp.affected_specs_run.len();
    let saved_ms = estimate_saved_ms(
        resp.ok,
        resp.stage_failed.as_deref(),
        resp.timings.total_ms,
        specs_run,
    );
    let _ = state.db.lock().unwrap().record_tx_metric(
        op,
        resp.ok,
        resp.stage_failed.as_deref(),
        resp.timings.total_ms,
        saved_ms,
        specs_run,
    );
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

fn has_biome_config(slot_repo: &Path) -> bool {
    slot_repo.join("biome.json").is_file() || slot_repo.join("biome.jsonc").is_file()
}

fn has_prettier_config(slot_repo: &Path) -> bool {
    const PRETTIER_CONFIGS: &[&str] = &[
        ".prettierrc",
        ".prettierrc.json",
        ".prettierrc.yml",
        ".prettierrc.yaml",
        ".prettierrc.json5",
        ".prettierrc.js",
        ".prettierrc.cjs",
        ".prettierrc.mjs",
        ".prettierrc.ts",
        ".prettierrc.cts",
        ".prettierrc.mts",
        "prettier.config.js",
        "prettier.config.cjs",
        "prettier.config.mjs",
        "prettier.config.ts",
        "prettier.config.cts",
        "prettier.config.mts",
    ];
    if PRETTIER_CONFIGS
        .iter()
        .any(|f| slot_repo.join(f).is_file())
    {
        return true;
    }
    if let Ok(raw) = fs::read_to_string(slot_repo.join("package.json")) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
            return val.get("prettier").is_some();
        }
    }
    false
}

fn is_ts_source_path(p: &Path) -> bool {
    matches!(p.extension().and_then(|e| e.to_str()), Some("ts" | "tsx"))
}

fn ensure_warm_lint_ready(state: &DaemonState) {
    let repo_root = state.git_paths.worktree_root.as_path();
    let matcher = state.eslint_matcher.lock().unwrap().clone();
    if let Ok(mut wl_guard) = state.warm_lint.lock() {
        if wl_guard.is_none() {
            *wl_guard = WarmLintWorker::try_spawn(repo_root, matcher.as_ref());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_typecheck_stage(
    state: &DaemonState,
    slot_used: usize,
    lint_ms: f64,
    total_t0: Instant,
    ts_t0: Instant,
    ts_overrides: &[(PathBuf, String)],
    generated_overrides: &[(PathBuf, String)],
    ts_deleted: &[PathBuf],
    check_cone: &[String],
    disk_sync: Option<(&[PathBuf], &[PathBuf])>,
) -> Result<(f64, bool), ApplyResponse> {
    let repo_root = state.git_paths.worktree_root.as_path();
    let needs_ts = ts_overrides.iter().any(|(p, _)| is_ts_source_path(p)) || !check_cone.is_empty();
    if !needs_ts {
        let elapsed = ts_t0.elapsed().as_secs_f64() * 1000.0;
        let ts_available = state.ts.lock().map(|g| g.is_some()).unwrap_or(false)
            || WarmTsServer::has_tsserver(repo_root);
        return Ok((elapsed, ts_available));
    }

    let mut ts_guard = state.ts.lock().unwrap();
    if ts_guard.is_none() {
        *ts_guard = WarmTsServer::try_spawn_and_warm(repo_root);
    }
    let Some(ts) = ts_guard.as_mut() else {
        return Ok((ts_t0.elapsed().as_secs_f64() * 1000.0, false));
    };

    let _tc_permit = crate::governor::acquire_for_typecheck();
    if let Some((present, deleted)) = disk_sync {
        let _ = ts.reload_disk_files(present, deleted);
    }
    let ts_errors = match ts.check_in_memory(
        ts_overrides,
        generated_overrides,
        ts_deleted,
        check_cone,
    ) {
        Ok(errs) => errs,
        Err(e) => vec![e],
    };
    let elapsed = ts_t0.elapsed().as_secs_f64() * 1000.0;
    if !ts_errors.is_empty() {
        return Err(fail_apply(
            "typecheck",
            ts_errors,
            slot_used,
            lint_ms,
            elapsed,
            0.0,
            total_t0,
        ));
    }
    Ok((elapsed, true))
}

fn run_slot_linters_and_formatters(
    state: &DaemonState,
    slot_repo: &Path,
    files: &[(String, String)],
    check_only: bool,
    verified_stages: &mut Vec<String>,
) -> Result<(), (&'static str, String)> {
    let _permit = state.fmt_sem.acquire();
    let matcher = state.eslint_matcher.lock().unwrap().clone();
    run_linters_with_warm_worker(
        slot_repo,
        &state.repo_cfg.lint,
        matcher.as_ref(),
        Some((state.git_paths.worktree_root.as_path(), &state.warm_lint)),
        files,
        check_only,
        verified_stages,
    )
}

#[cfg(test)]
fn run_linters_with_config(
    slot_repo: &Path,
    lint_cfg: &LintConfig,
    eslint_matcher: Option<&GlobSet>,
    files: &[(String, String)],
    check_only: bool,
    verified_stages: &mut Vec<String>,
) -> Result<(), (&'static str, String)> {
    run_linters_with_warm_worker(
        slot_repo,
        lint_cfg,
        eslint_matcher,
        None,
        files,
        check_only,
        verified_stages,
    )
}

fn run_linters_with_warm_worker(
    slot_repo: &Path,
    lint_cfg: &LintConfig,
    eslint_matcher: Option<&GlobSet>,
    warm_lint: Option<(&Path, &Mutex<Option<WarmLintWorker>>)>,
    files: &[(String, String)],
    check_only: bool,
    verified_stages: &mut Vec<String>,
) -> Result<(), (&'static str, String)> {
    let biome_enabled = lint_cfg.biome.unwrap_or_else(|| has_biome_config(slot_repo));
    if biome_enabled {
        if let Err(err) = run_biome_on_slot(slot_repo, files, !check_only) {
            return Err(("biome-check", err));
        }
        verified_stages.push("biome-check".to_string());
    }

    let prettier_enabled = lint_cfg
        .prettier
        .unwrap_or_else(|| !biome_enabled && has_prettier_config(slot_repo));
    if prettier_enabled {
        match run_prettier_on_slot(slot_repo, files, check_only, lint_cfg.prettier == Some(true)) {
            Ok(true) => verified_stages.push("prettier".to_string()),
            Ok(false) => {}
            Err(err) => return Err(("prettier", err)),
        }
    }

    let oxlint_enabled = lint_cfg
        .oxlint
        .unwrap_or_else(|| slot_repo.join(".oxlintrc.json").is_file());
    if oxlint_enabled {
        match run_oxlint_on_slot(slot_repo, files, lint_cfg.oxlint == Some(true)) {
            Ok(true) => verified_stages.push("oxlint".to_string()),
            Ok(false) => {}
            Err(err) => return Err(("oxlint", err)),
        }
    }

    if let Some(matcher) = eslint_matcher {
        let matched: Vec<(&str, &str)> = files
            .iter()
            .filter(|(p, _)| matcher.is_match(p))
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();

        if !matched.is_empty() {
            let touches_eslint_cfg = files.iter().any(|(p, _)| {
                let name = Path::new(p).file_name().and_then(|n| n.to_str()).unwrap_or(p);
                name == "package.json"
                    || name.starts_with("eslint.config.")
                    || name.starts_with(".eslintrc")
            });
            let mut handled_in_mem = false;
            if !touches_eslint_cfg {
                if let Some((repo_root, wl_mutex)) = warm_lint {
                    let owned_disk: Vec<String>;
                    let refs: Option<Vec<(&str, &str)>> = if check_only {
                        Some(matched.clone())
                    } else {
                        owned_disk = matched
                            .iter()
                            .filter_map(|(rel, _)| fs::read_to_string(slot_repo.join(rel)).ok())
                            .collect();
                        (owned_disk.len() == matched.len()).then(|| {
                            matched
                                .iter()
                                .zip(owned_disk.iter())
                                .map(|((rel, _), code)| (*rel, code.as_str()))
                                .collect()
                        })
                    };
                    if let Some(ref_slice) = refs {
                        if let Ok(mut wl_guard) = wl_mutex.lock() {
                            if wl_guard.is_none() {
                                *wl_guard = WarmLintWorker::try_spawn(repo_root, Some(matcher));
                            }
                            if let Some(wl) = wl_guard.as_mut() {
                                if let Some(outcome) = wl.lint_eslint_in_memory(&ref_slice) {
                                    handled_in_mem = true;
                                    if let Err(err) = outcome {
                                        return Err(("eslint", err));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if !handled_in_mem {
                if let Err(err) = run_scoped_eslint_on_slot(slot_repo, matcher, files) {
                    return Err(("eslint", err));
                }
            }
        }
        verified_stages.push("eslint".to_string());
    }

    Ok(())
}

fn run_biome_on_slot(
    slot_repo: &Path,
    written: &[(String, String)],
    write: bool,
) -> Result<(), String> {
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

    let biome_bin = resolve_fast_biome_bin(slot_repo);

    let mut cmd = Command::new(biome_bin);
    cmd.current_dir(slot_repo);
    if write {
        cmd.args(["check", "--write", "--no-errors-on-unmatched"]);
    } else {
        cmd.args(["check", "--no-errors-on-unmatched"]);
    }
    cmd.args(&targets);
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

fn run_prettier_on_slot(
    slot_repo: &Path,
    written: &[(String, String)],
    check_only: bool,
    force: bool,
) -> Result<bool, String> {
    let local_prettier = slot_repo.join("node_modules/.bin/prettier");
    let prettier_bin = if local_prettier.is_file() {
        local_prettier
    } else if force {
        PathBuf::from("prettier")
    } else {
        return Ok(false);
    };

    let targets: Vec<&str> = written
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| {
            p.ends_with(".ts")
                || p.ends_with(".tsx")
                || p.ends_with(".js")
                || p.ends_with(".jsx")
                || p.ends_with(".mjs")
                || p.ends_with(".cjs")
                || p.ends_with(".json")
                || p.ends_with(".css")
                || p.ends_with(".scss")
                || p.ends_with(".md")
                || p.ends_with(".yaml")
                || p.ends_with(".yml")
                || p.ends_with(".html")
        })
        .collect();
    if targets.is_empty() {
        return Ok(true);
    }

    let mut cmd = Command::new(prettier_bin);
    cmd.current_dir(slot_repo)
        .args([if check_only { "--check" } else { "--write" }, "--ignore-unknown"])
        .args(&targets);
    for (k, _) in std::env::vars() {
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }

    let out = cmd.output().map_err(|e| format!("prettier spawn: {e}"))?;
    if !out.status.success() {
        let diag = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return Err(diag.trim().to_string());
    }
    Ok(true)
}

fn run_oxlint_on_slot(
    slot_repo: &Path,
    written: &[(String, String)],
    force: bool,
) -> Result<bool, String> {
    let has_cfg = slot_repo.join(".oxlintrc.json").is_file();
    let local_oxlint = slot_repo.join("node_modules/.bin/oxlint");
    let oxlint_bin = if local_oxlint.is_file() {
        local_oxlint
    } else if force {
        PathBuf::from("oxlint")
    } else {
        return Ok(false);
    };

    let targets: Vec<&str> = written
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| {
            p.ends_with(".ts")
                || p.ends_with(".tsx")
                || p.ends_with(".js")
                || p.ends_with(".jsx")
                || p.ends_with(".mjs")
                || p.ends_with(".cjs")
                || p.ends_with(".mts")
                || p.ends_with(".cts")
        })
        .collect();
    if targets.is_empty() {
        return Ok(true);
    }

    let mut cmd = Command::new(oxlint_bin);
    cmd.current_dir(slot_repo);
    if has_cfg {
        cmd.args(["-c", ".oxlintrc.json"]);
    }
    cmd.args(&targets);
    for (k, _) in std::env::vars() {
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }

    let out = cmd.output().map_err(|e| format!("oxlint spawn: {e}"))?;
    if !out.status.success() {
        let diag = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return Err(diag.trim().to_string());
    }
    Ok(true)
}

fn build_eslint_matcher(repo_root: &Path, lint_cfg: &LintConfig) -> Option<GlobSet> {
    if lint_cfg.eslint == Some(false) {
        return None;
    }
    let forced = lint_cfg.eslint == Some(true);
    let eslint_bin = repo_root.join("node_modules/.bin/eslint");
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

    if !forced && (!eslint_bin.is_file() || !has_cfg) {
        return None;
    }

    let mut builder = GlobSetBuilder::new();
    if !lint_cfg.eslint_globs.is_empty() {
        for pat in &lint_cfg.eslint_globs {
            if let Ok(g) = Glob::new(pat) {
                builder.add(g);
            }
        }
    } else if repo_root.join("apps/web").is_dir() && repo_root.join("server").is_dir() {
        // Match sovereign-decks scoped pre-commit ESLint gates when apps/web + server exist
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

    let local_eslint = slot_repo.join("node_modules/.bin/eslint");
    let eslint_bin = if local_eslint.is_file() {
        local_eslint
    } else {
        PathBuf::from("eslint")
    };
    let mut cmd = Command::new(eslint_bin);
    cmd.current_dir(slot_repo)
        .args(["--no-warn-ignored", "--no-error-on-unmatched-pattern"])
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_safe_rel_path_accepts_and_normalizes() {
        assert_eq!(
            validate_safe_rel_path("src/billing/tax.ts").unwrap(),
            "src/billing/tax.ts"
        );
        assert_eq!(
            validate_safe_rel_path("./src/billing/tax.ts").unwrap(),
            "src/billing/tax.ts"
        );
        assert_eq!(
            validate_safe_rel_path("././src/./tax.ts").unwrap(),
            "src/tax.ts"
        );
        assert_eq!(validate_safe_rel_path(".gitignore").unwrap(), ".gitignore");
        assert_eq!(
            validate_safe_rel_path(".github/workflows/ci.yml").unwrap(),
            ".github/workflows/ci.yml"
        );
    }

    #[test]
    fn test_validate_safe_rel_path_rejects_unsafe_inputs() {
        for bad in [
            "",
            ".",
            "./",
            "./.",
            "/etc/passwd",
            "//etc/passwd",
            "\\windows\\system32",
            "C:/Users/alice/file.ts",
            "C:\\Users\\alice\\file.ts",
            "d:relative.ts",
            "..",
            "../outside.ts",
            "src/../../outside.ts",
            "src/..\\outside.ts",
            "src/foo\0bar.ts",
            ".git",
            ".git/config",
            "./.git/HEAD",
            "packages/sub/.git/hooks/pre-commit",
            ".git\\config",
        ] {
            assert!(
                validate_safe_rel_path(bad).is_err(),
                "expected rejection for unsafe path: {bad:?}"
            );
        }
    }

    #[test]
    fn test_apply_single_hunk_tier1_exact_and_ambiguous() {
        let buf = "const a = 1;\nconst b = 2;\nconst c = 3;\n";
        let patch = HunkPatch {
            old: "const b = 2;".to_string(),
            new: "const b = 42;".to_string(),
        };
        let out = apply_single_hunk(buf, &patch, "src/a.ts", 0).unwrap();
        assert_eq!(out, "const a = 1;\nconst b = 42;\nconst c = 3;\n");

        let dup_buf = "const x = 1;\nconst x = 1;\n";
        let dup_patch = HunkPatch {
            old: "const x = 1;".to_string(),
            new: "const x = 2;".to_string(),
        };
        let err = apply_single_hunk(dup_buf, &dup_patch, "src/dup.ts", 0).unwrap_err();
        assert!(err.contains("matched 2 locations"), "unexpected err: {err}");
    }

    #[test]
    fn test_apply_single_hunk_tier2_crlf_normalization_restores_crlf() {
        let crlf_buf = "export function add(a: number, b: number) {\r\n  return a + b;\r\n}\r\n";
        let lf_patch = HunkPatch {
            old: "export function add(a: number, b: number) {\n  return a + b;\n}".to_string(),
            new: "export function add(a: number, b: number) {\n  return a + b + 1;\n}".to_string(),
        };
        let out = apply_single_hunk(crlf_buf, &lf_patch, "src/math.ts", 0).unwrap();
        assert_eq!(
            out,
            "export function add(a: number, b: number) {\r\n  return a + b + 1;\r\n}\r\n"
        );

        // Opposite direction: LF file patched with CRLF old/new keeps LF
        let lf_buf = "line1\nline2\nline3\n";
        let crlf_patch = HunkPatch {
            old: "line1\r\nline2".to_string(),
            new: "line1\r\nlineTwo".to_string(),
        };
        let out_lf = apply_single_hunk(lf_buf, &crlf_patch, "src/lf.ts", 0).unwrap();
        assert_eq!(out_lf, "line1\nlineTwo\nline3\n");
    }

    #[test]
    fn test_apply_single_hunk_tier3_trailing_whitespace_unique_and_ambiguous() {
        let buf = "function calc() {   \n  const total = 10; \t\n  return total;\n}\n";
        let patch = HunkPatch {
            old: "function calc() {\n  const total = 10;\n  return total;".to_string(),
            new: "function calc() {\n  const total = 20;\n  return total;".to_string(),
        };
        let out = apply_single_hunk(buf, &patch, "src/calc.ts", 0).unwrap();
        assert_eq!(
            out,
            "function calc() {\n  const total = 20;\n  return total;\n}\n"
        );

        // Tier 3 with CRLF + trailing whitespace preserves CRLF
        let crlf_ws = "a   \r\nb\r\nc\r\n";
        let p_ws = HunkPatch {
            old: "a\nb".to_string(),
            new: "x\ny".to_string(),
        };
        let out_crlf = apply_single_hunk(crlf_ws, &p_ws, "src/ws.ts", 0).unwrap();
        assert_eq!(out_crlf, "x\r\ny\r\nc\r\n");

        // Tier 3 rejects ambiguous matches
        let ambig_buf = "foo  \nbar\nbaz\nfoo\t\nbar\n";
        let ambig_patch = HunkPatch {
            old: "foo\nbar".to_string(),
            new: "qux\nbar".to_string(),
        };
        let err = apply_single_hunk(ambig_buf, &ambig_patch, "src/ambig.ts", 0).unwrap_err();
        assert!(err.contains("matched 2 locations"), "unexpected err: {err}");
    }

    #[test]
    fn test_apply_single_hunk_miss_reports_closest_lines_hint() {
        let buf = [
            "import { tax } from './tax';",
            "",
            "export function computeSubtotal(items: number[]) {",
            "  let sum = 0;",
            "  for (const item of items) {",
            "    sum += item;",
            "  }",
            "  return sum;",
            "}",
            "",
            "export const VERSION = 1;",
        ]
        .join("\n");

        let miss = HunkPatch {
            old: "export function computeSubtotal(items: number[]) {\n  return items.reduce((a, b) => a + b, 0);\n}".to_string(),
            new: "export function computeSubtotal() { return 0; }".to_string(),
        };
        let err = apply_single_hunk(&buf, &miss, "src/subtotal.ts", 0).unwrap_err();
        assert!(
            err.contains("closest lines L3-L5:\n"),
            "expected closest lines L3-L5 hint, got: {err}"
        );
        assert!(err.contains("computeSubtotal"), "expected snippet context: {err}");
    }

    #[test]
    fn test_run_biome_check_skips_when_config_absent() {
        let tmp = std::env::temp_dir().join(format!(
            "txd_no_biome_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let written = vec![("src/a.ts".to_string(), "const   x=1".to_string())];
        assert!(!has_biome_config(&tmp));
        let mut stages = Vec::new();
        assert!(
            run_linters_with_config(&tmp, &LintConfig::default(), None, &written, false, &mut stages)
                .is_ok()
        );
        assert!(stages.is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_formatter_and_linter_auto_detection_and_config_overrides() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = std::env::temp_dir().join(format!(
            "txd_fmt_detect_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let bin_dir = tmp.join("node_modules/.bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::write(tmp.join("src/a.ts"), "export const x = 1;\n").unwrap();

        let make_fake_bin = |name: &str, out_file: &str| {
            let p = bin_dir.join(name);
            fs::write(&p, format!("#!/bin/sh\necho \"$@\" > {out_file}\nexit 0\n")).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        make_fake_bin("biome", "biome.args");
        make_fake_bin("prettier", "prettier.args");
        make_fake_bin("oxlint", "oxlint.args");
        make_fake_bin("eslint", "eslint.args");

        let written = vec![("src/a.ts".to_string(), "export const x = 1;\n".to_string())];
        let default_cfg = LintConfig::default();

        // Without config files, neither Biome, Prettier, Oxlint, nor ESLint runs
        let mut stages = Vec::new();
        run_linters_with_config(&tmp, &default_cfg, None, &written, false, &mut stages).unwrap();
        assert!(stages.is_empty());

        // Add `.prettierrc.json` -> Prettier runs `--write` and `--check`
        fs::write(tmp.join(".prettierrc.json"), "{}").unwrap();
        stages.clear();
        run_linters_with_config(&tmp, &default_cfg, None, &written, false, &mut stages).unwrap();
        assert_eq!(stages, vec!["prettier"]);
        assert!(fs::read_to_string(tmp.join("prettier.args")).unwrap().contains("--write"));

        stages.clear();
        run_linters_with_config(&tmp, &default_cfg, None, &written, true, &mut stages).unwrap();
        assert_eq!(stages, vec!["prettier"]);
        assert!(fs::read_to_string(tmp.join("prettier.args")).unwrap().contains("--check"));

        // Add `biome.jsonc` -> Biome runs, Prettier is suppressed automatically
        fs::write(tmp.join("biome.jsonc"), "{}").unwrap();
        assert!(has_biome_config(&tmp));
        stages.clear();
        run_linters_with_config(&tmp, &default_cfg, None, &written, false, &mut stages).unwrap();
        assert_eq!(stages, vec!["biome-check"]);

        // Explicit `biome = Some(false)` skips Biome and lets Prettier auto-run!
        let skip_biome_cfg = LintConfig {
            biome: Some(false),
            ..Default::default()
        };
        stages.clear();
        run_linters_with_config(&tmp, &skip_biome_cfg, None, &written, false, &mut stages).unwrap();
        assert_eq!(stages, vec!["prettier"]);

        // Explicit `prettier = Some(true)` runs alongside Biome; `oxlint = Some(false)` suppresses `.oxlintrc.json`
        fs::write(tmp.join(".oxlintrc.json"), "{}").unwrap();
        let both_cfg = LintConfig {
            biome: Some(true),
            prettier: Some(true),
            oxlint: Some(false),
            ..Default::default()
        };
        stages.clear();
        run_linters_with_config(&tmp, &both_cfg, None, &written, false, &mut stages).unwrap();
        assert_eq!(stages, vec!["biome-check", "prettier"]);

        // Auto Oxlint runs when `.oxlintrc.json` is present
        stages.clear();
        run_linters_with_config(&tmp, &default_cfg, None, &written, false, &mut stages).unwrap();
        assert_eq!(stages, vec!["biome-check", "oxlint"]);
        assert!(fs::read_to_string(tmp.join("oxlint.args")).unwrap().contains("src/a.ts"));

        // ESLint config + `eslint = Some(false)` + custom `eslint_globs`
        fs::write(tmp.join("eslint.config.js"), "export default [];\n").unwrap();
        assert!(build_eslint_matcher(&tmp, &LintConfig { eslint: Some(false), ..Default::default() }).is_none());
        let custom_globs_cfg = LintConfig {
            eslint: Some(true),
            eslint_globs: vec!["custom/**/*.tsx".to_string()],
            ..Default::default()
        };
        let matcher = build_eslint_matcher(&tmp, &custom_globs_cfg).unwrap();
        assert!(matcher.is_match("custom/Button.tsx"));
        assert!(!matcher.is_match("src/a.ts"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_resolve_mutations_validates_paths_and_applies_fuzzy_hunks() {
        let tmp = std::env::temp_dir().join(format!(
            "txd_resolve_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::write(tmp.join("src/a.ts"), "export const a = 1;  \r\nexport const b = 2;\r\n").unwrap();

        // Rejects unsafe path in `path`, `from`, `to`
        let bad_edit = FileEdit {
            path: "../escape.ts".to_string(),
            content: Some("x".to_string()),
            ..Default::default()
        };
        assert!(resolve_mutations(&tmp, vec![bad_edit]).is_err());

        let bad_git_rename = FileEdit {
            from: Some("src/a.ts".to_string()),
            to: Some(".git/hooks/pre-commit".to_string()),
            ..Default::default()
        };
        assert!(resolve_mutations(&tmp, vec![bad_git_rename]).is_err());

        // Rename + fuzzy Tier 3 hunk patch (CRLF + trailing whitespace) succeeds
        let ok_rename = FileEdit {
            from: Some("./src/a.ts".to_string()),
            to: Some("./src/a_renamed.ts".to_string()),
            patches: vec![HunkPatch {
                old: "export const a = 1;\nexport const b = 2;".to_string(),
                new: "export const a = 10;\nexport const b = 2;".to_string(),
            }],
            ..Default::default()
        };
        let (written, deleted) = resolve_mutations(&tmp, vec![ok_rename]).unwrap();
        assert_eq!(deleted, vec!["src/a.ts"]);
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].0, "src/a_renamed.ts");
        assert_eq!(
            written[0].1,
            "export const a = 10;\r\nexport const b = 2;\r\n"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_singleton_flock_blocks_duplicate_holder() {
        let tmp = std::env::temp_dir().join(format!(
            "txd_flock_{}_{}.lock",
            std::process::id(),
            now_epoch_ms()
        ));
        let f1 = OpenOptions::new()
            .create(true)
            .write(true)
            .open(&tmp)
            .unwrap();
        assert!(matches!(
            flock_try_exclusive(&f1).unwrap(),
            TryLockResult::Acquired
        ));

        let f2 = OpenOptions::new()
            .create(true)
            .write(true)
            .open(&tmp)
            .unwrap();
        assert!(matches!(
            flock_try_exclusive(&f2).unwrap(),
            TryLockResult::WouldBlock
        ));

        drop(f1);
        assert!(matches!(
            flock_try_exclusive(&f2).unwrap(),
            TryLockResult::Acquired
        ));
        drop(f2);
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn test_capture_repo_fingerprint_detects_head_lockfile_and_invariants_changes() {
        let tmp = std::env::temp_dir().join(format!(
            "txd_fp_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let run_git = |args: &[&str]| {
            let st = Command::new("/usr/bin/git")
                .current_dir(&tmp)
                .args(args)
                .output()
                .unwrap();
            assert!(
                st.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&st.stderr)
            );
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@txd.local"]);
        run_git(&["config", "user.name", "txd test"]);
        fs::write(tmp.join("a.txt"), "v1\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "init"]);

        let gp = GitPaths::resolve(&tmp).unwrap();
        let fp1 = capture_repo_fingerprint(&gp);
        assert_eq!(fp1.head_sha, head_commit_sha(&tmp));
        assert!(fp1.lockfile_mtime_ns.is_none());
        assert!(fp1.invariants_mtime_ns.is_none());

        fs::write(tmp.join("bun.lock"), "lock-v1").unwrap();
        fs::create_dir_all(tmp.join(".claude")).unwrap();
        fs::write(tmp.join(".claude/invariants.yaml"), "modes: {}\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "add lock + inv"]);

        let fp2 = capture_repo_fingerprint(&gp);
        assert_ne!(fp1.head_sha, fp2.head_sha);
        assert_eq!(fp2.head_sha, head_commit_sha(&tmp));
        assert!(fp2.lockfile_mtime_ns.is_some());
        assert!(fp2.invariants_mtime_ns.is_some());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_daemon_request_wire_deserialization() {
        let v1 = parse_daemon_request_json(r#"{"op":"verify_worktree"}"#).unwrap();
        assert!(matches!(v1, DaemonRequest::VerifyWorktree));

        let v2 = parse_daemon_request_json(r#"{"op":"status"}"#).unwrap();
        assert!(matches!(v2, DaemonRequest::Status));

        // Legacy wire compatibility: `apply_dry_run` normalizes to `Apply { dry_run: true }`
        let v3 = parse_daemon_request_json(
            r#"{"op":"apply_dry_run","edits":[],"branch":null,"message":null,"agent_id":null}"#,
        )
        .unwrap();
        assert!(matches!(v3, DaemonRequest::Apply { dry_run: true, .. }));

        // Canonical unified `Apply` with explicit `dry_run: true` and defaulted `dry_run: false`
        let v4 = parse_daemon_request_json(
            r#"{"op":"apply","edits":[],"branch":null,"message":null,"agent_id":null,"dry_run":true}"#,
        )
        .unwrap();
        assert!(matches!(v4, DaemonRequest::Apply { dry_run: true, .. }));

        let v5 = parse_daemon_request_json(
            r#"{"op":"apply","edits":[],"branch":null,"message":null,"agent_id":null}"#,
        )
        .unwrap();
        assert!(matches!(v5, DaemonRequest::Apply { dry_run: false, .. }));
    }

    #[test]
    fn test_ping_version_handshake_on_unix_socket() {
        let sock = PathBuf::from(format!("/tmp/txd_pv_{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let srv_handle = std::thread::spawn(move || {
            // 1st connection: matching version
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = String::new();
                let _ = BufReader::new(s.try_clone().unwrap()).read_line(&mut req);
                let _ = write_json(
                    &mut s,
                    &serde_json::json!({
                        "pong": true,
                        "version": env!("CARGO_PKG_VERSION"),
                        "pid": std::process::id(),
                    }),
                );
            }
            // 2nd connection: stale version
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = String::new();
                let _ = BufReader::new(s.try_clone().unwrap()).read_line(&mut req);
                let _ = write_json(
                    &mut s,
                    &serde_json::json!({
                        "pong": true,
                        "version": "0.0.1-stale",
                        "pid": 99999,
                    }),
                );
            }
        });

        assert!(daemon_version_matches(&sock));
        assert!(!daemon_version_matches(&sock));

        srv_handle.join().unwrap();
        let _ = fs::remove_file(&sock);
    }

    fn make_test_daemon(
        tag: &str,
        files: &[(&str, &str)],
        runner_cmd: Option<&str>,
    ) -> (PathBuf, Arc<DaemonState>) {
        let base = std::env::temp_dir().join(format!(
            "txd_daemon_{}_{}_{}",
            tag,
            std::process::id(),
            now_epoch_ms()
        ));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let slots_root = base.join("slots");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&slots_root).unwrap();

        let git = |args: &[&str]| {
            let s = Command::new("/usr/bin/git")
                .current_dir(&repo)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "Test"]);
        for (rel, content) in files {
            let full = repo.join(rel);
            if let Some(p) = full.parent() {
                fs::create_dir_all(p).unwrap();
            }
            fs::write(&full, content).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-q", "--no-verify", "-m", "init"]);

        let gp = GitPaths::resolve(&repo).unwrap();
        let db = StateDb::open(&gp).unwrap();
        index_repository(&gp.worktree_root, &db).unwrap();
        let ws_meta = discover_workspace_meta(&gp.worktree_root);
        let repo_cfg = RepoConfig::default();
        let runner_kind = match runner_cmd {
            Some(cmd) => RunnerKind::Custom(cmd.to_string()),
            None => RunnerKind::Custom("true".to_string()),
        };
        let runner_options = RunnerOptions {
            runner: runner_kind.clone(),
            timeout: Duration::from_secs(15),
        };
        let slots = SlotPool::new_with_options(
            &gp.worktree_root,
            &slots_root,
            2,
            &ws_meta,
            &runner_options,
        )
        .unwrap();
        let lockfile_sha = compute_lockfile_hash(&gp.worktree_root);
        let fingerprint = capture_repo_fingerprint(&gp);
        let state = Arc::new(DaemonState {
            git_paths: gp,
            repo_cfg,
            runner_kind,
            db: Mutex::new(db),
            invariants: Mutex::new(InvariantEngine::load(&repo)),
            ws_meta: Mutex::new(ws_meta),
            eslint_matcher: Mutex::new(None),
            lockfile_sha: Mutex::new(lockfile_sha),
            fingerprint: Mutex::new(fingerprint),
            ts: Mutex::new(None),
            warm_lint: Mutex::new(None),
            slots,
            slot_count: 2,
            fmt_sem: CountingSemaphore::new(4),
            promote_lock: Mutex::new(()),
            verify_staged_lock: Mutex::new(()),
            shutdown: AtomicBool::new(false),
            started_at: Instant::now(),
            last_activity_ms: AtomicU64::new(now_epoch_ms()),
            in_flight: AtomicUsize::new(0),
        });
        (base, state)
    }

    #[test]
    fn test_apply_rejects_path_locked_by_another_agent() {
        let (base, state) = make_test_daemon(
            "lock_enforce",
            &[("src/a.js", "export const a = 1;\n")],
            None,
        );
        // Agent A acquires lock on src/a.js::a.
        assert!(
            state
                .db
                .lock()
                .unwrap()
                .acquire_symbol_lock("src/a.js", "a", "agent-a")
                .unwrap()
                .is_none()
        );

        let edit_a = || {
            vec![FileEdit {
                path: "src/a.js".to_string(),
                content: Some("export const a = 2;\n".to_string()),
                ..Default::default()
            }]
        };

        // Agent B must be rejected with lock_conflict.
        let resp_b = execute_apply(&state, edit_a(), None, None, Some("agent-b"), false);
        assert!(!resp_b.ok, "expected agent-b to be blocked by agent-a lock");
        assert_eq!(resp_b.stage_failed.as_deref(), Some("lock_conflict"));

        // Anonymous apply (agent_id: None) must ALSO be rejected.
        let resp_anon = execute_apply(&state, edit_a(), None, None, None, false);
        assert!(!resp_anon.ok, "expected anonymous apply to be blocked by agent-a lock");
        assert_eq!(resp_anon.stage_failed.as_deref(), Some("lock_conflict"));

        // Live file untouched so far.
        assert_eq!(
            fs::read_to_string(state.git_paths.worktree_root.join("src/a.js")).unwrap(),
            "export const a = 1;\n"
        );

        // Lock holder (agent-a) succeeds and releases its lock.
        let resp_a = execute_apply(&state, edit_a(), None, None, Some("agent-a"), false);
        assert!(resp_a.ok, "expected lock owner agent-a to succeed: {:?}", resp_a.errors);
        assert!(
            state
                .db
                .lock()
                .unwrap()
                .locks_for_paths(&["src/a.js".to_string()])
                .unwrap()
                .is_empty()
        );

        state.slots.shutdown_all();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_apply_rejects_concurrent_lost_update_and_write_skew() {
        // Custom runner deterministically mutates live_repo WHILE slot is verifying,
        // exercising both same-file lost update and cross-file write skew.
        let base_a = std::env::temp_dir().join(format!(
            "txd_cas_marker_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let _ = fs::remove_dir_all(&base_a);
        fs::create_dir_all(&base_a).unwrap();
        let trigger_file = base_a.join("live_target.txt");
        let runner_script = format!(
            "sh -c 'tgt=$(cat \"{}\" 2>/dev/null || true); if [ -n \"$tgt\" ]; then printf \"// concurrent live edit\\n\" >> \"$tgt\"; fi'",
            trigger_file.display()
        );

        let (base, state) = make_test_daemon(
            "promote_cas",
            &[
                ("src/a.js", "export const a = 1;\n"),
                ("src/b.js", "export const b = 1;\n"),
                ("src/a.test.js", "import './a.js';\nimport './b.js';\n"),
            ],
            Some(&runner_script),
        );
        let live_a = state.git_paths.worktree_root.join("src/a.js");
        let live_b = state.git_paths.worktree_root.join("src/b.js");

        // 1. Same-file lost update: live_a changes mid-verification -> promote must reject!
        fs::write(&trigger_file, live_a.to_string_lossy().as_bytes()).unwrap();
        let resp_lu = execute_apply(
            &state,
            vec![FileEdit {
                path: "src/a.js".to_string(),
                content: Some("export const a = 2;\n".to_string()),
                ..Default::default()
            }],
            None,
            None,
            Some("agent-a"),
            false,
        );
        assert!(
            !resp_lu.ok,
            "expected promote CAS to reject same-file lost update"
        );
        assert_eq!(resp_lu.stage_failed.as_deref(), Some("conflict"));
        assert!(
            fs::read_to_string(&live_a)
                .unwrap()
                .contains("concurrent live edit"),
            "concurrent live edit on a.js must not be silently overwritten"
        );

        // Reset live_a cleanly to HEAD for write-skew test.
        fs::write(&live_a, "export const a = 1;\n").unwrap();

        // 2. Cross-file write skew: tx edits a.js, while live_b changes mid-verification -> reject!
        fs::write(&trigger_file, live_b.to_string_lossy().as_bytes()).unwrap();
        let resp_ws = execute_apply(
            &state,
            vec![FileEdit {
                path: "src/a.js".to_string(),
                content: Some("export const a = 3;\n".to_string()),
                ..Default::default()
            }],
            None,
            None,
            Some("agent-a"),
            false,
        );
        assert!(
            !resp_ws.ok,
            "expected promote CAS to reject cross-file write skew"
        );
        assert_eq!(resp_ws.stage_failed.as_deref(), Some("conflict"));
        assert_eq!(
            fs::read_to_string(&live_a).unwrap(),
            "export const a = 1;\n",
            "a.js must not promote into an untested (a=3, b=modified) live combination"
        );

        // 3. Sequential (non-conflicting) chained applies still succeed cleanly.
        fs::write(&live_a, "export const a = 1;\n").unwrap();
        fs::write(&live_b, "export const b = 1;\n").unwrap();
        let _ = fs::remove_file(&trigger_file);
        let r_seq1 = execute_apply(
            &state,
            vec![FileEdit {
                path: "src/a.js".to_string(),
                content: Some("export const a = 10;\n".to_string()),
                ..Default::default()
            }],
            None,
            None,
            Some("agent-a"),
            false,
        );
        assert!(r_seq1.ok, "sequential apply 1 should succeed: {:?}", r_seq1.errors);
        let r_seq2 = execute_apply(
            &state,
            vec![FileEdit {
                path: "src/b.js".to_string(),
                content: Some("export const b = 20;\n".to_string()),
                ..Default::default()
            }],
            None,
            None,
            Some("agent-a"),
            false,
        );
        assert!(r_seq2.ok, "sequential chained apply 2 should succeed: {:?}", r_seq2.errors);
        assert_eq!(fs::read_to_string(&live_a).unwrap(), "export const a = 10;\n");
        assert_eq!(fs::read_to_string(&live_b).unwrap(), "export const b = 20;\n");

        state.slots.shutdown_all();
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&base_a);
    }

    #[test]
    fn test_apply_branch_isolates_dirty_worktree_and_advances_tip() {
        // Runner fails if the CoW slot sees dirty live_repo a.js or untracked junk.js!
        let runner_cmd = "sh -c 'grep -q \"export const a = 1;\" src/a.js && test ! -e src/junk.js'";
        let (base, state) = make_test_daemon(
            "branch_clean",
            &[
                ("src/a.js", "export const a = 1;\n"),
                ("src/b.js", "export const b = 1;\n"),
                ("src/b.test.js", "import './b.js';\nimport './a.js';\n"),
            ],
            Some(runner_cmd),
        );

        // Dirty live worktree AND poison warm slots via verify_worktree so slot.repo_dir actually
        // holds dirty a.js and untracked junk.js before branch-mode runs.
        let live_a = state.git_paths.worktree_root.join("src/a.js");
        let live_junk = state.git_paths.worktree_root.join("src/junk.js");
        fs::write(&live_a, "export const a = 'DIRTY_UNCOMMITTED';\n").unwrap();
        fs::write(&live_junk, "export const junk = true;\n").unwrap();
        let dirty_check = execute_verify_worktree(&state);
        assert!(
            !dirty_check.ok,
            "worktree verify should see dirty a.js and fail runner"
        );

        // 1. First branch commit on feat/clean must verify against clean HEAD (a=1, no junk.js).
        let r1 = execute_apply(
            &state,
            vec![FileEdit {
                path: "src/b.js".to_string(),
                content: Some("export const b = 2;\n".to_string()),
                ..Default::default()
            }],
            Some("feat/clean"),
            Some("commit 1"),
            Some("agent-a"),
            false,
        );
        assert!(r1.ok, "branch commit 1 should verify cleanly against HEAD: {:?}", r1.errors);
        let c1 = r1.commit_sha.expect("commit 1 sha");

        // Live dirty worktree must remain untouched.
        assert_eq!(
            fs::read_to_string(&live_a).unwrap(),
            "export const a = 'DIRTY_UNCOMMITTED';\n"
        );
        assert!(live_junk.exists());

        // 2. Second branch commit patches b.js from 2 -> 3 (must read b=2 from branch tip c1, not HEAD b=1!).
        let r2 = execute_apply(
            &state,
            vec![FileEdit {
                path: "src/b.js".to_string(),
                patches: vec![HunkPatch {
                    old: "export const b = 2;".to_string(),
                    new: "export const b = 3;".to_string(),
                }],
                ..Default::default()
            }],
            Some("feat/clean"),
            Some("commit 2"),
            Some("agent-a"),
            false,
        );
        assert!(r2.ok, "branch commit 2 should chain onto c1: {:?}", r2.errors);
        let c2 = r2.commit_sha.expect("commit 2 sha");
        assert_ne!(c1, c2);
        let parent_out = Command::new("/usr/bin/git")
            .current_dir(&state.git_paths.worktree_root)
            .args(["rev-parse", &format!("{c2}^1")])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&parent_out.stdout).trim(), c1);

        state.slots.shutdown_all();
        let _ = fs::remove_dir_all(&base);
    }
}
