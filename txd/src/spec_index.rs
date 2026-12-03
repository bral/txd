use crate::config::RepoConfig;
use crate::db::{StateDb, is_test_file_path};
use globset::{GlobBuilder, GlobMatcher};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunnerKind {
    Vitest,
    Bun,
    Jest,
    Custom(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceTestMeta {
    pub is_bun_runner: bool,
    pub wasm_preload: String,
    pub tests_dir: String,
    pub preload_map: BTreeMap<String, bool>,
    pub preload_files: Vec<String>,
    pub package_affects: BTreeMap<String, Vec<String>>,
    pub sub_bunfig_dirs: Vec<String>,
}

#[derive(Debug, Clone)]
struct PathAliasRule {
    scope_prefix: String, // "" for root tsconfig, or e.g. "apps/web/"
    alias_prefix: String, // e.g. "~/" or "@sovereign-decks/card-core/"
    alias_exact: Option<String>,
    target_prefix: String, // repo-relative target prefix or file
}

/// Discovers workspace package directories from `package.json#workspaces` (array or
/// `{"packages": [...]}`), `pnpm-workspace.yaml` `packages:` entries (including `!` exclusions),
/// and fallback common monorepo directories (`apps/*`, `packages/*`, `server`, `services/*`, `libs/*`).
pub fn discover_workspace_packages(repo_root: &Path) -> Vec<PathBuf> {
    let mut raw_patterns: Vec<String> = Vec::new();

    if let Ok(raw) = fs::read_to_string(repo_root.join("package.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(arr) = v.get("workspaces").and_then(|w| w.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        raw_patterns.push(s.to_string());
                    }
                }
            } else if let Some(arr) = v
                .get("workspaces")
                .and_then(|w| w.get("packages"))
                .and_then(|p| p.as_array())
            {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        raw_patterns.push(s.to_string());
                    }
                }
            }
        }
    }

    if let Ok(raw) = fs::read_to_string(repo_root.join("pnpm-workspace.yaml")) {
        if let Ok(v) = serde_yaml::from_str::<Value>(&raw) {
            if let Some(arr) = v.get("packages").and_then(|p| p.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        raw_patterns.push(s.to_string());
                    }
                }
            }
        }
    }

    let mut positive_shallow: Vec<GlobMatcher> = Vec::new();
    let mut positive_recursive: Vec<GlobMatcher> = Vec::new();
    let mut exclusions: Vec<GlobMatcher> = Vec::new();
    let mut max_depth: usize = 2;

    for raw in &raw_patterns {
        let trimmed = raw.trim();
        let (is_neg, body) = match trimmed.strip_prefix('!') {
            Some(rest) => (true, rest.trim()),
            None => (false, trimmed),
        };
        let norm = body.trim_start_matches("./").trim_end_matches('/');
        if norm.is_empty() {
            continue;
        }
        if is_neg {
            if let Ok(g) = GlobBuilder::new(norm).literal_separator(true).build() {
                exclusions.push(g.compile_matcher());
            }
            if !norm.ends_with("/**") {
                if let Ok(g) = GlobBuilder::new(&format!("{norm}/**"))
                    .literal_separator(true)
                    .build()
                {
                    exclusions.push(g.compile_matcher());
                }
            }
            if let Some(prefix) = norm.strip_suffix("/**") {
                if !prefix.is_empty() {
                    if let Ok(g) = GlobBuilder::new(prefix).literal_separator(true).build() {
                        exclusions.push(g.compile_matcher());
                    }
                }
            }
        } else {
            let is_rec = norm.contains("**");
            if is_rec {
                max_depth = max_depth.max(5);
            } else {
                let segs = norm.split('/').count();
                max_depth = max_depth.max(segs);
            }
            if let Ok(g) = GlobBuilder::new(norm).literal_separator(true).build() {
                if is_rec {
                    positive_recursive.push(g.compile_matcher());
                } else {
                    positive_shallow.push(g.compile_matcher());
                }
            }
        }
    }

    let has_explicit = !positive_shallow.is_empty() || !positive_recursive.is_empty();
    let mut found: BTreeSet<PathBuf> = BTreeSet::new();

    if has_explicit {
        let mut dirs = Vec::new();
        walk_candidate_dirs(repo_root, repo_root, 0, max_depth, &mut dirs);
        for (rel_str, abs_path) in dirs {
            if exclusions.iter().any(|g| g.is_match(&rel_str)) {
                continue;
            }
            let matched = positive_shallow.iter().any(|g| g.is_match(&rel_str))
                || (positive_recursive.iter().any(|g| g.is_match(&rel_str))
                    && has_package_marker(&abs_path));
            if matched {
                found.insert(abs_path);
            }
        }
    }

    // Fallback common directories (still respecting explicit `!` exclusions).
    for group in ["apps", "packages", "services", "libs"] {
        let base = repo_root.join(group);
        if let Ok(entries) = fs::read_dir(base) {
            for e in entries.flatten() {
                let path = e.path();
                let name = e.file_name();
                let name_s = name.to_string_lossy();
                if name_s.starts_with('.') || !path.is_dir() {
                    continue;
                }
                let rel_str = format!("{group}/{name_s}");
                if exclusions.iter().any(|g| g.is_match(&rel_str)) {
                    continue;
                }
                if !has_explicit || has_package_marker(&path) {
                    found.insert(path);
                }
            }
        }
    }

    let server_dir = repo_root.join("server");
    if server_dir.is_dir()
        && !exclusions.iter().any(|g| g.is_match("server"))
        && (!has_explicit || has_package_marker(&server_dir))
    {
        found.insert(server_dir);
    }

    found.into_iter().collect()
}

fn has_package_marker(dir: &Path) -> bool {
    dir.join("package.json").is_file()
        || dir.join("tsconfig.json").is_file()
        || dir.join("bunfig.toml").is_file()
}

fn walk_candidate_dirs(
    root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<(String, PathBuf)>,
) {
    if depth >= max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if name_s.starts_with('.')
            || name_s == "node_modules"
            || name_s == "dist"
            || name_s == "build"
            || name_s == "target"
        {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            if let Ok(rel) = path.strip_prefix(root) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                out.push((rel_str, path.clone()));
            }
            walk_candidate_dirs(root, &path, depth + 1, max_depth, out);
        }
    }
}

/// Detects the effective test runner from explicit `RepoConfig` settings first, then auto-detects
/// Bun (`scripts/run-tests.ts`, `bunfig.toml`, `package.json`), Jest (`jest.config.*`, `package.json`),
/// defaulting to Vitest.
pub fn detect_test_runner_kind(repo_root: &Path, cfg: &RepoConfig) -> RunnerKind {
    match cfg.test.runner.trim().to_ascii_lowercase().as_str() {
        "vitest" => return RunnerKind::Vitest,
        "bun" => return RunnerKind::Bun,
        "jest" => return RunnerKind::Jest,
        "custom" => return RunnerKind::Custom(cfg.test.command.clone().unwrap_or_default()),
        _ => {}
    }

    if let Some(cmd) = &cfg.test.command {
        if !cmd.trim().is_empty() {
            return RunnerKind::Custom(cmd.clone());
        }
    }

    if detect_bun_runner(repo_root) {
        return RunnerKind::Bun;
    }
    if detect_jest_runner(repo_root) {
        return RunnerKind::Jest;
    }
    RunnerKind::Vitest
}

