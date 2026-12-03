use crate::db::StateDb;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Indexes TypeScript source & spec files into SQLite (`import_edges`, `exported_symbols`, `spec_assertions`).
/// Runs in <15ms on typical repos without booting an external compiler.
pub fn index_repository(repo_root: &Path, db: &StateDb) -> Result<(usize, usize), String> {
    db.clear_graph()?;
    let mut ts_files = Vec::new();
    collect_ts_files(repo_root, repo_root, &mut ts_files).map_err(|e| e.to_string())?;

    let mut edge_count = 0usize;
    let mut spec_count = 0usize;

    for rel in &ts_files {
        let abs = repo_root.join(rel);
        let content = match fs::read_to_string(&abs) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");

        for spec in extract_import_specifiers(&content) {
            if spec.starts_with('.') {
                if let Some(resolved) = resolve_relative_ts_import(repo_root, rel, &spec) {
                    db.insert_import_edge(&rel_str, &resolved)?;
                    edge_count += 1;
                }
            }
        }

        if rel_str.ends_with(".spec.ts") || rel_str.ends_with(".test.ts") {
            let blocks = extract_spec_blocks(&content);
            for (title, expects) in blocks {
                db.insert_spec_assertion(&rel_str, &title, &expects)?;
                spec_count += 1;
            }
        } else {
            for (sym, sig) in extract_exports(&content) {
                db.insert_export(&rel_str, &sym, &sig)?;
            }
        }
    }

    Ok((edge_count, spec_count))
}

fn collect_ts_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if name_s.starts_with('.') || name_s == "node_modules" || name_s == "dist" || name_s == "target" {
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

fn extract_import_specifiers(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in src.lines() {
        let trimmed = line.trim();
        if !(trimmed.starts_with("import ") || trimmed.starts_with("export ") || trimmed.contains("from ")) {
            continue;
        }
        if let Some(idx) = trimmed.rfind("from ") {
            let after = trimmed[idx + 5..].trim();
            if let Some(first_quote) = after.chars().next() {
                if first_quote == '"' || first_quote == '\'' {
                    let rest = &after[1..];
                    if let Some(end) = rest.find(first_quote) {
                        out.push(rest[..end].to_string());
                    }
                }
            }
        }
    }
    out
}

fn resolve_relative_ts_import(repo_root: &Path, importer_rel: &Path, spec: &str) -> Option<String> {
    let base_dir = importer_rel.parent().unwrap_or_else(|| Path::new(""));
    let joined = normalize_rel_path(&base_dir.join(spec));

    // Handle TypeScript ESM `.js` -> `.ts` specifier mapping
    let stem = joined
        .to_string_lossy()
        .trim_end_matches(".js")
        .trim_end_matches(".ts")
        .to_string();

    for candidate in [format!("{stem}.ts"), format!("{stem}.tsx"), format!("{stem}/index.ts")] {
        if repo_root.join(&candidate).is_file() {
            return Some(candidate);
        }
    }
    None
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
            while !sig.contains('{') && !sig.ends_with(';') && i + 1 < lines.len() {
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
    let mut multiline_expect: Option<String> = None;

    for line in src.lines() {
        let t = line.trim();
        if let Some(mut acc) = multiline_expect.take() {
            acc.push(' ');
            acc.push_str(t);
            if t.ends_with(';') {
                current_expects.push(acc);
            } else {
                multiline_expect = Some(acc);
            }
            continue;
        }

        if let Some(title) = parse_it_title(t) {
            if let Some(prev) = current_title.take() {
                blocks.push((prev, std::mem::take(&mut current_expects)));
            }
            current_title = Some(title);
            continue;
        }

        if current_title.is_some() && t.starts_with("expect(") {
            if t.ends_with(';') {
                current_expects.push(t.to_string());
            } else {
                multiline_expect = Some(t.to_string());
            }
        }
    }

    if let Some(prev) = current_title.take() {
        blocks.push((prev, current_expects));
    }
    blocks
}

fn parse_it_title(line: &str) -> Option<String> {
    let rest = line.strip_prefix("it(").or_else(|| line.strip_prefix("test("))?;
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' && quote != '`' {
        return None;
    }
    let inner = &rest[1..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}
