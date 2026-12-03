use crate::config::CodegenRule;
use crate::spec_index::{
    discover_workspace_packages, resolve_relative_tsconfig_extends, strip_jsonc,
};
use globset::{Glob, GlobMatcher};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct TsconfigScope {
    rel_dir_prefix: String, // "" for root, or e.g. "apps/web/"
    includes: Vec<GlobMatcher>,
    excludes: Vec<GlobMatcher>,
}

pub struct WarmTsServer {
    repo_root: PathBuf,
    scopes: Vec<TsconfigScope>,
    workspace_only_typecheck: bool,
    pending_seeds: Vec<(String, PathBuf)>,
    bootstrapped_web_typegen: bool,
    anchor_files: BTreeSet<String>,
    disk_sync_cache: BTreeMap<PathBuf, Option<(u128, u64)>>,
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    seq: u64,
}

impl WarmTsServer {
    pub fn has_tsserver(repo_root: &Path) -> bool {
        find_tsserver_js(repo_root).is_some()
    }

    /// Spawns a warm `tsserver` when TypeScript is installed in the repository, returning `None`
    /// cleanly on JS-only repositories without TypeScript.
    pub fn try_spawn_and_warm(repo_root: &Path) -> Option<Self> {
        find_tsserver_js(repo_root)?;
        match Self::spawn_and_warm(repo_root) {
            Ok(srv) => Some(srv),
            Err(err) => {
                eprintln!("txd: warm tsserver disabled: {err}");
                None
            }
        }
    }