fn detect_jest_runner(repo_root: &Path) -> bool {
    for cfg_name in [
        "jest.config.js",
        "jest.config.ts",
        "jest.config.cjs",
        "jest.config.mjs",
        "jest.config.json",
    ] {
        if repo_root.join(cfg_name).is_file() {
            return true;
        }
    }

    let has_vitest_cfg = [
        "vitest.config.ts",
        "vitest.config.js",
        "vitest.config.mts",
        "vitest.config.mjs",
        "vitest.config.cts",
        "vitest.config.cjs",
    ]
    .iter()
    .any(|name| repo_root.join(name).is_file());

    if let Ok(raw) = fs::read_to_string(repo_root.join("package.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if v.get("jest").is_some_and(|j| j.is_object()) {
                return true;
            }
            if let Some(test_script) = v["scripts"]["test"].as_str() {
                if test_script
                    .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
                    .any(|tok| tok == "jest")
                {
                    return true;
                }
            }
            if !has_vitest_cfg {
                let has_jest_dep = ["devDependencies", "dependencies"]
                    .iter()
                    .any(|field| v[field].get("jest").is_some());
                let has_vitest_dep = ["devDependencies", "dependencies"]
                    .iter()
                    .any(|field| v[field].get("vitest").is_some());
                if has_jest_dep && !has_vitest_dep {
                    return true;
                }
            }
        }
    }

    false
}

/// Discovers workspace metadata (including importing `PRELOAD`, `WASM_PRELOAD`, `AFFECTS`,
/// and `PRELOAD_FILES` directly from `scripts/run-tests.ts` when present so nothing is duplicated).
pub fn discover_workspace_meta(repo_root: &Path) -> WorkspaceTestMeta {
    let mut meta = WorkspaceTestMeta {
        is_bun_runner: detect_bun_runner(repo_root),
        wasm_preload: "./server/tests/preload-wasm-mocks.ts".to_string(),
        tests_dir: "server/tests".to_string(),
        preload_map: BTreeMap::new(),
        preload_files: Vec::new(),
        package_affects: BTreeMap::new(),
        sub_bunfig_dirs: discover_sub_bunfigs(repo_root),
    };

    if repo_root.join("scripts/run-tests.ts").is_file() {
        let probe = r#"
            const m = await import("./scripts/run-tests.ts");
            console.log(JSON.stringify({
                wasm_preload: m.WASM_PRELOAD ?? "",
                tests_dir: m.TESTS_DIR ?? "server/tests",
                preload_map: m.PRELOAD ?? {},
                preload_files: m.PRELOAD_FILES ?? [],
                package_affects: m.AFFECTS ?? {}
            }));
        "#;
        if let Ok(out) = Command::new("bun")
            .current_dir(repo_root)
            .args(["-e", probe])
            .output()
        {
            if out.status.success() {
                if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                    if let Some(s) = v["wasm_preload"].as_str() {
                        if !s.is_empty() {
                            meta.wasm_preload = s.to_string();
                        }
                    }
                    if let Some(s) = v["tests_dir"].as_str() {
                        meta.tests_dir = s.to_string();
                    }
                    if let Some(obj) = v["preload_map"].as_object() {
                        for (k, b) in obj {
                            if let Some(flag) = b.as_bool() {
                                meta.preload_map.insert(k.clone(), flag);
                            }
                        }
                    }
                    if let Some(arr) = v["preload_files"].as_array() {
                        meta.preload_files = arr
                            .iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect();
                    }
                    if let Some(obj) = v["package_affects"].as_object() {
                        for (k, arr_v) in obj {
                            if let Some(arr) = arr_v.as_array() {
                                let list = arr
                                    .iter()
                                    .filter_map(|x| x.as_str().map(String::from))
                                    .collect();
                                meta.package_affects.insert(k.clone(), list);
                            }
                        }
                    }
                }
            }
        }
    }

    if meta.package_affects.is_empty() {
        meta.package_affects = infer_workspace_affects(repo_root);
    }

    meta
}

fn detect_bun_runner(repo_root: &Path) -> bool {
    if repo_root.join("scripts/run-tests.ts").is_file() || repo_root.join("bunfig.toml").is_file() {
        return true;
    }
    if let Ok(raw) = fs::read_to_string(repo_root.join("package.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(test_script) = v["scripts"]["test"].as_str() {
                if test_script.contains("bun ") || test_script.starts_with("bun") {
                    return true;
                }
            }
        }
    }
    false
}

