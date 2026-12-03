use globset::{Glob, GlobMatcher};
use regex::Regex;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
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
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    seq: u64,
}

impl WarmTsServer {
    pub fn spawn_and_warm(repo_root: &Path) -> Result<Self, String> {
        let tsserver = find_tsserver_js(repo_root)
            .ok_or_else(|| format!("tsserver.js not found under {}", repo_root.display()))?;

        let mut child = Command::new("node")
            .arg(&tsserver)
            .arg("--disableAutomaticTypingAcquisition")
            .current_dir(repo_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn tsserver: {e}"))?;

        let stdin = child.stdin.take().ok_or("missing tsserver stdin")?;
        let stdout = child.stdout.take().ok_or("missing tsserver stdout")?;
        let scopes = load_tsconfig_scopes(repo_root);
        let mut srv = Self {
            repo_root: repo_root.to_path_buf(),
            scopes,
            child,
            stdin,
            reader: BufReader::new(stdout),
            seq: 0,
        };

        // Pre-warm ONE seed file per workspace `tsconfig.json` (e.g. `apps/web/tsconfig.json` for
        // React/DOM + `.react-router/types`, `server/tsconfig.json` for `@cloudflare/workers-types`,
        // `packages/*/tsconfig.json`, and root `tsconfig.json`).
        let seeds = discover_seed_files_per_tsconfig(repo_root);
        if !seeds.is_empty() {
            let open_args: Vec<Value> = seeds
                .iter()
                .map(|p| {
                    json!({
                        "file": p.to_string_lossy(),
                        "scriptKindName": script_kind_for_path(p)
                    })
                })
                .collect();
            let close_args: Vec<String> = seeds
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect();
            let _ = srv.request("updateOpen", json!({ "openFiles": open_args }));
            let _ = srv.request("updateOpen", json!({ "closedFiles": close_args }));
        }

        Ok(srv)
    }

    /// Evaluates candidate edits, renames, and deletions purely in tsserver RAM across both
    /// modified files and their affected callers (`extra_check_rel_paths`), setting `scriptKindName`
    /// accurately (`.tsx` -> `"TSX"`, `.ts` -> `"TS"`).
    /// Deleted files are shadowed in memory as empty non-modules so any remaining importer fails
    /// immediately with TS2306/TS2305 before touching disk!
    pub fn check_in_memory(
        &mut self,
        written_overrides: &[(PathBuf, String)],
        deleted_rel_paths: &[PathBuf],
        extra_check_rel_paths: &[String],
    ) -> Result<Vec<String>, String> {
        let mut closed_before = Vec::new();
        let mut open_files = Vec::new();
        let mut overridden_set = std::collections::BTreeSet::new();

        for (rel, content) in written_overrides {
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            if !self.is_included_in_nearest_tsconfig(&rel_s) {
                continue;
            }
            overridden_set.insert(rel_s);
            let abs_path = self.repo_root.join(rel);
            let abs = abs_path.to_string_lossy().to_string();
            closed_before.push(abs.clone());
            open_files.push(json!({
                "file": abs,
                "fileContent": content,
                "scriptKindName": script_kind_for_path(&abs_path)
            }));
        }

        // Shadow deleted files as non-module buffers so broken imports fail semanticDiagnosticsSync
        let mut shadowed_deletes = Vec::new();
        for del_rel in deleted_rel_paths {
            let rel_s = del_rel.to_string_lossy().replace('\\', "/");
            if overridden_set.contains(&rel_s) {
                continue;
            }
            overridden_set.insert(rel_s);
            let abs_path = self.repo_root.join(del_rel);
            let abs = abs_path.to_string_lossy().to_string();
            closed_before.push(abs.clone());
            shadowed_deletes.push(abs.clone());
            open_files.push(json!({
                "file": abs,
                "fileContent": "// deleted by txd transaction\n",
                "scriptKindName": script_kind_for_path(&abs_path)
            }));
        }

        let mut opened_dependents = Vec::new();
        for dep_rel in extra_check_rel_paths {
            if overridden_set.contains(dep_rel) || !self.is_included_in_nearest_tsconfig(dep_rel) {
                continue;
            }
            let abs_path = self.repo_root.join(dep_rel);
            if abs_path.is_file() {
                let abs = abs_path.to_string_lossy().to_string();
                opened_dependents.push((dep_rel.clone(), abs.clone()));
                open_files.push(json!({
                    "file": abs,
                    "scriptKindName": script_kind_for_path(&abs_path)
                }));
            }
        }

        if !closed_before.is_empty() {
            self.request("updateOpen", json!({ "closedFiles": closed_before }))?;
        }
        if !open_files.is_empty() {
            self.request("updateOpen", json!({ "openFiles": open_files }))?;
        }

        let mut check_targets: Vec<(String, String)> = written_overrides
            .iter()
            .filter_map(|(r, _)| {
                let rel_s = r.to_string_lossy().replace('\\', "/");
                if (rel_s.ends_with(".ts") || rel_s.ends_with(".tsx"))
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
        check_targets.extend(opened_dependents);

        let mut diagnostics = Vec::new();
        for (rel_display, abs) in &check_targets {
            for cmd in ["syntacticDiagnosticsSync", "semanticDiagnosticsSync"] {
                let resp = self.request(cmd, json!({ "file": abs }))?;
                if let Some(arr) = resp.get("body").and_then(|b| b.as_array()) {
                    for d in arr {
                        let line = d["start"]["line"].as_u64().unwrap_or(0);
                        let code = d["code"].as_u64().unwrap_or(0);
                        let text = d["text"].as_str().unwrap_or("type error");
                        diagnostics.push(format!("{rel_display}:{line} [TS{code}] {text}"));
                    }
                }
            }
        }

        let mut all_closed: Vec<String> = check_targets.into_iter().map(|(_, abs)| abs).collect();
        all_closed.extend(shadowed_deletes);
        if !all_closed.is_empty() {
            let _ = self.request("updateOpen", json!({ "closedFiles": all_closed }));
        }

        Ok(diagnostics)
    }

    pub fn reload_disk_files(
        &mut self,
        written_rel: &[PathBuf],
        deleted_rel: &[PathBuf],
    ) -> Result<(), String> {
        for rel in written_rel {
            let abs = self.repo_root.join(rel);
            if let Ok(content) = fs::read_to_string(&abs) {
                let abs_s = abs.to_string_lossy().to_string();
                let kind = script_kind_for_path(&abs);
                let _ = self.request("updateOpen", json!({ "closedFiles": [&abs_s] }));
                let _ = self.request(
                    "updateOpen",
                    json!({ "openFiles": [{ "file": &abs_s, "fileContent": content, "scriptKindName": kind }] }),
                );
                let _ = self.request("updateOpen", json!({ "closedFiles": [&abs_s] }));
            }
        }
        for rel in deleted_rel {
            let abs_s = self.repo_root.join(rel).to_string_lossy().to_string();
            let _ = self.request("updateOpen", json!({ "closedFiles": [abs_s] }));
        }
        Ok(())
    }

    fn request(&mut self, command: &str, arguments: Value) -> Result<Value, String> {
        self.seq += 1;
        let target_seq = self.seq;
        let payload = json!({
            "seq": target_seq,
            "type": "request",
            "command": command,
            "arguments": arguments
        });
        writeln!(self.stdin, "{payload}").map_err(|e| format!("tsserver write error: {e}"))?;
        self.stdin
            .flush()
            .map_err(|e| format!("tsserver flush error: {e}"))?;

        let mut line = String::new();
        loop {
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
                    if val["type"] == "response" && val["request_seq"].as_u64() == Some(target_seq) {
                        return Ok(val);
                    }
                }
            }
        }
    }
}

impl Drop for WarmTsServer {
    fn drop(&mut self) {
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
        true
    }
}

fn load_tsconfig_scopes(repo_root: &Path) -> Vec<TsconfigScope> {
    let mut cfg_paths = vec![repo_root.join("tsconfig.json")];
    for group in ["apps", "packages"] {
        if let Ok(entries) = fs::read_dir(repo_root.join(group)) {
            for e in entries.flatten() {
                let p = e.path().join("tsconfig.json");
                if p.is_file() {
                    cfg_paths.push(p);
                }
            }
        }
    }
    if repo_root.join("server/tsconfig.json").is_file() {
        cfg_paths.push(repo_root.join("server/tsconfig.json"));
    }

    let mut scopes = Vec::new();
    for cfg in cfg_paths {
        if !cfg.is_file() {
            continue;
        }
        let dir = cfg.parent().unwrap_or(repo_root);
        let rel_dir_prefix = dir
            .strip_prefix(repo_root)
            .ok()
            .map(|p| {
                let s = p.to_string_lossy().replace('\\', "/");
                if s.is_empty() { s } else { format!("{s}/") }
            })
            .unwrap_or_default();

        if let Ok(raw) = fs::read_to_string(&cfg) {
            let clean = strip_jsonc_simple(&raw);
            if let Ok(val) = serde_json::from_str::<Value>(&clean) {
                let includes = compile_tsconfig_globs(val.get("include"));
                let excludes = compile_tsconfig_globs(val.get("exclude"));
                scopes.push(TsconfigScope {
                    rel_dir_prefix,
                    includes,
                    excludes,
                });
            }
        }
    }
    scopes.sort_by(|a, b| b.rel_dir_prefix.len().cmp(&a.rel_dir_prefix.len()));
    scopes
}

fn compile_tsconfig_globs(val: Option<&Value>) -> Vec<GlobMatcher> {
    let mut out = Vec::new();
    if let Some(arr) = val.and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let norm = s.trim_start_matches("./");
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

fn strip_jsonc_simple(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_str = false;
    let mut esc = false;
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            i += 1;
        } else if c == '"' {
            in_str = true;
            out.push(c);
            i += 1;
        } else if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else {
            out.push(c);
            i += 1;
        }
    }
    Regex::new(r",(\s*[}\]])")
        .unwrap()
        .replace_all(&out, "$1")
        .into_owned()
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
    // In a git worktree whose node_modules might live in parent or workspace package:
    for group in ["apps/web", "server"] {
        let p = repo_root
            .join(group)
            .join("node_modules/typescript/lib/tsserver.js");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn discover_seed_files_per_tsconfig(repo_root: &Path) -> Vec<PathBuf> {
    let mut cfg_dirs = Vec::new();
    if repo_root.join("tsconfig.json").is_file() {
        cfg_dirs.push(repo_root.to_path_buf());
    }
    for group in ["apps", "packages"] {
        if let Ok(entries) = fs::read_dir(repo_root.join(group)) {
            for e in entries.flatten() {
                if e.path().join("tsconfig.json").is_file() {
                    cfg_dirs.push(e.path());
                }
            }
        }
    }
    if repo_root.join("server/tsconfig.json").is_file() {
        cfg_dirs.push(repo_root.join("server"));
    }

    let mut seeds = Vec::new();
    for dir in cfg_dirs {
        if let Some(seed) = walk_for_first_ts(&dir, repo_root) {
            if !seeds.contains(&seed) {
                seeds.push(seed);
            }
        }
    }
    seeds
}

fn walk_for_first_ts(dir: &Path, repo_root: &Path) -> Option<PathBuf> {
    // Prefer `src/` or `app/` first so we open a real configured-project source file (not excluded `tests/`)
    for preferred in ["src", "app"] {
        let sub = dir.join(preferred);
        if sub.is_dir() {
            if let Some(found) = walk_ts_inner(&sub) {
                return Some(found);
            }
        }
    }
    if dir == repo_root {
        let sub = dir.join("scripts");
        if sub.is_dir() {
            if let Some(found) = walk_ts_inner(&sub) {
                return Some(found);
            }
        }
    }
    walk_ts_inner(dir)
}

fn walk_ts_inner(dir: &Path) -> Option<PathBuf> {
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
            if let Some(found) = walk_ts_inner(&p) {
                return Some(found);
            }
        } else if (name.ends_with(".ts") || name.ends_with(".tsx")) && !name.ends_with(".d.ts") {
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
    for (k, _) in std::env::vars() {
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    let out = cmd.output().map_err(|e| format!("react-router typegen: {e}"))?;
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

fn collect_generated_files(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                collect_generated_files(root, &p, out);
            } else if p.extension().and_then(|x| x.to_str()) == Some("ts") {
                if let (Ok(rel), Ok(text)) = (p.strip_prefix(root), fs::read_to_string(&p)) {
                    out.push((rel.to_path_buf(), text));
                }
            }
        }
    }
}