    pub fn spawn_and_warm(repo_root: &Path) -> Result<Self, String> {
        let tsserver = find_tsserver_js(repo_root)
            .ok_or_else(|| format!("tsserver.js not found under {}", repo_root.display()))?;

        let mut child = Command::new("node")
            .arg(&tsserver)
            .arg("--disableAutomaticTypingAcquisition")
            .arg("--suppressDiagnosticEvents")
            .arg("--useSingleInferredProject")
            .current_dir(repo_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|e| format!("failed to spawn tsserver: {e}"))?;

        let stdin = child.stdin.take().ok_or("missing tsserver stdin")?;
        let stdout = child.stdout.take().ok_or("missing tsserver stdout")?;
        let workspace_only_typecheck = is_workspace_filtered_typecheck(repo_root);
        let scopes = load_tsconfig_scopes_filtered(repo_root, workspace_only_typecheck);
        // Discover one candidate anchor per `tsconfig.json`, but open them lazily per touched
        // workspace so cold/multi-worktree daemons don't load unused TypeCheckers upfront.
        let pending_seeds = discover_seed_entries_per_tsconfig(repo_root, workspace_only_typecheck);

        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            scopes,
            workspace_only_typecheck,
            pending_seeds,
            bootstrapped_web_typegen: false,
            anchor_files: BTreeSet::new(),
            disk_sync_cache: BTreeMap::new(),
            child,
            stdin,
            reader: BufReader::new(stdout),
            seq: 0,
        })
    }

    pub fn warm_for_paths(&mut self, rel_paths: &[String]) {
        let _ = self.ensure_anchors_for_rel_paths(rel_paths);
    }

    fn ensure_anchors_for_rel_paths(&mut self, rel_paths: &[String]) -> Result<(), String> {
        let mut to_open = Vec::new();
        for rel in rel_paths {
            let Some(pos) = self
                .pending_seeds
                .iter()
                .position(|(prefix, _)| prefix.is_empty() || rel.starts_with(prefix.as_str()))
            else {
                continue;
            };
            let (prefix, seed) = self.pending_seeds.remove(pos);
            if prefix == "apps/web/" && !self.bootstrapped_web_typegen {
                self.bootstrapped_web_typegen = true;
                bootstrap_missing_gitignored_typegen(&self.repo_root);
            }
            if !to_open.contains(&seed) {
                to_open.push(seed);
            }
        }
        if to_open.is_empty() {
            return Ok(());
        }

        let mut open_args = Vec::with_capacity(to_open.len());
        let mut warm_calls = Vec::with_capacity(to_open.len());
        for p in &to_open {
            let abs_s = p.to_string_lossy().to_string();
            self.anchor_files.insert(abs_s.clone());
            open_args.push(json!({
                "file": abs_s,
                "scriptKindName": script_kind_for_path(p)
            }));
            warm_calls.push((
                "semanticDiagnosticsSync",
                json!({ "file": p.to_string_lossy() }),
            ));
        }
        self.request("updateOpen", json!({ "openFiles": open_args }))?;
        let _ = self.request_batch(&warm_calls)?;
        Ok(())
    }

    /// Evaluates candidate edits, renames, and deletions purely in tsserver RAM across both
    /// modified files and their affected callers (`extra_check_rel_paths`), setting `scriptKindName`
    /// accurately (`.tsx` -> `"TSX"`, `.ts` -> `"TS"`).
    /// Deleted files are shadowed in memory as empty non-modules so any remaining importer fails
    /// immediately with TS2306/TS2305 before touching disk.
    /// Automatically respawns `tsserver` once if the worker exits or breaks mid-request.
    pub fn check_in_memory(
        &mut self,
        written_overrides: &[(PathBuf, String)],
        generated_overrides: &[(PathBuf, String)],
        deleted_rel_paths: &[PathBuf],
        extra_check_rel_paths: &[String],
    ) -> Result<Vec<String>, String> {
        match self.check_in_memory_once(
            written_overrides,
            generated_overrides,
            deleted_rel_paths,
            extra_check_rel_paths,
        ) {
            Ok(diags) => Ok(diags),
            Err(err) if is_tsserver_transport_error(&err) => {
                eprintln!("txd: warm tsserver transport failure ({err}); respawning once");
                *self = Self::spawn_and_warm(&self.repo_root)?;
                self.check_in_memory_once(
                    written_overrides,
                    generated_overrides,
                    deleted_rel_paths,
                    extra_check_rel_paths,
                )
            }
            Err(err) => Err(err),
        }
    }

    fn check_in_memory_once(
        &mut self,
        written_overrides: &[(PathBuf, String)],
        generated_overrides: &[(PathBuf, String)],
        deleted_rel_paths: &[PathBuf],
        extra_check_rel_paths: &[String],
    ) -> Result<Vec<String>, String> {
        let mut closed_before = Vec::new();
        let mut open_files = Vec::new();
        let mut overridden_set = BTreeSet::new();
        let mut transient_abs = Vec::new();

        for (rel, content) in written_overrides {
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            if is_generated_type_path(&rel_s) || !self.is_included_in_nearest_tsconfig(&rel_s) {
                continue;
            }
            overridden_set.insert(rel_s);
            let abs_path = self.repo_root.join(rel);
            let abs = abs_path.to_string_lossy().to_string();
            closed_before.push(abs.clone());
            transient_abs.push(abs.clone());
            open_files.push(json!({
                "file": abs,
                "fileContent": content,
                "scriptKindName": script_kind_for_path(&abs_path)
            }));
        }

        // Open generated codegen outputs (e.g. .react-router/types, .next/types) for module
        // resolution without running syntactic/semantic diagnostics directly on generated boilerplate.
        for (rel, content) in generated_overrides {
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            if overridden_set.contains(&rel_s) || !self.is_included_in_nearest_tsconfig(&rel_s) {
                continue;
            }
            overridden_set.insert(rel_s);
            let abs_path = self.repo_root.join(rel);
            let abs = abs_path.to_string_lossy().to_string();
            closed_before.push(abs.clone());
            transient_abs.push(abs.clone());
            open_files.push(json!({
                "file": abs,
                "fileContent": content,
                "scriptKindName": script_kind_for_path(&abs_path)
            }));
        }

        // Shadow deleted files as non-module buffers so broken imports fail semanticDiagnosticsSync
        for del_rel in deleted_rel_paths {
            let rel_s = del_rel.to_string_lossy().replace('\\', "/");
            if overridden_set.contains(&rel_s) {
                continue;
            }
            overridden_set.insert(rel_s);
            let abs_path = self.repo_root.join(del_rel);
            let abs = abs_path.to_string_lossy().to_string();
            closed_before.push(abs.clone());
            transient_abs.push(abs.clone());
            open_files.push(json!({
                "file": abs,
                "fileContent": "// deleted by txd transaction\n",
                "scriptKindName": script_kind_for_path(&abs_path)
            }));
        }

        let mut check_targets: Vec<(String, String)> = written_overrides
            .iter()
            .filter_map(|(r, _)| {
                let rel_s = r.to_string_lossy().replace('\\', "/");
                if (rel_s.ends_with(".ts") || rel_s.ends_with(".tsx"))
                    && !is_generated_type_path(&rel_s)
                    && self.is_included_in_nearest_tsconfig(&rel_s)
                {
                    Some((
                        rel_s,
                        self.repo_root.join(r).to_string_lossy().to_string(),
                    ))
                } else {
                    None
                }
            })
            .collect();

        // Query unmodified dependent callers directly inside the warm `ConfiguredProject` without
        // opening/closing them (avoiding double `ts.Program` graph rebuilds).
        for dep_rel in extra_check_rel_paths {
            if overridden_set.contains(dep_rel)
                || is_generated_type_path(dep_rel)
                || !self.is_included_in_nearest_tsconfig(dep_rel)
            {
                continue;
            }
            let abs_path = self.repo_root.join(dep_rel);
            if abs_path.is_file() {
                check_targets.push((
                    dep_rel.clone(),
                    abs_path.to_string_lossy().to_string(),
                ));
            }
        }

        if check_targets.is_empty() {
            return Ok(Vec::new());
        }

        let mut anchor_rels: Vec<String> =
            check_targets.iter().map(|(rel, _)| rel.clone()).collect();
        for (rel, _) in generated_overrides {
            anchor_rels.push(rel.to_string_lossy().replace('\\', "/"));
        }
        for del in deleted_rel_paths {
            anchor_rels.push(del.to_string_lossy().replace('\\', "/"));
        }
        self.ensure_anchors_for_rel_paths(&anchor_rels)?;

        if !closed_before.is_empty() {
            self.request("updateOpen", json!({ "closedFiles": closed_before }))?;
        }
        if !open_files.is_empty() {
            self.request("updateOpen", json!({ "openFiles": open_files }))?;
        }

        let mut batch_calls: Vec<(&str, Value)> = Vec::with_capacity(check_targets.len() * 2);
        for (_, abs) in &check_targets {
            batch_calls.push(("syntacticDiagnosticsSync", json!({ "file": abs })));
            batch_calls.push(("semanticDiagnosticsSync", json!({ "file": abs })));
        }

        let responses = self.request_batch(&batch_calls)?;
        let mut diagnostics = Vec::new();
        let mut fallback_unopened: Vec<(String, String)> = Vec::new();

        for (idx, (rel_display, abs)) in check_targets.iter().enumerate() {
            let syn_resp = &responses[idx * 2];
            let sem_resp = &responses[idx * 2 + 1];
            if syn_resp["success"] == json!(false) || sem_resp["success"] == json!(false) {
                fallback_unopened.push((rel_display.clone(), abs.clone()));
                continue;
            }
            for resp in [syn_resp, sem_resp] {
                collect_diag_lines(rel_display, resp, &mut diagnostics);
            }
        }

        // Fallback for unusual `tsconfig.json` setups (e.g. `"files": []`) where unopened files
        // have no owning `ConfiguredProject` until explicitly opened.
        if !fallback_unopened.is_empty() {
            let fb_open: Vec<Value> = fallback_unopened
                .iter()
                .map(|(_, abs)| {
                    json!({
                        "file": abs,
                        "scriptKindName": script_kind_for_path(Path::new(abs))
                    })
                })
                .collect();
            self.request("updateOpen", json!({ "openFiles": fb_open }))?;
            let mut fb_calls = Vec::with_capacity(fallback_unopened.len() * 2);
            for (_, abs) in &fallback_unopened {
                fb_calls.push(("syntacticDiagnosticsSync", json!({ "file": abs })));
                fb_calls.push(("semanticDiagnosticsSync", json!({ "file": abs })));
            }
            if let Ok(fb_resps) = self.request_batch(&fb_calls) {
                for (idx, (rel_display, _)) in fallback_unopened.iter().enumerate() {
                    collect_diag_lines(rel_display, &fb_resps[idx * 2], &mut diagnostics);
                    collect_diag_lines(rel_display, &fb_resps[idx * 2 + 1], &mut diagnostics);
                }
            }
            for (_, abs) in fallback_unopened {
                transient_abs.push(abs);
            }
        }

        self.restore_transient_files(&transient_abs);

        Ok(diagnostics)
    }

    fn restore_transient_files(&mut self, transient_abs: &[String]) {
        if transient_abs.is_empty() {
            return;
        }
        let mut unique_close = Vec::new();
        let mut restore_anchors = Vec::new();
        let mut seen = BTreeSet::new();

        for abs in transient_abs {
            if !seen.insert(abs.clone()) {
                continue;
            }
            unique_close.push(abs.clone());
            if self.anchor_files.contains(abs) {
                let p = Path::new(abs);
                if p.is_file() {
                    restore_anchors.push(json!({
                        "file": abs,
                        "scriptKindName": script_kind_for_path(p)
                    }));
                } else {
                    self.anchor_files.remove(abs);
                }
            }
        }

        if !unique_close.is_empty() {
            let _ = self.request("updateOpen", json!({ "closedFiles": unique_close }));
        }
        if !restore_anchors.is_empty() {
            let _ = self.request("updateOpen", json!({ "openFiles": restore_anchors }));
        }
    }

    /// Synchronizes on-disk file changes into `tsserver` ONLY for paths whose `(mtime_ns, len)`
    /// changed since the last sync—avoiding redundant `ConfiguredProject` rebuilds across unrelated edits.
    pub fn reload_disk_files(
        &mut self,
        written_rel: &[PathBuf],
        deleted_rel: &[PathBuf],
    ) -> Result<(), String> {
        let mut to_close = Vec::new();
        let mut to_open = Vec::new();
        let mut post_close = Vec::new();
        let mut restore_anchors = Vec::new();

        for rel in written_rel {
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            if !self.is_included_in_nearest_tsconfig(&rel_s) {
                continue;
            }
            let abs = self.repo_root.join(rel);
            let stamp = file_stamp(&abs);
            if self.disk_sync_cache.get(rel) == Some(&stamp) {
                continue;
            }
            if let Ok(content) = fs::read_to_string(&abs) {
                let abs_s = abs.to_string_lossy().to_string();
                let kind = script_kind_for_path(&abs);
                to_close.push(abs_s.clone());
                to_open.push(json!({
                    "file": &abs_s,
                    "fileContent": content,
                    "scriptKindName": kind
                }));
                post_close.push(abs_s.clone());
                if self.anchor_files.contains(&abs_s) {
                    restore_anchors.push(json!({
                        "file": abs_s,
                        "scriptKindName": kind
                    }));
                }
                self.disk_sync_cache.insert(rel.clone(), stamp);
            }
        }

        for rel in deleted_rel {
            if self.disk_sync_cache.get(rel) == Some(&None) {
                continue;
            }
            let abs_s = self.repo_root.join(rel).to_string_lossy().to_string();
            to_close.push(abs_s.clone());
            self.anchor_files.remove(&abs_s);
            self.disk_sync_cache.insert(rel.clone(), None);
        }

        if !to_close.is_empty() {
            let _ = self.request("updateOpen", json!({ "closedFiles": to_close }));
        }
        if !to_open.is_empty() {
            let _ = self.request("updateOpen", json!({ "openFiles": to_open }));
        }
        if !post_close.is_empty() {
            let _ = self.request("updateOpen", json!({ "closedFiles": post_close }));
        }
        if !restore_anchors.is_empty() {
            let _ = self.request("updateOpen", json!({ "openFiles": restore_anchors }));
        }
        Ok(())
    }

    fn request(&mut self, command: &str, arguments: Value) -> Result<Value, String> {
        let mut res = self.request_batch(&[(command, arguments)])?;
        Ok(res.pop().unwrap_or(Value::Null))
    }

    /// Pipelines multiple JSON-RPC commands into `tsserver` stdin with a single flush, collecting
    /// responses in matching call order.
    fn request_batch(&mut self, calls: &[(&str, Value)]) -> Result<Vec<Value>, String> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let first_seq = self.seq + 1;
        for (command, arguments) in calls {
            self.seq += 1;
            let payload = json!({
                "seq": self.seq,
                "type": "request",
                "command": command,
                "arguments": arguments
            });
            writeln!(self.stdin, "{payload}").map_err(|e| format!("tsserver write error: {e}"))?;
        }
        self.stdin
            .flush()
            .map_err(|e| format!("tsserver flush error: {e}"))?;

        let last_seq = self.seq;
        let expected = calls.len();
        let mut collected: BTreeMap<u64, Value> = BTreeMap::new();
        let mut line = String::new();

        while collected.len() < expected {
            line.clear();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| format!("tsserver read error: {e}"))?;
            if n == 0 {
                return Err("tsserver exited unexpectedly".to_string());
            }
            let trimmed = line.trim();
            if trimmed.starts_with('{') {
                if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                    if val["type"] == "response" {
                        if let Some(rseq) = val["request_seq"].as_u64() {
                            if rseq >= first_seq && rseq <= last_seq {
                                collected.insert(rseq, val);
                            }
                        }
                    }
                }
            }
        }

        let mut ordered = Vec::with_capacity(expected);
        for s in first_seq..=last_seq {
            ordered.push(collected.remove(&s).unwrap_or(Value::Null));
        }
        Ok(ordered)
    }
}