fn discover_sub_bunfigs(repo_root: &Path) -> Vec<String> {
    let mut dirs = Vec::new();
    for pkg_dir in discover_workspace_packages(repo_root) {
        if pkg_dir.join("bunfig.toml").is_file() {
            if let Ok(rel) = pkg_dir.strip_prefix(repo_root) {
                dirs.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

fn infer_workspace_affects(repo_root: &Path) -> BTreeMap<String, Vec<String>> {
    let mut pkg_name_to_dir: BTreeMap<String, String> = BTreeMap::new();
    let mut pkg_deps: BTreeMap<String, Vec<String>> = BTreeMap::new();

    let candidate_dirs: Vec<String> = discover_workspace_packages(repo_root)
        .into_iter()
        .filter_map(|p| {
            p.strip_prefix(repo_root)
                .ok()
                .map(|r| r.to_string_lossy().replace('\\', "/"))
        })
        .collect();

    for dir in &candidate_dirs {
        if let Ok(raw) = fs::read_to_string(repo_root.join(dir).join("package.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(name) = v["name"].as_str() {
                    pkg_name_to_dir.insert(name.to_string(), dir.clone());
                }
                let mut deps = Vec::new();
                for field in ["dependencies", "devDependencies"] {
                    if let Some(obj) = v[field].as_object() {
                        for k in obj.keys() {
                            deps.push(k.clone());
                        }
                    }
                }
                pkg_deps.insert(dir.clone(), deps);
            }
        }
    }

    let mut affects: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for dir in &candidate_dirs {
        affects.entry(dir.clone()).or_default().insert(dir.clone());
    }
    // Reverse dependency closure
    for (importer_dir, deps) in &pkg_deps {
        for dep_name in deps {
            if let Some(target_dir) = pkg_name_to_dir.get(dep_name) {
                affects
                    .entry(target_dir.clone())
                    .or_default()
                    .insert(importer_dir.clone());
            }
        }
    }

    affects
        .into_iter()
        .map(|(k, set)| (k, set.into_iter().collect()))
        .collect()
}

struct ImportMatchers {
    from_stmt_re: Regex,
    dynamic_re: Regex,
}

fn compile_import_matchers() -> ImportMatchers {
    ImportMatchers {
        from_stmt_re: Regex::new(
            r#"(?ms)^\s*(import|export)\s+(?:(type\b)\s*)?(\*(?:\s+as\s+[A-Za-z_$][\w$]*)?|\{[^{}]*\}|[A-Za-z_$][\w$]*(?:\s*,\s*(?:\*(?:\s+as\s+[A-Za-z_$][\w$]*)?|\{[^{}]*\}))?)\s*from\s*['"]([^'"]+)['"]"#,
        )
        .unwrap(),
        dynamic_re: Regex::new(
            r#"(?m)(?:^\s*import\s*|\bimport\s*\(\s*|\brequire\s*\(\s*|\bmock\.module\s*\(\s*|\b(?:vi|jest)\.(?:doM|m)ock\s*\(\s*)['"]([^'"]+)['"]"#,
        )
        .unwrap(),
    }
}

fn strip_code_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' {
                if let Some(esc) = chars.next() {
                    out.push(esc);
                }
            } else if c == q {
                quote = None;
            }
        } else if matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
            out.push(c);
        } else if c == '/' && chars.peek() == Some(&'/') {
            chars.next();
            for nc in chars.by_ref() {
                if nc == '\n' {
                    out.push('\n');
                    break;
                }
            }
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(nc) = chars.next() {
                if nc == '\n' {
                    out.push('\n');
                } else if nc == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn is_inline_type_specifier_item(item: &str) -> bool {
    let toks: Vec<&str> = item.split_whitespace().collect();
    toks.len() >= 2 && toks[0] == "type" && !(toks.len() == 3 && toks[1] == "as")
}

/// Returns `(specifier, is_type_only, is_reexport)` for every import/re-export/mock in `src`.
fn extract_import_occurrences(src: &str, matchers: &ImportMatchers) -> Vec<(String, bool, bool)> {
    let clean = strip_code_comments(src);
    let mut out = Vec::new();

    for cap in matchers.from_stmt_re.captures_iter(&clean) {
        let kw = &cap[1];
        let has_top_type = cap.get(2).is_some();
        let clause = cap[3].trim();
        let spec = cap[4].to_string();

        let is_reexport = kw == "export";
        let is_type_only = if has_top_type {
            true
        } else if clause.starts_with('{') && clause.ends_with('}') {
            let inner = &clause[1..clause.len() - 1];
            let items: Vec<&str> = inner
                .split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            !items.is_empty() && items.iter().all(|it| is_inline_type_specifier_item(it))
        } else {
            false
        };

        out.push((spec, is_type_only, is_reexport));
    }

    for cap in matchers.dynamic_re.captures_iter(&clean) {
        out.push((cap[1].to_string(), false, false));
    }

    out
}

/// Indexes all TypeScript/JavaScript source & test files (`*.{ts,tsx,js,jsx,mjs}`), resolving
/// relative paths, `tsconfig.json` `paths` aliases (including `extends` chains), workspace
/// `package.json` `exports`, dynamic `import()`, `require()`, `mock.module()`, `vi.mock()`, and
/// `jest.mock()`.
pub fn index_repository(repo_root: &Path, db: &StateDb) -> Result<(usize, usize), String> {
    db.clear_graph()?;
    let mut ts_files = Vec::new();
    collect_ts_files(repo_root, repo_root, &mut ts_files).map_err(|e| e.to_string())?;

    let file_set: BTreeSet<String> = ts_files
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();

    let alias_rules = load_tsconfig_aliases(repo_root);
    let pkg_exports = load_workspace_package_exports(repo_root);
    let matchers = compile_import_matchers();

    let mut edge_count = 0usize;
    let mut spec_count = 0usize;

    for rel in &ts_files {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let (edges, specs) = index_single_file(
            repo_root,
            db,
            &rel_str,
            &file_set,
            &alias_rules,
            &pkg_exports,
            &matchers,
        )?;
        edge_count += edges;
        spec_count += specs;
    }

    Ok((edge_count, spec_count))
}

/// Incrementally re-indexes a targeted set of modified/created files in the graph database.
pub fn update_files_in_graph(
    repo_root: &Path,
    db: &StateDb,
    updated_rel_paths: &[String],
) -> Result<(), String> {
    if updated_rel_paths.is_empty() {
        return Ok(());
    }

    let mut ts_files = Vec::new();
    collect_ts_files(repo_root, repo_root, &mut ts_files).map_err(|e| e.to_string())?;
    let file_set: BTreeSet<String> = ts_files
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();

    let alias_rules = load_tsconfig_aliases(repo_root);
    let pkg_exports = load_workspace_package_exports(repo_root);
    let matchers = compile_import_matchers();

    for raw_rel in updated_rel_paths {
        let rel_str = raw_rel.replace('\\', "/");
        if !is_indexable_code_file(&rel_str) {
            continue;
        }
        db.clear_file_graph_entries(&rel_str)?;
        let _ = index_single_file(
            repo_root,
            db,
            &rel_str,
            &file_set,
            &alias_rules,
            &pkg_exports,
            &matchers,
        )?;
    }
    Ok(())
}

fn index_single_file(
    repo_root: &Path,
    db: &StateDb,
    rel_str: &str,
    file_set: &BTreeSet<String>,
    alias_rules: &[PathAliasRule],
    pkg_exports: &BTreeMap<String, (String, BTreeMap<String, String>)>,
    matchers: &ImportMatchers,
) -> Result<(usize, usize), String> {
    let abs = repo_root.join(rel_str);
    let content = match fs::read_to_string(&abs) {
        Ok(c) => c,
        Err(_) => return Ok((0, 0)),
    };

    let mut edge_count = 0usize;
    let mut spec_count = 0usize;

    for (spec, is_type_only, is_reexport) in extract_import_occurrences(&content, matchers) {
        if let Some(resolved) =
            resolve_specifier(rel_str, &spec, file_set, alias_rules, pkg_exports)
        {
            if resolved != rel_str {
                db.insert_import_edge_kind(rel_str, &resolved, is_type_only, is_reexport)?;
                edge_count += 1;
            }
        }
    }

    if is_spec_or_test_file(rel_str) {
        let blocks = extract_spec_blocks(&content);
        if blocks.is_empty() {
            // Ensure every test/isolated file is registered in `all_indexed_specs` even if helper-driven
            db.insert_spec_assertion(rel_str, "(suite)", &[])?;
            spec_count += 1;
        } else {
            for (title, expects) in blocks {
                db.insert_spec_assertion(rel_str, &title, &expects)?;
                spec_count += 1;
            }
        }
    } else {
        for (sym, sig) in extract_exports(&content) {
            db.insert_export(rel_str, &sym, &sig)?;
        }
    }

    Ok((edge_count, spec_count))
}

#[derive(Debug, Clone)]
pub struct ImpactPlan {
    pub run_all_suites: bool,
    pub affected_sources: Vec<String>,
    pub affected_specs: Vec<String>,
    pub typecheck_cone: Vec<String>,
}

/// Computes exact affected sources + test suites for a set of modified/deleted paths,
/// handling code imports, deleted importers, non-code package assets (CSS/fonts/fixtures),
/// and shared root/preload configs (`run_all_suites = true`).
pub fn compute_impact_plan(
    db: &StateDb,
    meta: &WorkspaceTestMeta,
    touched_paths: &[String],
) -> Result<ImpactPlan, String> {
    compute_impact_plan_with_untracked(db, meta, touched_paths, &BTreeSet::new())
}

pub fn compute_impact_plan_with_untracked(
    db: &StateDb,
    meta: &WorkspaceTestMeta,
    touched_paths: &[String],
    untracked_paths: &BTreeSet<String>,
) -> Result<ImpactPlan, String> {
    let mut run_all = false;
    let mut code_seeds = Vec::new();
    let mut non_code_packages = BTreeSet::new();

    for file in touched_paths {
        if is_global_test_escalation_file(file, meta) {
            run_all = true;
            break;
        }

        // Untracked non-code/non-config scratch files (e.g. `s.sh`, `.planning/*`)
        // cannot be imported by tracked suites and must never trigger a full-repo run.
        if untracked_paths.contains(file) && !is_indexable_code_file(file) {
            continue;
        }

        if is_repo_hygiene_file(file) {
            continue;
        }

        if is_indexable_code_file(file) {
            code_seeds.push(file.clone());
            continue;
        }

        if let Some(pkg) = meta
            .package_affects
            .keys()
            .find(|pkg| file.starts_with(&format!("{pkg}/")))
        {
            if let Some(affected_pkgs) = meta.package_affects.get(pkg) {
                for ap in affected_pkgs {
                    non_code_packages.insert(ap.clone());
                }
            }
        }
    }

    if run_all {
        let all_specs = db.all_indexed_specs()?;
        let mut typecheck_cone: BTreeSet<String> = code_seeds.iter().cloned().collect();
        typecheck_cone.extend(all_specs.iter().cloned());
        return Ok(ImpactPlan {
            run_all_suites: true,
            affected_sources: code_seeds,
            affected_specs: all_specs,
            typecheck_cone: typecheck_cone.into_iter().collect(),
        });
    }

    let (raw_sources, mut specs_vec, raw_tc_cone) = db.transitive_dependents(&code_seeds)?;
    let mut affected_sources = Vec::new();
    for s in raw_sources {
        if is_spec_or_test_file(&s) {
            specs_vec.push(s);
        } else {
            affected_sources.push(s);
        }
    }
    let mut spec_set: BTreeSet<String> = specs_vec.drain(..).collect();
    let mut tc_set: BTreeSet<String> = raw_tc_cone.into_iter().collect();
    for seed in &code_seeds {
        if is_spec_or_test_file(seed) {
            spec_set.insert(seed.clone());
            tc_set.insert(seed.clone());
        }
    }

    if !non_code_packages.is_empty() {
        for sp in db.all_indexed_specs()? {
            if non_code_packages
                .iter()
                .any(|pkg| sp.starts_with(&format!("{pkg}/")))
            {
                tc_set.insert(sp.clone());
                spec_set.insert(sp);
            }
        }
    }

    Ok(ImpactPlan {
        run_all_suites: false,
        affected_sources,
        affected_specs: spec_set.into_iter().collect(),
        typecheck_cone: tc_set.into_iter().collect(),
    })
}

fn is_global_test_escalation_file(path: &str, meta: &WorkspaceTestMeta) -> bool {
    let clean = path.trim_start_matches("./");
    clean == "scripts/run-tests.ts"
        || meta
            .preload_files
            .iter()
            .any(|p| p.trim_start_matches("./") == clean)
        || is_config_filename(clean)
        || is_js_lockfile(clean)
}

fn is_js_lockfile(path: &str) -> bool {
    let base = Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    matches!(
        base.as_ref(),
        "bun.lock" | "bun.lockb" | "pnpm-lock.yaml" | "package-lock.json" | "yarn.lock"
    )
}

fn is_repo_hygiene_file(path: &str) -> bool {
    let clean = path.trim_start_matches("./");
    let base = Path::new(clean)
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    if matches!(
        base.as_ref(),
        ".gitignore"
            | ".gitattributes"
            | ".gitmodules"
            | ".editorconfig"
            | ".nvmrc"
            | ".node-version"
            | ".tool-versions"
            | ".mise.toml"
            | ".npmrc"
            | ".yarnrc"
            | ".yarnrc.yml"
            | ".mcp.json"
            | "txd.toml"
            | "renovate.json"
            | "biome.json"
            | "biome.jsonc"
            | ".oxlintrc.json"
            | "oxlint.json"
            | ".dockerignore"
            | "Makefile"
            | "justfile"
    ) || base.starts_with("LICENSE")
        || base.starts_with("CHANGELOG")
        || base.starts_with("Dockerfile")
        || base.starts_with("docker-compose")
        || base.starts_with(".prettierrc")
        || base.starts_with("prettier.config.")
        || base.starts_with("eslint.config.")
        || base.starts_with(".eslintrc")
    {
        return true;
    }

    if !is_indexable_code_file(clean) {
        for prefix in [
            ".husky/",
            ".github/",
            ".vscode/",
            ".cursor/",
            ".idea/",
            ".claude/",
            "docs/",
            "supabase/",
            "migrations/",
        ] {
            if clean.starts_with(prefix) {
                return true;
            }
        }
        if matches!(
            Path::new(clean).extension().and_then(|e| e.to_str()),
            Some("md" | "mdx" | "txt" | "sql" | "sh" | "toml" | "yml" | "yaml")
        ) {
            return true;
        }
    }

    false
}

fn is_indexable_code_file(path: &str) -> bool {
    path.ends_with(".ts")
        || path.ends_with(".tsx")
        || path.ends_with(".js")
        || path.ends_with(".jsx")
        || path.ends_with(".mjs")
        || path.ends_with(".cjs")
        || path.ends_with(".mts")
        || path.ends_with(".cts")
}

fn is_spec_or_test_file(path: &str) -> bool {
    is_test_file_path(path)
        || path.ends_with(".spec.js")
        || path.ends_with(".spec.jsx")
        || path.ends_with(".spec.mjs")
        || path.ends_with(".test.js")
        || path.ends_with(".test.jsx")
        || path.ends_with(".test.mjs")
}

fn is_config_filename(path: &str) -> bool {
    let base = Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    base == "package.json"
        || base == "bunfig.toml"
        || base == "pnpm-workspace.yaml"
        || (base.starts_with("tsconfig") && base.ends_with(".json"))
        || base.starts_with("vitest.config.")
        || base.starts_with("vitest.workspace.")
        || base.starts_with("jest.config.")
}

fn collect_ts_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if name_s.starts_with('.')
            || name_s == "node_modules"
            || name_s == "dist"
            || name_s == "build"
            || name_s == "target"
        {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_ts_files(root, &path, out)?;
        } else if is_indexable_code_file(&name_s) {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_path_buf());
            }
        }
    }
    if dir == root {
        let hooks_dir = root.join(".claude/hooks");
        if hooks_dir.is_dir() {
            collect_ts_files(root, &hooks_dir, out)?;
        }
    }
    Ok(())
}

