use crate::db::{StateDb, is_test_file_path};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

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
    for top in ["apps", "packages"] {
        let base = repo_root.join(top);
        if let Ok(entries) = fs::read_dir(base) {
            for e in entries.flatten() {
                if e.path().join("bunfig.toml").is_file() {
                    if let Ok(rel) = e.path().strip_prefix(repo_root) {
                        dirs.push(rel.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
    }
    if repo_root.join("server/bunfig.toml").is_file() {
        dirs.push("server".to_string());
    }
    dirs.sort();
    dirs
}

fn infer_workspace_affects(repo_root: &Path) -> BTreeMap<String, Vec<String>> {
    let mut pkg_name_to_dir: BTreeMap<String, String> = BTreeMap::new();
    let mut pkg_deps: BTreeMap<String, Vec<String>> = BTreeMap::new();

    let mut candidate_dirs = Vec::new();
    for group in ["packages", "apps"] {
        if let Ok(entries) = fs::read_dir(repo_root.join(group)) {
            for e in entries.flatten() {
                if e.path().is_dir() {
                    if let Ok(rel) = e.path().strip_prefix(repo_root) {
                        candidate_dirs.push(rel.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
    }
    if repo_root.join("server/package.json").is_file() {
        candidate_dirs.push("server".to_string());
    }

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

/// Indexes all TypeScript/TSX source & test files (`*.spec.ts`, `*.test.ts`, `*.test.tsx`, `*.isolated.ts`),
/// resolving relative paths, `tsconfig.json` `paths` aliases (`~/*`), workspace `package.json` `exports`
/// (`@sovereign-decks/*`), dynamic `import()`, and `mock.module()`.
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
    let spec_re = Regex::new(
        r#"(?m)(?:\bfrom\s*|\bimport\s*\(\s*|\brequire\s*\(\s*|\bmock\.module\s*\(\s*|^\s*import\s+)['"]([^'"]+)['"]"#,
    )
    .unwrap();

    let mut edge_count = 0usize;
    let mut spec_count = 0usize;

    for rel in &ts_files {
        let abs = repo_root.join(rel);
        let content = match fs::read_to_string(&abs) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");

        for cap in spec_re.captures_iter(&content) {
            let spec = &cap[1];
            if let Some(resolved) =
                resolve_specifier(&rel_str, spec, &file_set, &alias_rules, &pkg_exports)
            {
                if resolved != rel_str {
                    db.insert_import_edge(&rel_str, &resolved)?;
                    edge_count += 1;
                }
            }
        }

        if is_test_file_path(&rel_str) {
            let blocks = extract_spec_blocks(&content);
            if blocks.is_empty() {
                // Ensure every test/isolated file is registered in `all_indexed_specs` even if helper-driven
                db.insert_spec_assertion(&rel_str, "(suite)", &[])?;
                spec_count += 1;
            } else {
                for (title, expects) in blocks {
                    db.insert_spec_assertion(&rel_str, &title, &expects)?;
                    spec_count += 1;
                }
            }
        } else {
            for (sym, sig) in extract_exports(&content) {
                db.insert_export(&rel_str, &sym, &sig)?;
            }
        }
    }

    Ok((edge_count, spec_count))
}

#[derive(Debug, Clone)]
pub struct ImpactPlan {
    pub run_all_suites: bool,
    pub affected_sources: Vec<String>,
    pub affected_specs: Vec<String>,
}

/// Computes exact affected sources + test suites for a set of modified/deleted paths,
/// handling code imports, deleted importers, non-code package assets (CSS/fonts/fixtures),
/// and shared root/preload configs (`run_all_suites = true`).
pub fn compute_impact_plan(
    db: &StateDb,
    meta: &WorkspaceTestMeta,
    touched_paths: &[String],
) -> Result<ImpactPlan, String> {
    let mut run_all = false;
    let mut code_seeds = Vec::new();
    let mut non_code_packages = BTreeSet::new();

    for file in touched_paths {
        if file.ends_with(".md") {
            continue;
        }
        let is_shared_cfg = file == "scripts/run-tests.ts"
            || meta.preload_files.contains(file)
            || is_config_filename(file);

        if is_shared_cfg {
            run_all = true;
            break;
        }

        let matched_pkg = meta
            .package_affects
            .keys()
            .find(|pkg| file.starts_with(&format!("{pkg}/")))
            .cloned();

        if !meta.package_affects.is_empty() && matched_pkg.is_none() {
            // File outside known packages in a multi-package workspace (e.g. root lockfile/migrations/hooks)
            if !file.starts_with("src/") && !file.starts_with("tests/") {
                run_all = true;
                break;
            }
        }

        if file.ends_with(".ts") || file.ends_with(".tsx") {
            code_seeds.push(file.clone());
        } else if let Some(pkg) = matched_pkg {
            if let Some(affected_pkgs) = meta.package_affects.get(&pkg) {
                for ap in affected_pkgs {
                    non_code_packages.insert(ap.clone());
                }
            }
        }
    }

    if run_all {
        let all_specs = db.all_indexed_specs()?;
        return Ok(ImpactPlan {
            run_all_suites: true,
            affected_sources: code_seeds,
            affected_specs: all_specs,
        });
    }

    let (affected_sources, mut specs_vec) = db.transitive_dependents(&code_seeds)?;
    let mut spec_set: BTreeSet<String> = specs_vec.drain(..).collect();

    if !non_code_packages.is_empty() {
        for sp in db.all_indexed_specs()? {
            if non_code_packages
                .iter()
                .any(|pkg| sp.starts_with(&format!("{pkg}/")))
            {
                spec_set.insert(sp);
            }
        }
    }

    Ok(ImpactPlan {
        run_all_suites: false,
        affected_sources,
        affected_specs: spec_set.into_iter().collect(),
    })
}

fn is_config_filename(path: &str) -> bool {
    let base = Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    base == "package.json"
        || base == "bunfig.toml"
        || (base.starts_with("tsconfig") && base.ends_with(".json"))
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
        } else if name_s.ends_with(".ts") || name_s.ends_with(".tsx") {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_path_buf());
            }
        }
    }
    Ok(())
}

fn load_tsconfig_aliases(repo_root: &Path) -> Vec<PathAliasRule> {
    let mut tsconfig_paths = vec![repo_root.join("tsconfig.json")];
    for group in ["apps", "packages"] {
        if let Ok(entries) = fs::read_dir(repo_root.join(group)) {
            for e in entries.flatten() {
                let p = e.path().join("tsconfig.json");
                if p.is_file() {
                    tsconfig_paths.push(p);
                }
            }
        }
    }
    if repo_root.join("server/tsconfig.json").is_file() {
        tsconfig_paths.push(repo_root.join("server/tsconfig.json"));
    }

    let mut rules = Vec::new();
    for cfg_path in tsconfig_paths {
        if !cfg_path.is_file() {
            continue;
        }
        let cfg_dir = cfg_path.parent().unwrap_or(repo_root);
        let scope_rel = cfg_dir
            .strip_prefix(repo_root)
            .ok()
            .map(|p| {
                let s = p.to_string_lossy().replace('\\', "/");
                if s.is_empty() { s } else { format!("{s}/") }
            })
            .unwrap_or_default();

        if let Ok(raw) = fs::read_to_string(&cfg_path) {
            let clean = strip_jsonc(&raw);
            if let Ok(val) = serde_json::from_str::<Value>(&clean) {
                let base_url = val["compilerOptions"]["baseUrl"].as_str().unwrap_or(".");
                let base_dir = cfg_dir.join(base_url);
                if let Some(paths_obj) = val["compilerOptions"]["paths"].as_object() {
                    for (alias_pat, targets_val) in paths_obj {
                        let first_target = targets_val
                            .as_array()
                            .and_then(|a| a.first())
                            .and_then(|v| v.as_str());
                        if let Some(t_pat) = first_target {
                            if let Some(alias_pref) = alias_pat.strip_suffix('*') {
                                let t_pref = t_pat.trim_end_matches('*');
                                let joined = normalize_rel_path(
                                    &base_dir
                                        .strip_prefix(repo_root)
                                        .unwrap_or_else(|_| Path::new(""))
                                        .join(t_pref),
                                );
                                let mut target_prefix = joined.to_string_lossy().replace('\\', "/");
                                if t_pref.ends_with('/') && !target_prefix.ends_with('/') {
                                    target_prefix.push('/');
                                }
                                rules.push(PathAliasRule {
                                    scope_prefix: scope_rel.clone(),
                                    alias_prefix: alias_pref.to_string(),
                                    alias_exact: None,
                                    target_prefix,
                                });
                            } else {
                                let joined = normalize_rel_path(
                                    &base_dir
                                        .strip_prefix(repo_root)
                                        .unwrap_or_else(|_| Path::new(""))
                                        .join(t_pat),
                                );
                                rules.push(PathAliasRule {
                                    scope_prefix: scope_rel.clone(),
                                    alias_prefix: String::new(),
                                    alias_exact: Some(alias_pat.clone()),
                                    target_prefix: joined.to_string_lossy().replace('\\', "/"),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // Prefer deeper workspace-specific scopes (e.g. `apps/web/`) before root aliases
    rules.sort_by(|a, b| b.scope_prefix.len().cmp(&a.scope_prefix.len()));
    rules
}

/// Maps package name (e.g. `@sovereign-decks/card-core`) -> `(pkg_rel_dir, subpath_map)`
fn load_workspace_package_exports(
    repo_root: &Path,
) -> BTreeMap<String, (String, BTreeMap<String, String>)> {
    let mut out = BTreeMap::new();
    for group in ["packages", "apps"] {
        if let Ok(entries) = fs::read_dir(repo_root.join(group)) {
            for e in entries.flatten() {
                let manifest = e.path().join("package.json");
                if !manifest.is_file() {
                    continue;
                }
                let pkg_dir = match e.path().strip_prefix(repo_root) {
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
        }
    }
    out
}

fn resolve_specifier(
    from_file: &str,
    specifier: &str,
    files: &BTreeSet<String>,
    alias_rules: &[PathAliasRule],
    pkg_exports: &BTreeMap<String, (String, BTreeMap<String, String>)>,
) -> Option<String> {
    let mut base_candidate: Option<String> = None;

    if specifier.starts_with("./") || specifier.starts_with("../") {
        let parent = Path::new(from_file).parent().unwrap_or_else(|| Path::new(""));
        let norm = normalize_rel_path(&parent.join(specifier));
        base_candidate = Some(norm.to_string_lossy().replace('\\', "/"));
    } else {
        // 1. Check tsconfig.json `paths` aliases scoped to `from_file`
        for rule in alias_rules {
            if !rule.scope_prefix.is_empty() && !from_file.starts_with(&rule.scope_prefix) {
                continue;
            }
            if let Some(exact) = &rule.alias_exact {
                if specifier == exact {
                    base_candidate = Some(rule.target_prefix.clone());
                    break;
                }
            } else if let Some(rest) = specifier.strip_prefix(&rule.alias_prefix) {
                base_candidate = Some(format!("{}{rest}", rule.target_prefix));
                break;
            }
        }

        // 2. Check workspace `package.json` exports (e.g. `@sovereign-decks/ui/config`)
        if base_candidate.is_none() {
            for (pkg_name, (pkg_dir, exp_map)) in pkg_exports {
                if specifier == pkg_name {
                    let mapped = exp_map
                        .get(".")
                        .cloned()
                        .unwrap_or_else(|| "src/index.ts".to_string());
                    let joined = normalize_rel_path(&Path::new(pkg_dir).join(mapped));
                    base_candidate = Some(joined.to_string_lossy().replace('\\', "/"));
                    break;
                } else if let Some(sub) = specifier.strip_prefix(&format!("{pkg_name}/")) {
                    let key = format!("./{sub}");
                    let mapped = exp_map
                        .get(&key)
                        .cloned()
                        .unwrap_or_else(|| format!("src/{sub}"));
                    let joined = normalize_rel_path(&Path::new(pkg_dir).join(mapped));
                    base_candidate = Some(joined.to_string_lossy().replace('\\', "/"));
                    break;
                }
            }
        }
    }

    let base = base_candidate?;
    let stem = base
        .trim_end_matches(".js")
        .trim_end_matches(".jsx")
        .trim_end_matches(".ts")
        .trim_end_matches(".tsx");

    for cand in [
        base.clone(),
        format!("{stem}.ts"),
        format!("{stem}.tsx"),
        format!("{stem}/index.ts"),
        format!("{stem}/index.tsx"),
    ] {
        if files.contains(&cand) {
            return Some(cand);
        }
    }
    None
}

fn strip_jsonc(raw: &str) -> String {
    // Strip // line comments (outside quotes) and trailing commas before } or ]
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