fn collect_diag_lines(rel_display: &str, resp: &Value, out: &mut Vec<String>) {
    if let Some(arr) = resp.get("body").and_then(|b| b.as_array()) {
        for d in arr {
            let line = d["start"]["line"].as_u64().unwrap_or(0);
            let code = d["code"].as_u64().unwrap_or(0);
            let text = d["text"].as_str().unwrap_or("type error");
            out.push(format!("{rel_display}:{line} [TS{code}] {text}"));
        }
    }
}

fn file_stamp(path: &Path) -> Option<(u128, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime, meta.len()))
}

fn is_generated_type_path(rel: &str) -> bool {
    rel.contains("/.react-router/types/")
        || rel.starts_with(".react-router/types/")
        || rel.contains("/.next/types/")
        || rel.starts_with(".next/types/")
}

fn bootstrap_missing_gitignored_typegen(repo_root: &Path) {
    let web_cfg = repo_root.join("apps/web/tsconfig.json");
    let rr_types = repo_root.join("apps/web/.react-router/types");
    if web_cfg.is_file() && !rr_types.is_dir() {
        let ignored = Command::new("/usr/bin/git")
            .current_dir(repo_root)
            .args(["check-ignore", "-q", "apps/web/.react-router"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ignored {
            let _ = maybe_run_route_typegen(repo_root, &[PathBuf::from("apps/web/app/routes.ts")]);
        }
    }
}

fn is_tsserver_transport_error(err: &str) -> bool {
    err.contains("tsserver exited unexpectedly")
        || err.contains("tsserver write error")
        || err.contains("tsserver flush error")
        || err.contains("tsserver read error")
}

impl Drop for WarmTsServer {
    fn drop(&mut self) {
        let pid = self.child.id() as libc::pid_t;
        if pid > 0 {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl WarmTsServer {
    fn is_included_in_nearest_tsconfig(&self, rel_path: &str) -> bool {
        // scopes are sorted deepest-prefix-first (e.g. `apps/web/` before `""`)
        for scope in &self.scopes {
            if scope.rel_dir_prefix.is_empty() || rel_path.starts_with(&scope.rel_dir_prefix) {
                let sub = rel_path
                    .strip_prefix(&scope.rel_dir_prefix)
                    .unwrap_or(rel_path);
                if scope.excludes.iter().any(|g| g.is_match(sub)) {
                    return false;
                }
                if !scope.includes.is_empty() && !scope.includes.iter().any(|g| g.is_match(sub)) {
                    return false;
                }
                return true;
            }
        }
        !self.workspace_only_typecheck
    }
}

fn is_workspace_filtered_typecheck(repo_root: &Path) -> bool {
    if discover_workspace_packages(repo_root).is_empty() {
        return false;
    }
    let Ok(raw) = fs::read_to_string(repo_root.join("package.json")) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let Some(script) = val["scripts"]["typecheck"].as_str() else {
        return false;
    };
    let delegates_to_workspaces = script.contains("--filter")
        || script.contains(" -r ")
        || script.contains("workspaces")
        || script.contains("turbo ");
    delegates_to_workspaces && !script.contains("tsc")
}

fn tsconfig_dirs_for_repo(repo_root: &Path) -> Vec<PathBuf> {
    let mut cfg_dirs = Vec::new();
    // Put deeper workspace `tsconfig.json`s BEFORE root `tsconfig.json` so `tsserver` binds
    // sub-workspace files to their own `tsconfig.json` (e.g. `apps/web/tsconfig.json`) first.
    for pkg in discover_workspace_packages(repo_root) {
        if pkg.join("tsconfig.json").is_file() && !cfg_dirs.contains(&pkg) {
            cfg_dirs.push(pkg);
        }
    }
    if repo_root.join("tsconfig.json").is_file() && !cfg_dirs.contains(&repo_root.to_path_buf()) {
        cfg_dirs.push(repo_root.to_path_buf());
    }
    cfg_dirs
}

#[cfg(test)]
fn load_tsconfig_scopes(repo_root: &Path) -> Vec<TsconfigScope> {
    load_tsconfig_scopes_filtered(repo_root, is_workspace_filtered_typecheck(repo_root))
}

fn load_tsconfig_scopes_filtered(
    repo_root: &Path,
    workspace_only_typecheck: bool,
) -> Vec<TsconfigScope> {
    let mut scopes = Vec::new();
    for dir in tsconfig_dirs_for_repo(repo_root) {
        let cfg = dir.join("tsconfig.json");
        let rel_dir_prefix = dir
            .strip_prefix(repo_root)
            .ok()
            .map(|p| {
                let s = p.to_string_lossy().replace('\\', "/");
                if s.is_empty() { s } else { format!("{s}/") }
            })
            .unwrap_or_default();
        if workspace_only_typecheck && rel_dir_prefix.is_empty() {
            continue;
        }

        let mut visited = BTreeSet::new();
        let (inc_val, exc_val) = resolve_tsconfig_include_exclude(&cfg, 0, &mut visited);
        scopes.push(TsconfigScope {
            rel_dir_prefix,
            includes: compile_tsconfig_globs(inc_val.as_ref()),
            excludes: compile_tsconfig_globs(exc_val.as_ref()),
        });
    }
    scopes.sort_by(|a, b| b.rel_dir_prefix.len().cmp(&a.rel_dir_prefix.len()));
    scopes
}

fn resolve_tsconfig_include_exclude(
    cfg_path: &Path,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
) -> (Option<Value>, Option<Value>) {
    if depth > 8 || !cfg_path.is_file() || !visited.insert(cfg_path.to_path_buf()) {
        return (None, None);
    }
    let Ok(raw) = fs::read_to_string(cfg_path) else {
        return (None, None);
    };
    let clean = strip_jsonc(&raw);
    let Ok(val) = serde_json::from_str::<Value>(&clean) else {
        return (None, None);
    };

    let mut include = val.get("include").cloned();
    let mut exclude = val.get("exclude").cloned();

    if include.is_none() || exclude.is_none() {
        for parent_cfg in resolve_relative_tsconfig_extends(cfg_path, &val)
            .into_iter()
            .rev()
        {
            let (p_inc, p_exc) =
                resolve_tsconfig_include_exclude(&parent_cfg, depth + 1, visited);
            if include.is_none() {
                include = p_inc;
            }
            if exclude.is_none() {
                exclude = p_exc;
            }
            if include.is_some() && exclude.is_some() {
                break;
            }
        }
    }

    (include, exclude)
}

fn compile_tsconfig_globs(val: Option<&Value>) -> Vec<GlobMatcher> {
    let mut out = Vec::new();
    if let Some(arr) = val.and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let norm = s
                    .trim_start_matches("${configDir}/")
                    .trim_start_matches("./");
                if let Ok(g) = Glob::new(norm) {
                    out.push(g.compile_matcher());
                }
                if !norm.contains('*') {
                    if let Ok(g2) = Glob::new(&format!("{}/**/*", norm.trim_end_matches('/'))) {
                        out.push(g2.compile_matcher());
                    }
                }
            }
        }
    }
    out
}

pub fn script_kind_for_path(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "tsx" => "TSX",
        "jsx" => "JSX",
        "js" | "mjs" | "cjs" => "JS",
        _ => "TS",
    }
}

fn find_tsserver_js(repo_root: &Path) -> Option<PathBuf> {
    let direct = repo_root.join("node_modules/typescript/lib/tsserver.js");
    if direct.is_file() {
        return Some(direct);
    }

    for pkg in discover_workspace_packages(repo_root) {
        let p = pkg.join("node_modules/typescript/lib/tsserver.js");
        if p.is_file() {
            return Some(p);
        }
    }

    let pnpm_dir = repo_root.join("node_modules/.pnpm");
    if let Ok(entries) = fs::read_dir(&pnpm_dir) {
        let mut pnpm_candidates: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                if name.to_string_lossy().starts_with("typescript@") {
                    let cand = e.path().join("node_modules/typescript/lib/tsserver.js");
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
                None
            })
            .collect();
        pnpm_candidates.sort();
        if let Some(found) = pnpm_candidates.into_iter().next() {
            return Some(found);
        }
    }

    if let Ok(out) = Command::new("node")
        .current_dir(repo_root)
        .args(["-e", "console.log(require.resolve('typescript/lib/tsserver.js'))"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let resolved = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !resolved.is_empty() {
                let cand = PathBuf::from(resolved);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }

    None
}

fn discover_seed_entries_per_tsconfig(
    repo_root: &Path,
    workspace_only_typecheck: bool,
) -> Vec<(String, PathBuf)> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_seeds: Vec<PathBuf> = Vec::new();
    for dir in tsconfig_dirs_for_repo(repo_root) {
        let rel_dir_prefix = dir
            .strip_prefix(repo_root)
            .ok()
            .map(|p| {
                let s = p.to_string_lossy().replace('\\', "/");
                if s.is_empty() { s } else { format!("{s}/") }
            })
            .unwrap_or_default();
        if workspace_only_typecheck && rel_dir_prefix.is_empty() {
            continue;
        }
        if let Some(seed) = walk_for_first_ts(&dir, repo_root) {
            if !seen_seeds.contains(&seed) {
                seen_seeds.push(seed.clone());
                entries.push((rel_dir_prefix, seed));
            }
        }
    }
    entries.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    entries
}

fn walk_for_first_ts(dir: &Path, repo_root: &Path) -> Option<PathBuf> {
    walk_for_first_ts_matching(dir, repo_root, &|_| true)
}

pub(crate) fn walk_for_first_ts_matching(
    dir: &Path,
    repo_root: &Path,
    accept: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    // Prefer `src/` or `app/` first so we open a real configured-project source file (not excluded `tests/`)
    for preferred in ["src", "app"] {
        let sub = dir.join(preferred);
        if sub.is_dir() {
            if let Some(found) = walk_ts_inner(&sub, accept) {
                return Some(found);
            }
        }
    }
    if dir == repo_root {
        let sub = dir.join("scripts");
        if sub.is_dir() {
            if let Some(found) = walk_ts_inner(&sub, accept) {
                return Some(found);
            }
        }
    }
    walk_ts_inner(dir, accept)
}

fn walk_ts_inner(dir: &Path, accept: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.')
            || name == "node_modules"
            || name == "dist"
            || name == "build"
            || name == "tests"
        {
            continue;
        }
        if p.is_dir() {
            if let Some(found) = walk_ts_inner(&p, accept) {
                return Some(found);
            }
        } else if (name.ends_with(".ts") || name.ends_with(".tsx"))
            && !name.ends_with(".d.ts")
            && accept(&p)
        {
            return Some(p);
        }
    }
    None
}