/// Resolves relative `"extends"` target(s) in a `tsconfig.json` (string or array of strings).
pub(crate) fn resolve_relative_tsconfig_extends(cfg_path: &Path, val: &Value) -> Vec<PathBuf> {
    let Some(cfg_dir) = cfg_path.parent() else {
        return Vec::new();
    };
    let mut raw_entries: Vec<&str> = Vec::new();
    if let Some(s) = val.get("extends").and_then(|e| e.as_str()) {
        raw_entries.push(s);
    } else if let Some(arr) = val.get("extends").and_then(|e| e.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                raw_entries.push(s);
            }
        }
    }

    let mut out = Vec::new();
    for ext in raw_entries {
        if !(ext.starts_with("./") || ext.starts_with("../")) {
            continue;
        }
        let joined = normalize_path_preserve_root(&cfg_dir.join(ext));
        if joined.is_file() {
            out.push(joined);
        } else if !ext.ends_with(".json") {
            let with_json = normalize_path_preserve_root(&cfg_dir.join(format!("{ext}.json")));
            if with_json.is_file() {
                out.push(with_json);
                continue;
            }
            let as_dir_cfg = joined.join("tsconfig.json");
            if as_dir_cfg.is_file() {
                out.push(as_dir_cfg);
            }
        } else if joined.is_dir() {
            let as_dir_cfg = joined.join("tsconfig.json");
            if as_dir_cfg.is_file() {
                out.push(as_dir_cfg);
            }
        }
    }
    out
}

fn normalize_path_preserve_root(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(p) => out.push(p),
        }
    }
    out
}

fn load_tsconfig_aliases(repo_root: &Path) -> Vec<PathAliasRule> {
    let mut tsconfig_paths = Vec::new();
    let root_cfg = repo_root.join("tsconfig.json");
    if root_cfg.is_file() {
        tsconfig_paths.push(root_cfg);
    }
    for pkg_dir in discover_workspace_packages(repo_root) {
        let p = pkg_dir.join("tsconfig.json");
        if p.is_file() && !tsconfig_paths.contains(&p) {
            tsconfig_paths.push(p);
        }
    }

    let mut rules = Vec::new();
    for cfg_path in tsconfig_paths {
        let cfg_dir = cfg_path.parent().unwrap_or(repo_root);
        let scope_rel = cfg_dir
            .strip_prefix(repo_root)
            .ok()
            .map(|p| {
                let s = p.to_string_lossy().replace('\\', "/");
                if s.is_empty() { s } else { format!("{s}/") }
            })
            .unwrap_or_default();

        let mut visited = BTreeSet::new();
        let mut seen_aliases = BTreeSet::new();
        collect_tsconfig_alias_chain(
            repo_root,
            &cfg_path,
            &scope_rel,
            0,
            &mut visited,
            &mut seen_aliases,
            &mut rules,
        );
    }

    // Prefer deeper workspace-specific scopes (e.g. `apps/web/`) before root aliases.
    // `sort_by` is stable so child-over-parent and paths-array ordering are preserved.
    rules.sort_by(|a, b| b.scope_prefix.len().cmp(&a.scope_prefix.len()));
    rules
}

fn collect_tsconfig_alias_chain(
    repo_root: &Path,
    cfg_path: &Path,
    scope_rel: &str,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    seen_aliases: &mut BTreeSet<String>,
    out_rules: &mut Vec<PathAliasRule>,
) {
    if depth > 8 || !cfg_path.is_file() {
        return;
    }
    let key_path = normalize_path_preserve_root(cfg_path);
    if !visited.insert(key_path) {
        return;
    }

    let Ok(raw) = fs::read_to_string(cfg_path) else {
        return;
    };
    let clean = strip_jsonc(&raw);
    let Ok(val) = serde_json::from_str::<Value>(&clean) else {
        return;
    };

    let cfg_dir = cfg_path.parent().unwrap_or(repo_root);
    let base_url = val["compilerOptions"]["baseUrl"].as_str().unwrap_or(".");
    let base_dir = normalize_path_preserve_root(&cfg_dir.join(base_url));
    let base_rel = base_dir
        .strip_prefix(repo_root)
        .unwrap_or_else(|_| Path::new(""));

    if let Some(paths_obj) = val["compilerOptions"]["paths"].as_object() {
        for (alias_pat, targets_val) in paths_obj {
            if !seen_aliases.insert(alias_pat.clone()) {
                continue;
            }
            let Some(arr) = targets_val.as_array() else {
                continue;
            };
            for target_item in arr {
                let Some(t_pat) = target_item.as_str() else {
                    continue;
                };
                if let Some(alias_pref) = alias_pat.strip_suffix('*') {
                    let t_pref = t_pat.trim_end_matches('*');
                    let joined = normalize_rel_path(&base_rel.join(t_pref));
                    let mut target_prefix = joined.to_string_lossy().replace('\\', "/");
                    if t_pref.ends_with('/') && !target_prefix.ends_with('/') {
                        target_prefix.push('/');
                    }
                    out_rules.push(PathAliasRule {
                        scope_prefix: scope_rel.to_string(),
                        alias_prefix: alias_pref.to_string(),
                        alias_exact: None,
                        target_prefix,
                    });
                } else {
                    let joined = normalize_rel_path(&base_rel.join(t_pat));
                    out_rules.push(PathAliasRule {
                        scope_prefix: scope_rel.to_string(),
                        alias_prefix: String::new(),
                        alias_exact: Some(alias_pat.clone()),
                        target_prefix: joined.to_string_lossy().replace('\\', "/"),
                    });
                }
            }
        }
    }

    // In TS 5.0+, when `extends` is an array, later entries take precedence over earlier ones.
    let parents = resolve_relative_tsconfig_extends(cfg_path, &val);
    for parent_cfg in parents.into_iter().rev() {
        collect_tsconfig_alias_chain(
            repo_root,
            &parent_cfg,
            scope_rel,
            depth + 1,
            visited,
            seen_aliases,
            out_rules,
        );
    }
}

/// Maps package name (e.g. `@sovereign-decks/card-core`) -> `(pkg_rel_dir, subpath_map)`
fn load_workspace_package_exports(
    repo_root: &Path,
) -> BTreeMap<String, (String, BTreeMap<String, String>)> {
    let mut out = BTreeMap::new();
    for pkg_path in discover_workspace_packages(repo_root) {
        let manifest = pkg_path.join("package.json");
        if !manifest.is_file() {
            continue;
        }
        let pkg_dir = match pkg_path.strip_prefix(repo_root) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        if let Ok(raw) = fs::read_to_string(&manifest) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                let Some(pkg_name) = v["name"].as_str() else {
                    continue;
                };
                let mut exports_map = BTreeMap::new();
                if let Some(exp_obj) = v["exports"].as_object() {
                    for (sub_k, sub_v) in exp_obj {
                        let target = sub_v
                            .as_str()
                            .or_else(|| sub_v.get("import").and_then(|i| i.as_str()))
                            .or_else(|| sub_v.get("default").and_then(|d| d.as_str()));
                        if let Some(t) = target {
                            exports_map.insert(sub_k.clone(), t.to_string());
                        }
                    }
                } else if let Some(single) = v["exports"].as_str() {
                    exports_map.insert(".".to_string(), single.to_string());
                }
                out.insert(pkg_name.to_string(), (pkg_dir, exports_map));
            }
        }
    }
    out
}