/// Runs `react-router typegen` inside `apps/web` when routes change so `.react-router/types`
/// stays fresh prior to `tsserver` diagnostics.
pub fn maybe_run_route_typegen(
    workspace_dir: &Path,
    touched_rel_paths: &[PathBuf],
) -> Result<Vec<(PathBuf, String)>, String> {
    let routes_changed = touched_rel_paths.iter().any(|p| {
        let s = p.to_string_lossy().replace('\\', "/");
        s == "apps/web/app/routes.ts" || s.starts_with("apps/web/app/routes/")
    });
    if !routes_changed {
        return Ok(Vec::new());
    }

    let web_dir = workspace_dir.join("apps/web");
    if !web_dir.is_dir() {
        return Ok(Vec::new());
    }

    let bin_candidates = [
        web_dir.join("node_modules/.bin/react-router"),
        workspace_dir.join("node_modules/.bin/react-router"),
    ];
    let Some(rr_bin) = bin_candidates.into_iter().find(|b| b.is_file()) else {
        return Ok(Vec::new());
    };

    let mut cmd = Command::new(rr_bin);
    cmd.arg("typegen").current_dir(&web_dir);
    strip_git_env(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| format!("react-router typegen: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "react-router typegen failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }

    let mut generated = Vec::new();
    let rr_types = web_dir.join(".react-router/types");
    if rr_types.is_dir() {
        collect_generated_files(workspace_dir, &rr_types, &mut generated);
    }
    Ok(generated)
}

/// Executes matching user-configured `CodegenRule` commands and built-in Next.js `next typegen`
/// (when `next.config.*` exists, `tsconfig.json` references `.next/types`, and
/// `app/**/{page,layout,route}.{ts,tsx}` changed), returning generated `.ts`/`.tsx` files.
pub fn run_configured_codegen(
    workspace_dir: &Path,
    touched_rel_paths: &[PathBuf],
    rules: &[CodegenRule],
) -> Result<Vec<(PathBuf, String)>, String> {
    let touched_norm: Vec<String> = touched_rel_paths
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();

    let mut generated_map: BTreeMap<PathBuf, String> = BTreeMap::new();

    for rule in rules {
        if rule.command.is_empty() || rule.trigger_globs.is_empty() {
            continue;
        }
        let matchers: Vec<GlobMatcher> = rule
            .trigger_globs
            .iter()
            .filter_map(|g| {
                let norm = g.trim_start_matches("./");
                match Glob::new(norm) {
                    Ok(compiled) => Some(compiled.compile_matcher()),
                    Err(err) => {
                        eprintln!("txd: ignoring invalid codegen trigger glob {g:?}: {err}");
                        None
                    }
                }
            })
            .collect();

        if !touched_norm
            .iter()
            .any(|p| matchers.iter().any(|m| m.is_match(p)))
        {
            continue;
        }

        let run_cwd = match &rule.cwd {
            Some(sub) if !sub.trim().is_empty() => workspace_dir.join(sub),
            _ => workspace_dir.to_path_buf(),
        };
        if !run_cwd.is_dir() {
            return Err(format!("codegen cwd does not exist: {}", run_cwd.display()));
        }

        let mut cmd = Command::new(&rule.command[0]);
        cmd.args(&rule.command[1..])
            .current_dir(&run_cwd)
            .stdin(Stdio::null());
        strip_git_env(&mut cmd);
        prepend_node_bin_path(&mut cmd, &run_cwd, workspace_dir);

        let out = cmd
            .output()
            .map_err(|e| format!("codegen command {:?} failed to spawn: {e}", rule.command))?;
        if !out.status.success() {
            return Err(format!(
                "codegen command {:?} failed: {}",
                rule.command,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }

        if let Some(out_dir) = &rule.output_dir {
            if !out_dir.trim().is_empty() {
                let candidate = if Path::new(out_dir).is_absolute() {
                    PathBuf::from(out_dir)
                } else {
                    let in_cwd = run_cwd.join(out_dir);
                    if in_cwd.is_dir() {
                        in_cwd
                    } else {
                        workspace_dir.join(out_dir)
                    }
                };
                if candidate.is_dir() {
                    let mut batch = Vec::new();
                    collect_generated_files(workspace_dir, &candidate, &mut batch);
                    for (rel, text) in batch {
                        generated_map.insert(rel, text);
                    }
                }
            }
        }
    }

    for (rel, text) in maybe_run_next_typegen(workspace_dir, &touched_norm)? {
        generated_map.insert(rel, text);
    }

    Ok(generated_map.into_iter().collect())
}

fn maybe_run_next_typegen(
    workspace_dir: &Path,
    touched_norm: &[String],
) -> Result<Vec<(PathBuf, String)>, String> {
    let mut app_roots = vec![workspace_dir.to_path_buf()];
    for pkg in discover_workspace_packages(workspace_dir) {
        if !app_roots.contains(&pkg) {
            app_roots.push(pkg);
        }
    }

    let mut generated = Vec::new();
    for app_root in app_roots {
        if !has_next_config(&app_root) {
            continue;
        }
        let tsconfig = app_root.join("tsconfig.json");
        let Ok(ts_raw) = fs::read_to_string(&tsconfig) else {
            continue;
        };
        if !ts_raw.contains(".next/types") {
            continue;
        }

        let app_prefix = app_root
            .strip_prefix(workspace_dir)
            .ok()
            .map(|p| {
                let s = p.to_string_lossy().replace('\\', "/");
                if s.is_empty() { s } else { format!("{s}/") }
            })
            .unwrap_or_default();

        let route_changed = touched_norm.iter().any(|p| {
            let Some(rel_in_app) = (if app_prefix.is_empty() {
                Some(p.as_str())
            } else {
                p.strip_prefix(&app_prefix)
            }) else {
                return false;
            };
            is_next_app_route_file(rel_in_app)
        });
        if !route_changed {
            continue;
        }

        let bin_candidates = [
            app_root.join("node_modules/.bin/next"),
            workspace_dir.join("node_modules/.bin/next"),
        ];
        let Some(next_bin) = bin_candidates.into_iter().find(|b| b.is_file()) else {
            continue;
        };

        let mut cmd = Command::new(next_bin);
        cmd.arg("typegen")
            .current_dir(&app_root)
            .stdin(Stdio::null());
        strip_git_env(&mut cmd);
        let out = cmd
            .output()
            .map_err(|e| format!("next typegen failed to spawn: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "next typegen failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }

        let next_types = app_root.join(".next/types");
        if next_types.is_dir() {
            collect_generated_files(workspace_dir, &next_types, &mut generated);
        }
    }

    Ok(generated)
}

fn has_next_config(dir: &Path) -> bool {
    [
        "next.config.js",
        "next.config.mjs",
        "next.config.cjs",
        "next.config.ts",
        "next.config.mts",
    ]
    .iter()
    .any(|name| dir.join(name).is_file())
}

fn is_next_app_route_file(rel_in_app: &str) -> bool {
    let under_app = rel_in_app
        .strip_prefix("app/")
        .or_else(|| rel_in_app.strip_prefix("src/app/"));
    let Some(rest) = under_app else {
        return false;
    };
    let file_name = Path::new(rest)
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    matches!(
        file_name.as_ref(),
        "page.ts" | "page.tsx" | "layout.ts" | "layout.tsx" | "route.ts" | "route.tsx"
    )
}

fn strip_git_env(cmd: &mut Command) {
    for (k, _) in std::env::vars() {
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
}

fn prepend_node_bin_path(cmd: &mut Command, run_cwd: &Path, workspace_dir: &Path) {
    let mut prefixes = Vec::new();
    let cwd_bin = run_cwd.join("node_modules/.bin");
    if cwd_bin.is_dir() {
        prefixes.push(cwd_bin);
    }
    let root_bin = workspace_dir.join("node_modules/.bin");
    if root_bin.is_dir() && !prefixes.contains(&root_bin) {
        prefixes.push(root_bin);
    }
    if !prefixes.is_empty() {
        let mut paths = prefixes;
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("PATH", joined);
        }
    }
}

fn collect_generated_files(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                collect_generated_files(root, &p, out);
            } else if matches!(p.extension().and_then(|x| x.to_str()), Some("ts" | "tsx")) {
                if let (Ok(rel), Ok(text)) = (p.strip_prefix(root), fs::read_to_string(&p)) {
                    out.push((rel.to_path_buf(), text));
                }
            }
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
            "txd_warm_ts_test_{}_{}_{}",
            tag,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn finds_pnpm_tsserver_and_try_spawn_returns_none_without_ts() {
        let dir = make_temp_dir("tsserver_probe");
        assert!(find_tsserver_js(&dir).is_none());
        assert!(WarmTsServer::try_spawn_and_warm(&dir).is_none());

        let pnpm_ts =
            dir.join("node_modules/.pnpm/typescript@5.8.2/node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(pnpm_ts.parent().unwrap()).unwrap();
        fs::write(&pnpm_ts, "// stub tsserver\n").unwrap();
        assert_eq!(find_tsserver_js(&dir), Some(pnpm_ts));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tsconfig_scopes_inherit_include_exclude_across_extends() {
        let dir = make_temp_dir("scopes");
        fs::write(
            dir.join("package.json"),
            r#"{"workspaces": ["apps/*"]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("tsconfig.base.json"),
            r#"{"include": ["src/**/*"], "exclude": ["src/ignored/**"]}"#,
        )
        .unwrap();
        fs::create_dir_all(dir.join("apps/web/src")).unwrap();
        fs::write(
            dir.join("apps/web/tsconfig.json"),
            r#"{"extends": "../../tsconfig.base.json"}"#,
        )
        .unwrap();

        let scopes = load_tsconfig_scopes(&dir);
        let web = scopes
            .iter()
            .find(|s| s.rel_dir_prefix == "apps/web/")
            .expect("apps/web scope discovered");
        assert!(web.includes.iter().any(|g| g.is_match("src/index.ts")));
        assert!(web.excludes.iter().any(|g| g.is_match("src/ignored/foo.ts")));
        assert!(!web.includes.iter().any(|g| g.is_match("scripts/gen.ts")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn runs_configured_codegen_and_builtin_next_typegen() {
        let dir = make_temp_dir("codegen");
        fs::create_dir_all(dir.join("node_modules/.bin")).unwrap();
        fs::create_dir_all(dir.join("app/dashboard")).unwrap();
        fs::write(dir.join("next.config.mjs"), "export default {};\n").unwrap();
        fs::write(
            dir.join("tsconfig.json"),
            r#"{"include": [".next/types/**/*.ts", "app/**/*.tsx"]}"#,
        )
        .unwrap();

        // Stub `next` binary that writes `.next/types/routes.d.ts` when called with `typegen`
        let next_bin = dir.join("node_modules/.bin/next");
        fs::write(
            &next_bin,
            "#!/bin/sh\nmkdir -p .next/types\necho 'export type Route = \"/dashboard\";' > .next/types/routes.d.ts\n",
        )
        .unwrap();
        fs::set_permissions(&next_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let rule = CodegenRule {
            trigger_globs: vec!["schema/*.graphql".to_string()],
            cwd: None,
            command: vec![
                "sh".to_string(),
                "-c".to_string(),
                "mkdir -p src/gen && echo 'export type User = { id: string };' > src/gen/types.ts"
                    .to_string(),
            ],
            output_dir: Some("src/gen".to_string()),
        };

        let generated = run_configured_codegen(
            &dir,
            &[
                PathBuf::from("schema/api.graphql"),
                PathBuf::from("app/dashboard/page.tsx"),
            ],
            &[rule],
        )
        .unwrap();

        let map: BTreeMap<PathBuf, String> = generated.into_iter().collect();
        assert!(map.contains_key(&PathBuf::from("src/gen/types.ts")));
        assert!(map.contains_key(&PathBuf::from(".next/types/routes.d.ts")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_in_memory_auto_respawns_after_worker_crash() {
        let dir = make_temp_dir("respawn");
        let tsserver = dir.join("node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(tsserver.parent().unwrap()).unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.ts"), "export const a = 1;\n").unwrap();
        fs::write(
            &tsserver,
            r#"
const readline = require("node:readline");
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  process.stdout.write(JSON.stringify({ type: "response", request_seq: req.seq, success: true, body: [] }) + "\n");
});
"#,
        )
        .unwrap();

        let mut srv = WarmTsServer::spawn_and_warm(&dir).unwrap();
        let old_pid = srv.child.id();
        // Force-kill the worker to simulate an unexpected tsserver crash
        let _ = srv.child.kill();
        let _ = srv.child.wait();

        let diags = srv
            .check_in_memory(
                &[(PathBuf::from("src/a.ts"), "export const a = 2;\n".to_string())],
                &[],
                &[],
                &[],
            )
            .unwrap();
        assert!(diags.is_empty());
        assert_ne!(srv.child.id(), old_pid);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_filtered_typecheck_excludes_root_scripts_from_tsserver() {
        let dir = make_temp_dir("ws_filter_tc");
        fs::create_dir_all(dir.join("packages/pkg-a/src")).unwrap();
        fs::create_dir_all(dir.join("scripts")).unwrap();
        fs::write(
            dir.join("package.json"),
            r#"{"workspaces":["packages/*"],"scripts":{"typecheck":"bun run --filter=* typecheck"}}"#,
        )
        .unwrap();
        fs::write(dir.join("tsconfig.json"), r#"{"compilerOptions":{"strict":true}}"#).unwrap();
        fs::write(
            dir.join("packages/pkg-a/tsconfig.json"),
            r#"{"include":["src/**/*.ts"]}"#,
        )
        .unwrap();
        fs::write(dir.join("packages/pkg-a/src/index.ts"), "export const x = 1;\n").unwrap();
        fs::write(dir.join("scripts/tool.test.ts"), "export const y = 2;\n").unwrap();

        let tsserver = dir.join("node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(tsserver.parent().unwrap()).unwrap();
        fs::write(
            &tsserver,
            r#"
const readline = require("node:readline");
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  process.stdout.write(JSON.stringify({ type: "response", request_seq: req.seq, success: true, body: [] }) + "\n");
});
"#,
        )
        .unwrap();

        let srv = WarmTsServer::spawn_and_warm(&dir).unwrap();
        assert!(srv.workspace_only_typecheck);
        assert!(srv.is_included_in_nearest_tsconfig("packages/pkg-a/src/index.ts"));
        assert!(!srv.is_included_in_nearest_tsconfig("scripts/tool.test.ts"));

        drop(srv);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lazy_tsconfig_anchoring_opens_only_touched_workspace_project() {
        let dir = make_temp_dir("lazy_anchors");
        fs::create_dir_all(dir.join("packages/pkg-a/src")).unwrap();
        fs::create_dir_all(dir.join("packages/pkg-b/src")).unwrap();
        fs::write(dir.join("package.json"), r#"{"workspaces":["packages/*"]}"#).unwrap();
        fs::write(
            dir.join("packages/pkg-a/tsconfig.json"),
            r#"{"include":["src/**/*.ts"]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("packages/pkg-b/tsconfig.json"),
            r#"{"include":["src/**/*.ts"]}"#,
        )
        .unwrap();
        fs::write(dir.join("packages/pkg-a/src/index.ts"), "export const a = 1;\n").unwrap();
        fs::write(dir.join("packages/pkg-b/src/index.ts"), "export const b = 1;\n").unwrap();

        let tsserver = dir.join("node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(tsserver.parent().unwrap()).unwrap();
        fs::write(
            &tsserver,
            r#"
const readline = require("node:readline");
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  process.stdout.write(JSON.stringify({ type: "response", request_seq: req.seq, success: true, body: [] }) + "\n");
});
"#,
        )
        .unwrap();

        let mut srv = WarmTsServer::spawn_and_warm(&dir).unwrap();
        // Zero projects pinned at cold boot.
        assert!(srv.anchor_files.is_empty());
        assert_eq!(srv.pending_seeds.len(), 2);

        let diags = srv
            .check_in_memory(
                &[(
                    PathBuf::from("packages/pkg-a/src/index.ts"),
                    "export const a = 2;\n".to_string(),
                )],
                &[],
                &[],
                &[],
            )
            .unwrap();
        assert!(diags.is_empty());
        assert_eq!(srv.anchor_files.len(), 1);
        assert!(srv.anchor_files.iter().any(|p| p.ends_with("packages/pkg-a/src/index.ts")));
        assert_eq!(srv.pending_seeds.len(), 1);
        assert_eq!(srv.pending_seeds[0].0, "packages/pkg-b/");

        drop(srv);
        let _ = fs::remove_dir_all(&dir);
    }
}