fn resolve_candidate_in_files(base: &str, files: &BTreeSet<String>) -> Option<String> {
    let stem = base
        .trim_end_matches(".mjs")
        .trim_end_matches(".js")
        .trim_end_matches(".jsx")
        .trim_end_matches(".ts")
        .trim_end_matches(".tsx");

    for cand in [
        base.to_string(),
        format!("{stem}.ts"),
        format!("{stem}.tsx"),
        format!("{stem}.js"),
        format!("{stem}.jsx"),
        format!("{stem}.mjs"),
        format!("{stem}/index.ts"),
        format!("{stem}/index.tsx"),
        format!("{stem}/index.js"),
        format!("{stem}/index.jsx"),
        format!("{stem}/index.mjs"),
    ] {
        if files.contains(&cand) {
            return Some(cand);
        }
    }
    None
}

fn resolve_specifier(
    from_file: &str,
    specifier: &str,
    files: &BTreeSet<String>,
    alias_rules: &[PathAliasRule],
    pkg_exports: &BTreeMap<String, (String, BTreeMap<String, String>)>,
) -> Option<String> {
    if specifier.starts_with("./") || specifier.starts_with("../") {
        let parent = Path::new(from_file).parent().unwrap_or_else(|| Path::new(""));
        let norm = normalize_rel_path(&parent.join(specifier));
        let base = norm.to_string_lossy().replace('\\', "/");
        return resolve_candidate_in_files(&base, files);
    }

    // 1. Check tsconfig.json `paths` aliases scoped to `from_file`, trying every target entry.
    for rule in alias_rules {
        if !rule.scope_prefix.is_empty() && !from_file.starts_with(&rule.scope_prefix) {
            continue;
        }
        let cand_base = if let Some(exact) = &rule.alias_exact {
            if specifier == exact {
                Some(rule.target_prefix.clone())
            } else {
                None
            }
        } else {
            specifier
                .strip_prefix(&rule.alias_prefix)
                .map(|rest| format!("{}{rest}", rule.target_prefix))
        };
        if let Some(base) = cand_base {
            if let Some(found) = resolve_candidate_in_files(&base, files) {
                return Some(found);
            }
        }
    }

    // 2. Check workspace `package.json` exports (e.g. `@sovereign-decks/ui/config`)
    for (pkg_name, (pkg_dir, exp_map)) in pkg_exports {
        let cand_base = if specifier == pkg_name {
            let mapped = exp_map
                .get(".")
                .cloned()
                .unwrap_or_else(|| "src/index.ts".to_string());
            let joined = normalize_rel_path(&Path::new(pkg_dir).join(mapped));
            Some(joined.to_string_lossy().replace('\\', "/"))
        } else if let Some(sub) = specifier.strip_prefix(&format!("{pkg_name}/")) {
            let key = format!("./{sub}");
            let mapped = exp_map
                .get(&key)
                .cloned()
                .unwrap_or_else(|| format!("src/{sub}"));
            let joined = normalize_rel_path(&Path::new(pkg_dir).join(mapped));
            Some(joined.to_string_lossy().replace('\\', "/"))
        } else {
            None
        };
        if let Some(base) = cand_base {
            if let Some(found) = resolve_candidate_in_files(&base, files) {
                return Some(found);
            }
        }
    }

    None
}

pub(crate) fn strip_jsonc(raw: &str) -> String {
    // Strip // and /* */ comments (outside quotes) and trailing commas before } or ]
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

    let re_trailing = Regex::new(r",(\s*[}\]])").unwrap();
    re_trailing.replace_all(&out, "$1").into_owned()
}

fn normalize_rel_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(p) => out.push(p),
            _ => {}
        }
    }
    out
}

fn extract_exports(src: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let lines: Vec<&str> = src.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.starts_with("export function ")
            || trimmed.starts_with("export async function ")
            || trimmed.starts_with("export interface ")
            || trimmed.starts_with("export type ")
            || trimmed.starts_with("export const ")
        {
            let mut sig = trimmed.to_string();
            while !sig.contains('{') && !sig.ends_with(';') && sig.len() < 180 && i + 1 < lines.len()
            {
                i += 1;
                sig.push(' ');
                sig.push_str(lines[i].trim());
            }
            if let Some(brace) = sig.find('{') {
                if !sig.starts_with("export interface") {
                    sig = sig[..brace].trim().to_string();
                }
            }
            if let Some(sym) = parse_export_name(trimmed) {
                out.push((sym, sig));
            }
        }
        i += 1;
    }
    out
}

fn parse_export_name(line: &str) -> Option<String> {
    let rest = line
        .strip_prefix("export async function ")
        .or_else(|| line.strip_prefix("export function "))
        .or_else(|| line.strip_prefix("export interface "))
        .or_else(|| line.strip_prefix("export type "))
        .or_else(|| line.strip_prefix("export const "))?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() { None } else { Some(name) }
}

fn extract_spec_blocks(src: &str) -> Vec<(String, Vec<String>)> {
    let mut blocks = Vec::new();
    let mut current_title: Option<String> = None;
    let mut current_expects: Vec<String> = Vec::new();

    for line in src.lines() {
        let t = line.trim();
        if let Some(title) = parse_it_title(t) {
            if let Some(prev) = current_title.take() {
                blocks.push((prev, std::mem::take(&mut current_expects)));
            }
            current_title = Some(title);
            continue;
        }
        if current_title.is_some() && t.starts_with("expect(") {
            current_expects.push(t.to_string());
        }
    }

    if let Some(prev) = current_title.take() {
        blocks.push((prev, current_expects));
    }
    blocks
}

fn parse_it_title(line: &str) -> Option<String> {
    let rest = line
        .strip_prefix("it(")
        .or_else(|| line.strip_prefix("test("))
        .or_else(|| line.strip_prefix("it.serial("))?;
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' && quote != '`' {
        return None;
    }
    let inner = &rest[1..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_tree::GitPaths;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn make_temp_repo(tag: &str) -> (PathBuf, GitPaths) {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "txd_spec_test_{}_{}_{}",
            tag,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let git_dir = root.join("git");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(git_dir.join("info/txd")).unwrap();
        let gp = GitPaths {
            worktree_root: repo,
            git_dir: git_dir.clone(),
            common_dir: git_dir,
        };
        (root, gp)
    }

    #[test]
    fn discovers_pnpm_workspace_with_exclusions_and_package_json_workspaces() {
        let (root, gp) = make_temp_repo("pnpm_ws");
        let repo = &gp.worktree_root;

        fs::write(
            repo.join("pnpm-workspace.yaml"),
            "packages:\n  - 'apps/*'\n  - 'packages/*'\n  - 'custom/*'\n  - '!packages/ignored'\n",
        )
        .unwrap();
        fs::create_dir_all(repo.join("apps/web")).unwrap();
        fs::create_dir_all(repo.join("packages/core")).unwrap();
        fs::create_dir_all(repo.join("packages/ignored")).unwrap();
        fs::create_dir_all(repo.join("custom/sdk")).unwrap();

        let pkgs: Vec<String> = discover_workspace_packages(repo)
            .into_iter()
            .map(|p| {
                p.strip_prefix(repo)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(pkgs, vec!["apps/web", "custom/sdk", "packages/core"]);

        // Also verify package.json#workspaces object form (`{"packages": [...]}`)
        fs::remove_file(repo.join("pnpm-workspace.yaml")).unwrap();
        fs::write(
            repo.join("package.json"),
            r#"{"workspaces": {"packages": ["custom/*", "services/*", "!services/old"]}}"#,
        )
        .unwrap();
        fs::create_dir_all(repo.join("services/api")).unwrap();
        fs::create_dir_all(repo.join("services/old")).unwrap();

        let pkgs2: Vec<String> = discover_workspace_packages(repo)
            .into_iter()
            .map(|p| {
                p.strip_prefix(repo)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert!(pkgs2.contains(&"custom/sdk".to_string()));
        assert!(pkgs2.contains(&"services/api".to_string()));
        assert!(!pkgs2.contains(&"services/old".to_string()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_tsconfig_extends_multi_target_paths_and_vi_jest_mocks_and_js_tests() {
        let (root, gp) = make_temp_repo("tsconfig_mocks");
        let repo = &gp.worktree_root;

        fs::write(
            repo.join("package.json"),
            r#"{"workspaces": ["apps/*", "packages/*"]}"#,
        )
        .unwrap();
        fs::write(
            repo.join("tsconfig.base.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@shared/*": ["packages/primary/*", "packages/fallback/*"]
                    }
                }
            }"#,
        )
        .unwrap();
        fs::create_dir_all(repo.join("apps/web/src")).unwrap();
        fs::create_dir_all(repo.join("packages/fallback")).unwrap();
        fs::write(
            repo.join("apps/web/tsconfig.json"),
            r#"{
                "extends": "../../tsconfig.base.json",
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "~/*": ["./src/*"]
                    }
                }
            }"#,
        )
        .unwrap();

        fs::write(
            repo.join("packages/fallback/auth.ts"),
            "export function verifyToken() { return true; }\n",
        )
        .unwrap();
        fs::write(
            repo.join("apps/web/src/helper.mjs"),
            "export const flag = true;\n",
        )
        .unwrap();
        fs::write(
            repo.join("apps/web/src/auth.test.ts"),
            r#"
vi.mock("@shared/auth", () => ({ verifyToken: () => false }));
it("checks token", () => {
    expect(true).toBe(true);
});
"#,
        )
        .unwrap();
        fs::write(
            repo.join("apps/web/src/helper.test.js"),
            r#"
jest.mock('./helper.mjs');
test("checks helper", () => {
    expect(1).toBe(1);
});
"#,
        )
        .unwrap();

        let db = StateDb::open(&gp).unwrap();
        let (edges, specs) = index_repository(repo, &db).unwrap();
        assert_eq!(edges, 2);
        assert_eq!(specs, 2);

        let meta = discover_workspace_meta(repo);
        let plan_ts = compute_impact_plan(
            &db,
            &meta,
            &["packages/fallback/auth.ts".to_string()],
        )
        .unwrap();
        assert!(!plan_ts.run_all_suites);
        assert_eq!(plan_ts.affected_specs, vec!["apps/web/src/auth.test.ts"]);

        let plan_js = compute_impact_plan(
            &db,
            &meta,
            &["apps/web/src/helper.mjs".to_string()],
        )
        .unwrap();
        assert!(!plan_js.run_all_suites);
        assert_eq!(plan_js.affected_specs, vec!["apps/web/src/helper.test.js"]);

        // Test incremental `update_files_in_graph` picks up newly added spec file and clears stale edges
        fs::write(
            repo.join("apps/web/src/extra.spec.mjs"),
            "import './helper.mjs';\nit('extra', () => { expect(1).toBe(1); });\n",
        )
        .unwrap();
        update_files_in_graph(repo, &db, &["apps/web/src/extra.spec.mjs".to_string()]).unwrap();
        let plan_js2 = compute_impact_plan(
            &db,
            &meta,
            &["apps/web/src/helper.mjs".to_string()],
        )
        .unwrap();
        assert_eq!(
            plan_js2.affected_specs,
            vec![
                "apps/web/src/extra.spec.mjs",
                "apps/web/src/helper.test.js"
            ]
        );

        // Removing the import from `extra.spec.mjs` must drop the stale edge from the graph
        fs::write(
            repo.join("apps/web/src/extra.spec.mjs"),
            "it('extra-renamed', () => { expect(2).toBe(2); });\n",
        )
        .unwrap();
        update_files_in_graph(repo, &db, &["apps/web/src/extra.spec.mjs".to_string()]).unwrap();
        let plan_js3 = compute_impact_plan(
            &db,
            &meta,
            &["apps/web/src/helper.mjs".to_string()],
        )
        .unwrap();
        assert_eq!(plan_js3.affected_specs, vec!["apps/web/src/helper.test.js"]);
        let extra_assertions = db
            .assertions_for_specs(&["apps/web/src/extra.spec.mjs".to_string()])
            .unwrap();
        assert_eq!(extra_assertions.len(), 1);
        assert_eq!(extra_assertions[0].test_title, "extra-renamed");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tsconfig_extends_cycle_guard_terminates() {
        let (root, gp) = make_temp_repo("cycle");
        let repo = &gp.worktree_root;
        fs::write(
            repo.join("tsconfig.json"),
            r#"{"extends": "./tsconfig.a.json", "compilerOptions": {"paths": {"@a/*": ["src/*"]}}}"#,
        )
        .unwrap();
        fs::write(
            repo.join("tsconfig.a.json"),
            r#"{"extends": "./tsconfig.json", "compilerOptions": {"paths": {"@b/*": ["lib/*"]}}}"#,
        )
        .unwrap();

        let rules = load_tsconfig_aliases(repo);
        assert_eq!(rules.len(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_runner_kind_with_config_override_and_auto_detection() {
        let (root, gp) = make_temp_repo("runner_detect");
        let repo = &gp.worktree_root;
        let default_cfg = RepoConfig::default();

        // Empty repo defaults to Vitest
        assert_eq!(detect_test_runner_kind(repo, &default_cfg), RunnerKind::Vitest);

        // Jest config triggers Jest
        fs::write(repo.join("jest.config.ts"), "export default {};\n").unwrap();
        assert_eq!(detect_test_runner_kind(repo, &default_cfg), RunnerKind::Jest);

        // bunfig.toml takes precedence over Jest in auto mode
        fs::write(repo.join("bunfig.toml"), "[test]\n").unwrap();
        assert_eq!(detect_test_runner_kind(repo, &default_cfg), RunnerKind::Bun);

        // Explicit RepoConfig overrides auto-detection
        let mut cfg = RepoConfig::default();
        cfg.test.runner = "jest".to_string();
        assert_eq!(detect_test_runner_kind(repo, &cfg), RunnerKind::Jest);

        cfg.test.runner = "custom".to_string();
        cfg.test.command = Some("npm run test:unit -- {specs}".to_string());
        assert_eq!(
            detect_test_runner_kind(repo, &cfg),
            RunnerKind::Custom("npm run test:unit -- {specs}".to_string())
        );

        // Auto runner with explicit command also selects Custom
        cfg.test.runner = "auto".to_string();
        assert_eq!(
            detect_test_runner_kind(repo, &cfg),
            RunnerKind::Custom("npm run test:unit -- {specs}".to_string())
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classifies_type_only_and_reexport_specifiers_without_semicolons() {
        let matchers = compile_import_matchers();
        let src = r#"
import './polyfill'
// import { fake } from './commented'
export interface Dummy {
  id: string
}
import type { Env } from '../index'
import {
  type CardConfig,
  type Suit as CardSuit,
} from '@sovereign-decks/card-core'
import { type OnlyType, realFn } from './mixed'
export * from './barrel-all'
export type { PublicType } from './barrel-type'
mock.module('../src/lib/jwt', () => ({}))
"#;
        let occ = extract_import_occurrences(src, &matchers);
        assert!(occ.contains(&("./polyfill".to_string(), false, false)));
        assert!(!occ.iter().any(|(s, _, _)| s == "./commented"));
        assert!(occ.contains(&("../index".to_string(), true, false)));
        assert!(occ.contains(&("@sovereign-decks/card-core".to_string(), true, false)));
        assert!(occ.contains(&("./mixed".to_string(), false, false)));
        assert!(occ.contains(&("./barrel-all".to_string(), false, true)));
        assert!(occ.contains(&("./barrel-type".to_string(), true, true)));
        assert!(occ.contains(&("../src/lib/jwt".to_string(), false, false)));

        // Non-ASCII UTF-8 escapes and unclosed trailing quotes never panic or swallow earlier imports
        let utf8_src = "import { a } from './utf8-ok'\nconst suit = \"\\♠—\"; const broken = \"\\♠";
        let utf8_occ = extract_import_occurrences(utf8_src, &matchers);
        assert_eq!(utf8_occ, vec![("./utf8-ok".to_string(), false, false)]);
    }

    #[test]
    fn untracked_root_scratch_file_does_not_trigger_all_suites() {
        let (root, gp) = make_temp_repo("untracked_scratch");
        let repo = &gp.worktree_root;
        fs::create_dir_all(repo.join("apps/web/src")).unwrap();
        fs::write(
            repo.join("package.json"),
            r#"{"workspaces":["apps/*"]}"#,
        )
        .unwrap();
        fs::write(
            repo.join("apps/web/package.json"),
            r#"{"name":"@demo/web"}"#,
        )
        .unwrap();
        fs::write(repo.join("apps/web/src/a.ts"), "export const a = 1;\n").unwrap();
        fs::write(
            repo.join("apps/web/src/a.test.ts"),
            "import { a } from './a';\nit('ok', () => expect(a).toBe(1));\n",
        )
        .unwrap();
        fs::create_dir_all(repo.join("server/tests")).unwrap();
        fs::write(repo.join("server/package.json"), r#"{"name":"@demo/server"}"#).unwrap();
        fs::write(
            repo.join("server/tests/other.test.ts"),
            "it('other', () => expect(1).toBe(1));\n",
        )
        .unwrap();

        let db = StateDb::open(&gp).unwrap();
        index_repository(repo, &db).unwrap();
        let meta = discover_workspace_meta(repo);

        let mut untracked = BTreeSet::new();
        untracked.insert("s.sh".to_string());

        let plan = compute_impact_plan_with_untracked(
            &db,
            &meta,
            &["apps/web/src/a.ts".to_string(), "s.sh".to_string()],
            &untracked,
        )
        .unwrap();
        assert!(!plan.run_all_suites);
        assert_eq!(plan.affected_specs, vec!["apps/web/src/a.test.ts"]);

        // Tracked JS lockfile still triggers `run_all_suites`
        let tracked_plan = compute_impact_plan_with_untracked(
            &db,
            &meta,
            &["apps/web/src/a.ts".to_string(), "bun.lock".to_string()],
            &untracked,
        )
        .unwrap();
        assert!(tracked_plan.run_all_suites);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn repo_hygiene_commits_short_circuit_to_zero_specs_while_configs_and_claude_hooks_target_accurately()
    {
        let (root, gp) = make_temp_repo("hygiene_short_circuit");
        let repo = &gp.worktree_root;
        fs::create_dir_all(repo.join("apps/web/src")).unwrap();
        fs::create_dir_all(repo.join(".claude/hooks")).unwrap();
        fs::write(repo.join("package.json"), r#"{"workspaces":["apps/*"]}"#).unwrap();
        fs::write(repo.join("apps/web/package.json"), r#"{"name":"@demo/web"}"#).unwrap();
        fs::write(repo.join("apps/web/src/a.ts"), "export const a = 1;\n").unwrap();
        fs::write(
            repo.join("apps/web/src/a.test.ts"),
            "import { a } from './a'; it('ok', () => expect(a).toBe(1));\n",
        )
        .unwrap();
        fs::write(repo.join(".claude/hooks/guard.ts"), "export const ok = true;\n").unwrap();
        fs::write(
            repo.join(".claude/hooks/guard.test.ts"),
            "import { ok } from './guard'; it('ok', () => expect(ok).toBe(true));\n",
        )
        .unwrap();

        let db = StateDb::open(&gp).unwrap();
        index_repository(repo, &db).unwrap();
        let mut meta = discover_workspace_meta(repo);
        meta.preload_files = vec!["apps/web/tests/setup.ts".to_string()];

        // Hygiene files return zero affected specs and do NOT escalate to full-repo run.
        let hygiene = compute_impact_plan(
            &db,
            &meta,
            &[
                ".gitignore".to_string(),
                ".husky/pre-commit".to_string(),
                ".github/workflows/ci.yml".to_string(),
                "supabase/migrations/01.sql".to_string(),
                "README.md".to_string(),
                "txd.toml".to_string(),
            ],
        )
        .unwrap();
        assert!(!hygiene.run_all_suites);
        assert!(hygiene.affected_specs.is_empty());

        // .claude/hooks TS files index and trigger only their affected tests.
        let hooks = compute_impact_plan(&db, &meta, &[".claude/hooks/guard.ts".to_string()]).unwrap();
        assert!(!hooks.run_all_suites);
        assert_eq!(hooks.affected_specs, vec![".claude/hooks/guard.test.ts"]);

        // Global test/dependency files still trigger full suite.
        for cfg in [
            "package.json",
            "bun.lock",
            "tsconfig.json",
            "bunfig.toml",
            "apps/web/tests/setup.ts",
        ] {
            let esc = compute_impact_plan(&db, &meta, &[cfg.to_string()]).unwrap();
            assert!(esc.run_all_suites, "expected escalation for {cfg}");
        }

        let _ = fs::remove_dir_all(&root);
    }
}
