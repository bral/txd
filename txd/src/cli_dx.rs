use crate::config::RepoConfig;
use crate::daemon::{
    DaemonRequest, runner_backend_label, send_request, slots_root_for_repo, sock_path_for_repo,
};
use crate::git_tree::GitPaths;
use crate::spec_index::{RunnerKind, detect_test_runner_kind, discover_workspace_packages};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug, Default, Clone)]
pub struct InitOptions {
    pub mcp: bool,
    pub cursor: bool,
    pub claude: bool,
    pub codex: bool,
    pub antigravity: bool,
    pub hooks: bool,
    pub write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub id: String,
    pub label: String,
    pub status: String, // "ok" | "warn" | "fail"
    pub summary: String,
    pub details: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub repo_root: String,
    pub checks: Vec<DoctorCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexWriteOutcome {
    Added,
    AlreadyPresent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookWriteOutcome {
    AlreadyWired(PathBuf),
    InjectedHusky(PathBuf),
    CreatedGitHook(PathBuf),
    SkippedExisting(PathBuf),
}

// ============================================================================
// `txd init` Extensions (--mcp, --cursor, --claude, --codex, --antigravity, --hooks, --write)
// ============================================================================

pub fn run_init_extensions(
    git_paths: &GitPaths,
    exe: &Path,
    opts: &InitOptions,
) -> Result<(), String> {
    run_init_extensions_with_home(git_paths, exe, opts, &home_dir())
}

pub fn run_init_extensions_with_home(
    git_paths: &GitPaths,
    exe: &Path,
    opts: &InitOptions,
    home: &Path,
) -> Result<(), String> {
    if opts.mcp || opts.claude {
        let mcp_path = git_paths.worktree_root.join(".mcp.json");
        merge_mcp_json(&mcp_path, exe)?;
        println!("✔ MCP config    : {}", mcp_path.display());
    }

    if opts.cursor {
        let cursor_path = git_paths.worktree_root.join(".cursor/mcp.json");
        merge_mcp_json(&cursor_path, exe)?;
        println!("✔ Cursor MCP    : {}", cursor_path.display());
    }

    if opts.antigravity {
        let agy_path = home.join(".gemini/config/mcp_config.json");
        merge_mcp_json(&agy_path, exe)?;
        println!("✔ Antigravity   : {}", agy_path.display());
    }

    if opts.claude {
        let guide_path = write_claude_agent_instructions(git_paths)?;
        println!("✔ Claude guide  : {} (stealth, untracked)", guide_path.display());
        println!("  Claude CLI    : claude mcp add txd -- {} mcp", exe.display());
    }

    if opts.codex {
        let snippet = codex_toml_snippet(exe);
        println!("\nCodex MCP config (~/.codex/config.toml):");
        println!("{snippet}");
        if opts.write {
            let codex_path = home.join(".codex/config.toml");
            match upsert_codex_config(&codex_path, exe)? {
                CodexWriteOutcome::Added => {
                    println!("✔ Appended [mcp_servers.txd] to {}", codex_path.display());
                }
                CodexWriteOutcome::AlreadyPresent => {
                    println!("✔ [mcp_servers.txd] already present in {}", codex_path.display());
                }
            }
        }
    }

    if opts.hooks {
        inspect_and_print_hooks(git_paths);
        if opts.write {
            match wire_hooks(git_paths)? {
                HookWriteOutcome::AlreadyWired(p) => {
                    println!("✔ Hook already wired: {}", p.display());
                }
                HookWriteOutcome::InjectedHusky(p) => {
                    println!("✔ Injected # txd:stage-guard into {}", p.display());
                }
                HookWriteOutcome::CreatedGitHook(p) => {
                    println!("✔ Created executable # txd:stage-guard hook at {}", p.display());
                }
                HookWriteOutcome::SkippedExisting(p) => {
                    println!(
                        "⚠ Left existing custom hook untouched: {} (paste snippet above manually)",
                        p.display()
                    );
                }
            }
        }
    }

    Ok(())
}

/// Non-destructively reads or creates a JSON MCP config file, preserving every unrelated
/// top-level key and existing server entry while setting `mcpServers.txd`.
pub fn merge_mcp_json(path: &Path, exe: &Path) -> Result<(), String> {
    let mut root: Value = if path.exists() {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw)
                .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?
        }
    } else {
        json!({})
    };

    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} must contain a top-level JSON object", path.display()))?;

    let servers_val = root_obj
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers_obj = servers_val.as_object_mut().ok_or_else(|| {
        format!(
            "`mcpServers` in {} must be a JSON object",
            path.display()
        )
    })?;

    servers_obj.insert(
        "txd".to_string(),
        json!({
            "command": exe.to_string_lossy(),
            "args": ["mcp"]
        }),
    );

    let pretty = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    atomic_write_text(path, &format!("{pretty}\n"))
}

pub fn write_claude_agent_instructions(git_paths: &GitPaths) -> Result<PathBuf, String> {
    let guide_path = git_paths.txd_info_dir().join("AGENT_INSTRUCTIONS.md");
    let content = r#"# txd Agent Workflow

Use the `txd` MCP tools instead of manual `cat`/`rg`/`tsc`/`vitest`/`bun test` loops:

1. **`tx_prepare`**: Call BEFORE editing target files.
   - Pass repo-relative `paths`.
   - Returns current file contents, transitive importers, exported symbols, affected test assertions, active agent symbol locks, and matching `.claude/invariants.yaml` rules + required docs in one fast call.

2. **`tx_apply`**: Apply edits atomically inside an isolated APFS Copy-on-Write slot.
   - Prefer compact `{ old, new }` hunk `patches` over full-file `content` rewrites; also supports `delete: true` and `from`/`to` renames.
   - Runs invariant pre-checks, formatting/lint (`biome check --write`, scoped `eslint`), warm multi-`tsconfig` `tsserver`, and affected tests before promoting to the live worktree.
   - Set `dry_run: true` to validate a candidate edit without mutating the live working tree.
   - Read `formatted_files` from the response before sending follow-up hunk patches to the same file.

3. **`tx_verify`**: Verify uncommitted working-tree edits after any manual/direct disk changes.
   - Runs the full verification pipeline inside a CoW slot and mints stage-scoped `TreeSHA` receipts so git commit/push hooks skip already-proven stages while keeping security gates (`gitleaks`, `squawk`, branch guards) active.

4. **`tx_status`**: Inspect daemon health (PID, uptime, active test runner, CoW slots) and cumulative saved-time ROI metrics.
"#;
    atomic_write_text(&guide_path, content)?;
    Ok(guide_path)
}

pub fn codex_toml_snippet(exe: &Path) -> String {
    let escaped = exe
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "[mcp_servers.txd]\ncommand = \"{escaped}\"\nargs = [\"mcp\"]\n"
    )
}

pub fn upsert_codex_config(codex_path: &Path, exe: &Path) -> Result<CodexWriteOutcome, String> {
    let existing = if codex_path.exists() {
        fs::read_to_string(codex_path)
            .map_err(|e| format!("failed to read {}: {e}", codex_path.display()))?
    } else {
        String::new()
    };

    let has_section = existing.lines().any(|line| {
        let t = line.trim();
        t == "[mcp_servers.txd]"
            || t == "[mcp_servers.\"txd\"]"
            || t == "[mcp_servers.'txd']"
    });
    if has_section {
        return Ok(CodexWriteOutcome::AlreadyPresent);
    }

    let snippet = codex_toml_snippet(exe);
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    if !updated.trim().is_empty() {
        updated.push('\n');
    }
    updated.push_str(&snippet);

    atomic_write_text(codex_path, &updated)?;
    Ok(CodexWriteOutcome::Added)
}

const TXD_STAGE_GUARD_HELPER: &str = r#"# txd:stage-guard
# Always call txd_stage_verified in the parent shell: if ! txd_stage_verified "<stage>"; then ( ... ) & fi
TXD_BIN="${TXD_BIN:-$(command -v txd 2>/dev/null || true)}"
[ -z "$TXD_BIN" ] && [ -x "$HOME/.local/bin/txd" ] && TXD_BIN="$HOME/.local/bin/txd"
STAGED_TREE_SHA="$(git write-tree 2>/dev/null || true)"
TXD_AUTO_VERIFIED="${TXD_SKIP_AUTO_VERIFY:-0}"
txd_stage_verified() {
  if [ -n "${TXD_TREE_SHA:-}" ] && [ "$TXD_TREE_SHA" = "$STAGED_TREE_SHA" ]; then
    case ",${TXD_VERIFIED_STAGES:-}," in *",$1,"*) return 0 ;; esac
  fi
  [ -n "$TXD_BIN" ] && [ -n "$STAGED_TREE_SHA" ] || return 1
  "$TXD_BIN" check-receipt "$STAGED_TREE_SHA" --stage "$1" >/dev/null 2>&1 && return 0
  if [ "$TXD_AUTO_VERIFIED" = "0" ]; then
    TXD_AUTO_VERIFIED=1
    "$TXD_BIN" verify --staged || exit $?
    "$TXD_BIN" check-receipt "$STAGED_TREE_SHA" --stage "$1" >/dev/null 2>&1 && return 0
  fi
  return 1
}"#;

fn hook_is_wired(content: &str) -> bool {
    content.contains("# txd:stage-guard")
        || content.contains("txd_stage_verified")
        || content.contains("TXD_VERIFIED_STAGES")
        || content.contains("check-receipt")
}

fn inspect_and_print_hooks(git_paths: &GitPaths) {
    let (hooks_path, candidates) = resolve_active_hook_candidates(git_paths);

    println!("\nHook inspection:");
    if let Some(hp) = hooks_path {
        println!("  core.hooksPath = {hp}");
    }
    for (label, path) in &candidates {
        if path.is_file() {
            let wired = fs::read_to_string(path)
                .map(|c| hook_is_wired(&c))
                .unwrap_or(false);
            if wired {
                println!("  ✔ {label} (exists, txd receipt wired)");
            } else {
                println!("  ⚠ {label} (exists, not yet wired for txd receipts)");
            }
        } else {
            println!("  · {label} (not present)");
        }
    }

    println!("\nStage-scoped hook helper (keep gitleaks/squawk/branch guards ABOVE these checks):");
    println!("{TXD_STAGE_GUARD_HELPER}");
    println!(
        r#"
if ! txd_stage_verified "biome-check"; then
  npx @biomejs/biome check --no-errors-on-unmatched .
fi
if ! txd_stage_verified "typecheck"; then
  npx tsc --noEmit
fi
if ! txd_stage_verified "tests:affected"; then
  npm test
fi"#
    );
}

pub fn wire_hooks(git_paths: &GitPaths) -> Result<HookWriteOutcome, String> {
    let husky_dir = git_paths.worktree_root.join(".husky");
    let husky_pre_commit = husky_dir.join("pre-commit");
    let git_pre_commit = git_paths.common_dir.join("hooks/pre-commit");

    if husky_pre_commit.is_file() {
        let content = fs::read_to_string(&husky_pre_commit)
            .map_err(|e| format!("failed to read {}: {e}", husky_pre_commit.display()))?;
        if content.contains("# txd:stage-guard") && content.contains("verify --staged") {
            return Ok(HookWriteOutcome::AlreadyWired(husky_pre_commit));
        }
        let cleaned = strip_existing_stage_guard_helper(&content);
        let updated = inject_txd_stage_guard(&cleaned);
        atomic_write_text(&husky_pre_commit, &updated)?;
        let _ = fs::set_permissions(&husky_pre_commit, fs::Permissions::from_mode(0o755));
        return Ok(HookWriteOutcome::InjectedHusky(husky_pre_commit));
    }

    if !husky_dir.exists() && !git_pre_commit.exists() {
        let generated = generate_default_pre_commit(&git_paths.worktree_root);
        atomic_write_text(&git_pre_commit, &generated)?;
        fs::set_permissions(&git_pre_commit, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {e}", git_pre_commit.display()))?;
        return Ok(HookWriteOutcome::CreatedGitHook(git_pre_commit));
    }

    if git_pre_commit.is_file() {
        let content = fs::read_to_string(&git_pre_commit).unwrap_or_default();
        if content.contains("# txd:stage-guard") {
            return Ok(HookWriteOutcome::AlreadyWired(git_pre_commit));
        }
        return Ok(HookWriteOutcome::SkippedExisting(git_pre_commit));
    }

    Ok(HookWriteOutcome::SkippedExisting(husky_dir))
}

/// Injects `TXD_STAGE_GUARD_HELPER` and wraps matching top-level single-line lint, typecheck,
/// and test invocations while leaving security/migration/branch guards untouched.
pub fn inject_txd_stage_guard(content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let mut insert_idx = 0usize;

    // Keep shebang, initial `set -e` / `set -eu`, and husky bootstrap lines above the helper.
    while insert_idx < lines.len() {
        let t = lines[insert_idx].trim();
        let is_header = (insert_idx == 0 && t.starts_with("#!"))
            || t == "set -e"
            || t == "set -eu"
            || t == "set -euo pipefail"
            || t.contains("/_/husky.sh")
            || (insert_idx > 0 && t.is_empty());
        if is_header {
            insert_idx += 1;
        } else {
            break;
        }
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 16);
    for line in &lines[..insert_idx] {
        out.push((*line).to_string());
    }
    if !out.is_empty() && !out.last().is_some_and(|l| l.trim().is_empty()) {
        out.push(String::new());
    }
    out.push(TXD_STAGE_GUARD_HELPER.to_string());
    out.push(String::new());

    let mut block_depth: usize = 0;
    let mut in_continuation = false;
    let body = &lines[insert_idx..];
    let mut idx = 0usize;

    while idx < body.len() {
        let raw = body[idx];
        let trimmed = raw.trim();

        if in_continuation {
            out.push(raw.to_string());
            in_continuation = trimmed.ends_with('\\');
            idx += 1;
            continue;
        }

        let starts_continuation = trimmed.ends_with('\\');

        // Decrement depth before inspecting closing keywords so nested blocks stay untouched.
        if is_block_closer(trimmed) {
            block_depth = block_depth.saturating_sub(1);
            out.push(raw.to_string());
            in_continuation = starts_continuation;
            idx += 1;
            continue;
        }

        let opens_block = is_block_opener(trimmed);

        // Rewrite simple single-stage `if [ -n "$STAGED_..." ]; then <linter/test> fi` blocks
        if block_depth == 0 && opens_block && !starts_continuation {
            if let Some((stage, end_idx)) = single_stage_if_block(body, idx) {
                let indent: String = raw.chars().take_while(|c| c.is_whitespace()).collect();
                let cond = trimmed.strip_suffix("; then").unwrap().trim_end();
                out.push(format!("{indent}{cond} && ! txd_stage_verified \"{stage}\"; then"));
                for inner in &body[idx + 1..=end_idx] {
                    out.push((*inner).to_string());
                }
                idx = end_idx + 1;
                continue;
            }
            // Wrap background `( <linter/test> ) ... &` subshells in the parent shell so
            // TXD_AUTO_VERIFIED updates persist across stages on a single commit.
            if let Some((stage, end_idx)) = single_stage_subshell_block(body, idx) {
                let indent: String = raw.chars().take_while(|c| c.is_whitespace()).collect();
                out.push(format!("{indent}if ! txd_stage_verified \"{stage}\"; then"));
                for inner in &body[idx..=end_idx] {
                    out.push(format!("  {inner}"));
                }
                out.push(format!("{indent}fi"));
                idx = end_idx + 1;
                continue;
            }
        }

        if block_depth == 0 && !opens_block && !starts_continuation {
            if let Some(stage) = classify_hook_command(trimmed) {
                let indent: String = raw.chars().take_while(|c| c.is_whitespace()).collect();
                out.push(format!("{indent}if ! txd_stage_verified \"{stage}\"; then"));
                out.push(format!("{indent}  {trimmed}"));
                out.push(format!("{indent}fi"));
                idx += 1;
                continue;
            }
        }

        out.push(raw.to_string());
        if opens_block && !is_inline_closed_block(trimmed) {
            block_depth += 1;
        }
        in_continuation = starts_continuation;
        idx += 1;
    }

    let mut joined = out.join("\n");
    joined.push('\n');
    joined
}

fn strip_existing_stage_guard_helper(content: &str) -> String {
    if !content.contains("# txd:stage-guard") {
        return content.to_string();
    }
    let mut out = Vec::new();
    let mut skipping = false;
    let mut skip_blank_after = false;
    for line in content.lines() {
        let t = line.trim();
        if t == "# txd:stage-guard" {
            skipping = true;
            continue;
        }
        if skipping {
            if t == "}" {
                skipping = false;
                skip_blank_after = true;
            }
            continue;
        }
        if skip_blank_after {
            skip_blank_after = false;
            if t.is_empty() {
                continue;
            }
        }
        out.push(line);
    }
    out.join("\n")
}

fn is_subshell_opener(trimmed: &str) -> bool {
    trimmed == "(" || trimmed.starts_with("( ")
}

fn is_subshell_closer(trimmed: &str) -> bool {
    trimmed == ")"
        || trimmed.starts_with(") ")
        || trimmed.starts_with(")>")
        || trimmed.starts_with(")&")
}

fn is_pid_capture(trimmed: &str) -> bool {
    trimmed.starts_with("PID_") && trimmed.ends_with("=$!")
}

fn single_stage_if_block(lines: &[&str], start: usize) -> Option<(&'static str, usize)> {
    let head = lines[start].trim();
    if !head.starts_with("if ")
        || !head.ends_with("; then")
        || head.contains("txd_stage_verified")
        || is_protected_hook_line(&head.to_ascii_lowercase())
    {
        return None;
    }
    let mut stage: Option<&'static str> = None;
    let mut in_subshell = false;
    for (offset, raw) in lines[start + 1..].iter().enumerate() {
        let end_idx = start + 1 + offset;
        let t = raw.trim();
        if t == "fi" {
            if in_subshell {
                return None;
            }
            return stage.map(|s| (s, end_idx));
        }
        if t.is_empty()
            || t.starts_with('#')
            || t.starts_with("echo ")
            || t.starts_with("printf ")
            || is_pid_capture(t)
        {
            continue;
        }
        if is_subshell_opener(t) && !in_subshell {
            in_subshell = true;
            continue;
        }
        if is_subshell_closer(t) && in_subshell {
            in_subshell = false;
            continue;
        }
        if is_block_opener(t)
            || is_block_closer(t)
            || t.starts_with("elif ")
            || t.starts_with("else")
            || t.ends_with('\\')
        {
            return None;
        }
        let s = classify_hook_command(t)?;
        if stage.is_some_and(|prev| prev != s) {
            return None;
        }
        stage = Some(s);
    }
    None
}

fn single_stage_subshell_block(lines: &[&str], start: usize) -> Option<(&'static str, usize)> {
    let head = lines[start].trim();
    if !is_subshell_opener(head) {
        return None;
    }
    let mut stage: Option<&'static str> = None;
    for (offset, raw) in lines[start + 1..].iter().enumerate() {
        let cur_idx = start + 1 + offset;
        let t = raw.trim();
        if is_subshell_closer(t) {
            let s = stage?;
            let final_idx = if lines.get(cur_idx + 1).is_some_and(|n| is_pid_capture(n.trim())) {
                cur_idx + 1
            } else {
                cur_idx
            };
            return Some((s, final_idx));
        }
        if t.is_empty() || t.starts_with('#') || t.starts_with("echo ") || t.starts_with("printf ") {
            continue;
        }
        if is_block_opener(t) || is_block_closer(t) || t.ends_with('\\') {
            return None;
        }
        let s = classify_hook_command(t)?;
        if stage.is_some_and(|prev| prev != s) {
            return None;
        }
        stage = Some(s);
    }
    None
}

fn is_block_opener(trimmed: &str) -> bool {
    trimmed.starts_with("if ")
        || trimmed.starts_with("for ")
        || trimmed.starts_with("while ")
        || trimmed.starts_with("until ")
        || trimmed.starts_with("case ")
        || is_subshell_opener(trimmed)
        || trimmed.ends_with("() {")
        || trimmed.ends_with("(){")
}

fn is_inline_closed_block(trimmed: &str) -> bool {
    trimmed.ends_with("; fi")
        || trimmed.ends_with("; done")
        || trimmed.ends_with("; esac")
        || trimmed.ends_with("; }")
}

fn is_block_closer(trimmed: &str) -> bool {
    trimmed == "fi"
        || trimmed == "done"
        || trimmed == "esac"
        || trimmed == "}"
        || is_subshell_closer(trimmed)
}

fn is_protected_hook_line(lower: &str) -> bool {
    const PROTECTED_TOKENS: &[&str] = &[
        "gitleaks",
        "squawk",
        "branch",
        "secret",
        "trufflehog",
        "test:db",
        "test:e2e",
        "review-hook",
        "invariant",
        "migrate",
        "audit",
        "has_stage",
        "txd_stage_verified",
    ];
    PROTECTED_TOKENS.iter().any(|tok| lower.contains(tok))
}

fn classify_hook_command(trimmed: &str) -> Option<&'static str> {
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    // Skip control flow, variable assignments, and compound multi-command chains.
    if trimmed.starts_with("elif ")
        || trimmed.starts_with("else")
        || trimmed.starts_with("export ")
        || trimmed.contains("&&")
        || trimmed.contains("||")
        || trimmed.contains(';')
    {
        return None;
    }
    if let Some(first_tok) = trimmed.split_whitespace().next() {
        if first_tok.contains('=') && !first_tok.starts_with('-') {
            return None;
        }
    }

    let lower = trimmed.to_ascii_lowercase();
    // Never wrap security, secret scanning, migration linting, branch protection, DB, or review gates.
    if is_protected_hook_line(&lower) {
        return None;
    }

    if lower.contains("biome check") || lower.contains("@biomejs/biome") {
        return Some("biome-check");
    }
    if has_word_token(&lower, "eslint") || lower.contains("run_eslint") {
        return Some("eslint");
    }
    if lower.contains("typecheck")
        || lower.contains("tsc --noemit")
        || has_word_token(&lower, "tsc")
    {
        return Some("typecheck");
    }
    if has_word_token(&lower, "vitest")
        || lower.contains("bun test")
        || lower.contains("run-tests.ts")
        || has_word_token(&lower, "jest")
    {
        return Some("tests:affected");
    }
    None
}

fn has_word_token(haystack: &str, needle: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .any(|tok| tok == needle)
}

fn generate_default_pre_commit(repo_root: &Path) -> String {
    let mut lines = vec![
        "#!/bin/sh".to_string(),
        "set -e".to_string(),
        String::new(),
        TXD_STAGE_GUARD_HELPER.to_string(),
        String::new(),
    ];

    let mut added_any = false;
    if repo_root.join("biome.json").is_file() || repo_root.join("biome.jsonc").is_file() {
        lines.push("if ! txd_stage_verified \"biome-check\"; then".to_string());
        lines.push("  npx @biomejs/biome check --no-errors-on-unmatched .".to_string());
        lines.push("fi".to_string());
        lines.push(String::new());
        added_any = true;
    }

    if has_any_file(
        repo_root,
        &[
            "eslint.config.js",
            "eslint.config.mjs",
            "eslint.config.cjs",
            "eslint.config.ts",
            ".eslintrc.js",
            ".eslintrc.json",
        ],
    ) {
        lines.push("if ! txd_stage_verified \"eslint\"; then".to_string());
        lines.push("  npx eslint .".to_string());
        lines.push("fi".to_string());
        lines.push(String::new());
        added_any = true;
    }

    if repo_root.join("tsconfig.json").is_file() {
        lines.push("if ! txd_stage_verified \"typecheck\"; then".to_string());
        lines.push("  npx tsc --noEmit".to_string());
        lines.push("fi".to_string());
        lines.push(String::new());
        added_any = true;
    }

    if repo_root.join("scripts/run-tests.ts").is_file() {
        lines.push("if ! txd_stage_verified \"tests:affected\"; then".to_string());
        lines.push("  bun scripts/run-tests.ts --changed".to_string());
        lines.push("fi".to_string());
        lines.push(String::new());
        added_any = true;
    } else if has_any_file(
        repo_root,
        &[
            "vitest.config.ts",
            "vitest.config.mts",
            "vitest.config.js",
            "vitest.config.mjs",
        ],
    ) {
        lines.push("if ! txd_stage_verified \"tests:affected\"; then".to_string());
        lines.push("  npx vitest run".to_string());
        lines.push("fi".to_string());
        lines.push(String::new());
        added_any = true;
    } else if repo_root.join("bunfig.toml").is_file() {
        lines.push("if ! txd_stage_verified \"tests:affected\"; then".to_string());
        lines.push("  bun test".to_string());
        lines.push("fi".to_string());
        lines.push(String::new());
        added_any = true;
    }

    if !added_any {
        lines.push("# Add repo checks guarded by txd_stage_verified \"biome-check\" / \"typecheck\" / \"tests:affected\".".to_string());
    }

    let mut out = lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

// ============================================================================
// `txd doctor`
// ============================================================================

pub fn run_doctor(git_paths: &GitPaths) -> DoctorReport {
    run_doctor_with_home(git_paths, &home_dir())
}

pub fn run_doctor_with_home(git_paths: &GitPaths, home: &Path) -> DoctorReport {
    let checks = vec![
        check_platform_cow(&git_paths.worktree_root),
        check_slot_volume(&git_paths.worktree_root, home),
        check_git_worktree(git_paths),
        check_typescript_and_node(&git_paths.worktree_root),
        check_linters_formatters(&git_paths.worktree_root),
        check_test_runner(git_paths),
        check_mcp_and_hooks(git_paths, home),
    ];

    let ok = !checks.iter().any(|c| c.status == "fail");
    DoctorReport {
        ok,
        repo_root: git_paths.worktree_root.display().to_string(),
        checks,
    }
}

pub fn print_doctor_human(report: &DoctorReport) {
    println!("txd doctor — {}", report.repo_root);
    for c in &report.checks {
        let icon = match c.status.as_str() {
            "ok" => "✔",
            "warn" => "⚠",
            _ => "✖",
        };
        println!("  {icon} {:<22} {}", c.label, c.summary);
        for d in &c.details {
            println!("      · {d}");
        }
        if let Some(hint) = &c.hint {
            println!("      → {hint}");
        }
    }
}

fn check_platform_cow(worktree_root: &Path) -> DoctorCheck {
    let arch = std::env::consts::ARCH;

    #[cfg(target_os = "macos")]
    {
        match macos_fs_type(worktree_root) {
            Some(fs_name) if fs_name.eq_ignore_ascii_case("apfs") => DoctorCheck {
                id: "platform_cow".to_string(),
                label: "Platform & CoW".to_string(),
                status: "ok".to_string(),
                summary: format!("macOS ({arch}) APFS — clonefile(2) kernel CoW supported"),
                details: vec![format!("filesystem: {fs_name}")],
                hint: None,
            },
            Some(fs_name) => DoctorCheck {
                id: "platform_cow".to_string(),
                label: "Platform & CoW".to_string(),
                status: "warn".to_string(),
                summary: format!("macOS ({arch}) on {fs_name} — clonefile(2) requires APFS"),
                details: vec![format!("filesystem: {fs_name}")],
                hint: Some("Move this repository to an APFS volume for ~14ms kernel CoW slots".to_string()),
            },
            None => DoctorCheck {
                id: "platform_cow".to_string(),
                label: "Platform & CoW".to_string(),
                status: "warn".to_string(),
                summary: format!("macOS ({arch}) — could not determine filesystem type"),
                details: vec![],
                hint: None,
            },
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = worktree_root;
        let os = std::env::consts::OS;
        if os == "linux" {
            DoctorCheck {
                id: "platform_cow".to_string(),
                label: "Platform & CoW".to_string(),
                status: "ok".to_string(),
                summary: format!(
                    "Linux ({arch}) — FICLONE ioctl reflinks with node_modules hardlink fallback"
                ),
                details: vec![],
                hint: None,
            }
        } else {
            DoctorCheck {
                id: "platform_cow".to_string(),
                label: "Platform & CoW".to_string(),
                status: "warn".to_string(),
                summary: format!("{os} ({arch}) — fallback hardlink/copy CoW backend"),
                details: vec![],
                hint: None,
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_fs_type(path: &Path) -> Option<String> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let fs_cstr = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) };
    Some(fs_cstr.to_string_lossy().into_owned())
}

fn check_slot_volume(worktree_root: &Path, home: &Path) -> DoctorCheck {
    let home_txd = home.join(".txd");
    let probe_txd = if home_txd.exists() { &home_txd } else { home };

    let repo_dev = fs::metadata(worktree_root).map(|m| m.dev()).ok();
    let txd_dev = fs::metadata(probe_txd).map(|m| m.dev()).ok();

    match (repo_dev, txd_dev) {
        (Some(r), Some(t)) if r == t => DoctorCheck {
            id: "slot_volume".to_string(),
            label: "Slot Volume".to_string(),
            status: "ok".to_string(),
            summary: format!("Same volume (dev={r}) as {}", home_txd.display()),
            details: vec![format!("slots root: {}", slots_root_for_repo(worktree_root).display())],
            hint: None,
        },
        (Some(r), Some(t)) => DoctorCheck {
            id: "slot_volume".to_string(),
            label: "Slot Volume".to_string(),
            status: "ok".to_string(),
            summary: format!(
                "External volume (dev={r}) vs {} (dev={t}) — auto-routing slots to same-volume sibling",
                probe_txd.display()
            ),
            details: vec![
                format!("worktree_root: {} (dev={r})", worktree_root.display()),
                format!("txd home     : {} (dev={t})", probe_txd.display()),
                format!("slots root   : {}", slots_root_for_repo(worktree_root).display()),
            ],
            hint: None,
        },
        _ => DoctorCheck {
            id: "slot_volume".to_string(),
            label: "Slot Volume".to_string(),
            status: "warn".to_string(),
            summary: "Could not compare filesystem device IDs".to_string(),
            details: vec![],
            hint: None,
        },
    }
}

fn check_git_worktree(git_paths: &GitPaths) -> DoctorCheck {
    let dot_git = git_paths.worktree_root.join(".git");
    let checkout_kind = if dot_git.is_file() {
        "git worktree (.git file)"
    } else if dot_git.is_dir() {
        "primary checkout (.git directory)"
    } else {
        "resolved via git rev-parse"
    };

    let git_shim = git_paths.shims_dir().join("git");
    let shims_installed = git_shim.is_file();
    let graph_exists = git_paths.graph_db_path().is_file();
    let shared_exists = git_paths.shared_db_path().is_file();

    let details = vec![
        format!("git_dir   : {}", git_paths.git_dir.display()),
        format!("common_dir: {}", git_paths.common_dir.display()),
        format!(
            "state DBs : graph={} shared={}",
            if graph_exists { "present" } else { "missing" },
            if shared_exists { "present" } else { "missing" }
        ),
    ];

    if shims_installed {
        DoctorCheck {
            id: "git_worktree".to_string(),
            label: "Git & Shims".to_string(),
            status: "ok".to_string(),
            summary: format!("{checkout_kind}; PATH shims installed"),
            details,
            hint: None,
        }
    } else {
        DoctorCheck {
            id: "git_worktree".to_string(),
            label: "Git & Shims".to_string(),
            status: "warn".to_string(),
            summary: format!("{checkout_kind}; shims not installed yet"),
            details,
            hint: Some("Run `txd init` to index the graph and install stealth shims".to_string()),
        }
    }
}

fn check_typescript_and_node(worktree_root: &Path) -> DoctorCheck {
    let node_version = Command::new("node")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

    let tsserver = find_tsserver_comprehensive(worktree_root);
    let tsconfigs = discover_tsconfigs(worktree_root);

    let mut details = Vec::new();
    if let Some(ref ver) = node_version {
        details.push(format!("node     : {ver}"));
    } else {
        details.push("node     : not found on PATH".to_string());
    }
    if let Some(ref ts) = tsserver {
        let rel = ts
            .strip_prefix(worktree_root)
            .unwrap_or(ts)
            .display()
            .to_string();
        details.push(format!("tsserver : {rel}"));
    } else {
        details.push("tsserver : not found under node_modules / workspaces / .pnpm".to_string());
    }
    if !tsconfigs.is_empty() {
        details.push(format!("tsconfigs: {} ({})", tsconfigs.len(), tsconfigs.join(", ")));
    }

    match (node_version.as_deref(), tsserver.as_ref()) {
        (Some(ver), Some(_)) => DoctorCheck {
            id: "typescript_node".to_string(),
            label: "TypeScript & Node".to_string(),
            status: "ok".to_string(),
            summary: format!("Node {ver} + tsserver.js ready ({} tsconfig)", tsconfigs.len()),
            details,
            hint: None,
        },
        (None, _) => DoctorCheck {
            id: "typescript_node".to_string(),
            label: "TypeScript & Node".to_string(),
            status: if tsconfigs.is_empty() { "warn" } else { "fail" }.to_string(),
            summary: "Node.js not found on PATH".to_string(),
            details,
            hint: Some("Install Node.js v20+ so txd can run warm tsserver and JS tooling".to_string()),
        },
        (Some(ver), None) => DoctorCheck {
            id: "typescript_node".to_string(),
            label: "TypeScript & Node".to_string(),
            status: if tsconfigs.is_empty() { "warn" } else { "fail" }.to_string(),
            summary: format!("Node {ver} found, but tsserver.js missing"),
            details,
            hint: Some(
                "Install dependencies (`bun install` / `pnpm install` / `npm install`) so `typescript/lib/tsserver.js` exists"
                    .to_string(),
            ),
        },
    }
}

fn find_tsserver_comprehensive(repo_root: &Path) -> Option<PathBuf> {
    let direct = repo_root.join("node_modules/typescript/lib/tsserver.js");
    if direct.is_file() {
        return Some(direct);
    }

    for dir in discover_workspace_packages(repo_root) {
        let p = dir.join("node_modules/typescript/lib/tsserver.js");
        if p.is_file() {
            return Some(p);
        }
    }

    // Check pnpm virtual store: `<root>/node_modules/.pnpm/typescript@*/node_modules/typescript/lib/tsserver.js`
    let pnpm_dir = repo_root.join("node_modules/.pnpm");
    if let Ok(entries) = fs::read_dir(&pnpm_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("typescript@") {
                let candidate = e.path().join("node_modules/typescript/lib/tsserver.js");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn discover_tsconfigs(repo_root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if repo_root.join("tsconfig.json").is_file() {
        out.push("tsconfig.json".to_string());
    }
    for dir in discover_workspace_packages(repo_root) {
        let cfg = dir.join("tsconfig.json");
        if cfg.is_file() {
            if let Ok(rel) = cfg.strip_prefix(repo_root) {
                let s = rel.to_string_lossy().replace('\\', "/");
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    }
    out.sort();
    out
}

fn check_linters_formatters(repo_root: &Path) -> DoctorCheck {
    let mut found = Vec::new();
    let mut details = Vec::new();

    if let Some(f) = first_existing_file(repo_root, &["biome.json", "biome.jsonc"]) {
        let bin = if repo_root.join("node_modules/.bin/biome").is_file() {
            "local binary"
        } else if command_exists("biome") {
            "PATH binary"
        } else {
            "binary not found"
        };
        found.push("biome");
        details.push(format!("Biome    : {f} ({bin})"));
    }

    if let Some(f) = first_existing_file(
        repo_root,
        &[
            ".prettierrc",
            ".prettierrc.json",
            ".prettierrc.yml",
            ".prettierrc.yaml",
            ".prettierrc.js",
            ".prettierrc.cjs",
            ".prettierrc.mjs",
            ".prettierrc.toml",
            "prettier.config.js",
            "prettier.config.cjs",
            "prettier.config.mjs",
        ],
    ) {
        found.push("prettier");
        details.push(format!("Prettier : {f}"));
    }

    if let Some(f) = first_existing_file(repo_root, &[".oxlintrc.json", "oxlint.json"]) {
        found.push("oxlint");
        details.push(format!("Oxlint   : {f}"));
    }

    if let Some(f) = first_existing_file(
        repo_root,
        &[
            "eslint.config.js",
            "eslint.config.mjs",
            "eslint.config.cjs",
            "eslint.config.ts",
            "eslint.config.mts",
            ".eslintrc.js",
            ".eslintrc.json",
            ".eslintrc.cjs",
            ".eslintrc.yml",
            ".eslintrc.yaml",
        ],
    ) {
        let bin = if repo_root.join("node_modules/.bin/eslint").is_file() {
            "local binary"
        } else {
            "local binary missing"
        };
        found.push("eslint");
        details.push(format!("ESLint   : {f} ({bin})"));
    }

    if found.is_empty() {
        DoctorCheck {
            id: "linters_formatters".to_string(),
            label: "Linters & Format".to_string(),
            status: "warn".to_string(),
            summary: "No biome / prettier / oxlint / eslint config detected".to_string(),
            details,
            hint: None,
        }
    } else {
        DoctorCheck {
            id: "linters_formatters".to_string(),
            label: "Linters & Format".to_string(),
            status: "ok".to_string(),
            summary: format!("Detected: {}", found.join(", ")),
            details,
            hint: None,
        }
    }
}

fn check_test_runner(git_paths: &GitPaths) -> DoctorCheck {
    let repo_root = &git_paths.worktree_root;
    let repo_cfg = RepoConfig::load(git_paths);
    let mut runners = Vec::new();
    let mut details = Vec::new();

    if let RunnerKind::Custom(cmd) = detect_test_runner_kind(repo_root, &repo_cfg) {
        runners.push("custom (txd.toml)");
        details.push(format!("custom command: {cmd}"));
    }

    if repo_root.join("scripts/run-tests.ts").is_file() {
        runners.push("bun (scripts/run-tests.ts)");
        details.push("config: scripts/run-tests.ts".to_string());
    }
    if repo_root.join("bunfig.toml").is_file() {
        if runners.is_empty() {
            runners.push("bun (bunfig.toml)");
        }
        details.push("config: bunfig.toml".to_string());
    }
    if let Some(f) = first_existing_file(
        repo_root,
        &[
            "vitest.config.ts",
            "vitest.config.mts",
            "vitest.config.cts",
            "vitest.config.js",
            "vitest.config.mjs",
            "vitest.config.cjs",
        ],
    ) {
        runners.push("vitest");
        details.push(format!("config: {f}"));
    }
    if let Some(f) = first_existing_file(
        repo_root,
        &[
            "jest.config.ts",
            "jest.config.js",
            "jest.config.mjs",
            "jest.config.cjs",
            "jest.config.json",
        ],
    ) {
        runners.push("jest");
        details.push(format!("config: {f}"));
    }

    let (indexed_files, indexed_blocks) = read_indexed_spec_counts(&git_paths.graph_db_path());
    if git_paths.graph_db_path().is_file() {
        details.push(format!(
            "spec index: {indexed_files} spec files ({indexed_blocks} test blocks)"
        ));
    } else {
        details.push("spec index: not indexed yet".to_string());
    }

    if runners.is_empty() {
        DoctorCheck {
            id: "test_runner".to_string(),
            label: "Test Runner".to_string(),
            status: "warn".to_string(),
            summary: "No test runner config detected".to_string(),
            details,
            hint: Some(
                "Add vitest.config.*, bunfig.toml, scripts/run-tests.ts, or jest.config.*"
                    .to_string(),
            ),
        }
    } else {
        DoctorCheck {
            id: "test_runner".to_string(),
            label: "Test Runner".to_string(),
            status: "ok".to_string(),
            summary: format!("{} ({indexed_files} indexed specs)", runners.join(" + ")),
            details,
            hint: if !git_paths.graph_db_path().is_file() {
                Some("Run `txd init` to populate the spec graph index".to_string())
            } else {
                None
            },
        }
    }
}

fn git_config_hooks_path(git_paths: &GitPaths) -> Option<String> {
    let out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .args(["config", "--get", "core.hooksPath"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!val.is_empty()).then_some(val)
}

fn resolve_active_hook_candidates(git_paths: &GitPaths) -> (Option<String>, Vec<(String, PathBuf)>) {
    let repo_root = &git_paths.worktree_root;
    let raw_hp = git_config_hooks_path(git_paths);
    if let Some(ref hp) = raw_hp {
        let hp_norm = hp.trim_end_matches('/').replace('\\', "/");
        let hp_path = if Path::new(&hp_norm).is_absolute() {
            PathBuf::from(&hp_norm)
        } else {
            repo_root.join(&hp_norm)
        };

        // Husky v9 sets `core.hooksPath = .husky/_`, which dispatches to `.husky/pre-commit` & `pre-push`.
        let (label_prefix, active_dir) = if hp_norm == ".husky/_" || hp_norm.ends_with("/.husky/_") {
            (
                ".husky".to_string(),
                hp_path.parent().unwrap_or(&hp_path).to_path_buf(),
            )
        } else if hp_norm == ".husky" || hp_norm.ends_with("/.husky") {
            (".husky".to_string(), hp_path)
        } else {
            (hp_norm, hp_path)
        };

        let candidates = vec![
            (
                format!("{label_prefix}/pre-commit"),
                active_dir.join("pre-commit"),
            ),
            (
                format!("{label_prefix}/pre-push"),
                active_dir.join("pre-push"),
            ),
        ];
        return (raw_hp, candidates);
    }

    let candidates = vec![
        (
            ".husky/pre-commit".to_string(),
            repo_root.join(".husky/pre-commit"),
        ),
        (
            ".husky/pre-push".to_string(),
            repo_root.join(".husky/pre-push"),
        ),
        (
            ".git/hooks/pre-commit".to_string(),
            git_paths.common_dir.join("hooks/pre-commit"),
        ),
    ];
    (None, candidates)
}

fn check_mcp_and_hooks(git_paths: &GitPaths, home: &Path) -> DoctorCheck {
    let repo_root = &git_paths.worktree_root;
    let mcp_root = repo_root.join(".mcp.json");
    let mcp_cursor = repo_root.join(".cursor/mcp.json");
    let mcp_antigravity = home.join(".gemini/config/mcp_config.json");

    let has_mcp_root = json_has_txd_mcp(&mcp_root);
    let has_mcp_cursor = json_has_txd_mcp(&mcp_cursor);
    let has_mcp_antigravity = json_has_txd_mcp(&mcp_antigravity);
    let any_mcp = has_mcp_root || has_mcp_cursor || has_mcp_antigravity;

    let (hooks_path, hook_paths) = resolve_active_hook_candidates(git_paths);

    let mut wired_hooks = Vec::new();
    let mut unwired_required = Vec::new();
    let mut unwired_optional = Vec::new();
    for (label, path) in &hook_paths {
        if path.is_file() {
            if fs::read_to_string(path).is_ok_and(|c| hook_is_wired(&c)) {
                wired_hooks.push(label.as_str());
            } else if label.ends_with("/pre-push") {
                unwired_optional.push(label.as_str());
            } else {
                unwired_required.push(label.as_str());
            }
        }
    }

    let mut details = Vec::new();
    details.push(format!(
        ".mcp.json        : {}",
        if has_mcp_root { "txd configured" } else { "not configured" }
    ));
    details.push(format!(
        ".cursor/mcp.json : {}",
        if has_mcp_cursor { "txd configured" } else { "not configured" }
    ));
    details.push(format!(
        "antigravity MCP  : {}",
        if has_mcp_antigravity {
            "txd configured"
        } else {
            "not configured"
        }
    ));
    if let Some(hp) = hooks_path {
        details.push(format!("core.hooksPath   : {hp}"));
    }
    if !wired_hooks.is_empty() {
        details.push(format!("wired hooks      : {}", wired_hooks.join(", ")));
    }
    if !unwired_required.is_empty() {
        details.push(format!("unwired hooks    : {}", unwired_required.join(", ")));
    }
    if !unwired_optional.is_empty() {
        details.push(format!(
            "optional hooks   : {} (not stage-guarded)",
            unwired_optional.join(", ")
        ));
    }

    if any_mcp && !wired_hooks.is_empty() && unwired_required.is_empty() {
        DoctorCheck {
            id: "mcp_hooks".to_string(),
            label: "MCP & Hooks".to_string(),
            status: "ok".to_string(),
            summary: format!("MCP ready; receipts wired in {}", wired_hooks.join(", ")),
            details,
            hint: None,
        }
    } else if any_mcp && !wired_hooks.is_empty() {
        DoctorCheck {
            id: "mcp_hooks".to_string(),
            label: "MCP & Hooks".to_string(),
            status: "warn".to_string(),
            summary: format!(
                "MCP ready; partially wired ({}) — unwired: {}",
                wired_hooks.join(", "),
                unwired_required.join(", ")
            ),
            details,
            hint: Some("Run `txd init --hooks --write` or guard active hooks with txd_stage_verified".to_string()),
        }
    } else {
        let mut missing = Vec::new();
        if !any_mcp {
            missing.push("MCP config");
        }
        if wired_hooks.is_empty() {
            missing.push("hook receipts");
        }
        DoctorCheck {
            id: "mcp_hooks".to_string(),
            label: "MCP & Hooks".to_string(),
            status: "warn".to_string(),
            summary: format!("Missing: {}", missing.join(" & ")),
            details,
            hint: Some("Run `txd init --mcp --hooks --write` to wire MCP and git hooks".to_string()),
        }
    }
}

fn json_has_txd_mcp(path: &Path) -> bool {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("mcpServers").and_then(|m| m.get("txd")).cloned())
        .is_some()
}

fn read_indexed_spec_counts(graph_db: &Path) -> (usize, usize) {
    if !graph_db.is_file() {
        return (0, 0);
    }
    let Ok(conn) = Connection::open_with_flags(graph_db, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return (0, 0);
    };
    let files: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT spec_path) FROM spec_assertions",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let blocks: i64 = conn
        .query_row("SELECT COUNT(*) FROM spec_assertions", [], |r| r.get(0))
        .unwrap_or(0);
    (files.max(0) as usize, blocks.max(0) as usize)
}

// ============================================================================
// `txd verify`
// ============================================================================

pub fn run_verify_cli(git_paths: &GitPaths, staged: bool, as_json: bool) -> Result<bool, String> {
    let req = if staged {
        let index_file = std::env::var_os("GIT_INDEX_FILE").map(|raw| {
            let p = PathBuf::from(raw);
            let abs = if p.is_absolute() {
                p
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| git_paths.worktree_root.clone())
                    .join(p)
            };
            abs.to_string_lossy().into_owned()
        });
        DaemonRequest::VerifyStaged { index_file }
    } else {
        DaemonRequest::VerifyWorktree
    };
    let resp = send_request(&git_paths.worktree_root, &req)?;
    let ok = resp.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);

    if as_json {
        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        return Ok(ok);
    }

    let label = if staged { "Staged index" } else { "Worktree" };
    if ok {
        println!("✔ {label} verified");
    } else if resp.get("unsupported").and_then(|v| v.as_bool()) == Some(true) {
        println!("⚠ {label} verify unsupported by running daemon");
    } else {
        println!("✖ {label} verification failed");
    }

    if let Some(stages) = resp.get("verified_stages").and_then(|v| v.as_array()) {
        for s in stages {
            if let Some(name) = s.as_str() {
                println!("  ✔ {name}");
            }
        }
    }
    if let Some(failed) = resp.get("stage_failed").and_then(|v| v.as_str()) {
        println!("  ✖ {failed}");
    }
    if let Some(sha) = resp.get("tree_sha").and_then(|v| v.as_str()) {
        println!("  TreeSHA : {sha}");
    }
    if let Some(specs) = resp.get("affected_specs_run").and_then(|v| v.as_array()) {
        let passed = resp
            .get("passed_tests")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!("  Specs   : {} run ({passed} passed)", specs.len());
    }
    if let Some(ms) = resp
        .get("timings")
        .and_then(|t| t.get("total_ms"))
        .and_then(|v| v.as_f64())
    {
        println!("  Elapsed : {ms:.1}ms");
    }
    if let Some(errs) = resp.get("errors").and_then(|v| v.as_array()) {
        for e in errs {
            if let Some(msg) = e.as_str() {
                println!("  ✖ {msg}");
            }
        }
    } else if let Some(err) = resp.get("error").and_then(|v| v.as_str()) {
        println!("  ✖ {err}");
    }

    Ok(ok)
}

// ============================================================================
// `txd status`
// ============================================================================

pub fn collect_status(git_paths: &GitPaths) -> Result<Value, String> {
    let sock = sock_path_for_repo(&git_paths.worktree_root);
    let running = send_request(&git_paths.worktree_root, &DaemonRequest::Ping).is_ok();

    let daemon_info = if running {
        match send_request(&git_paths.worktree_root, &DaemonRequest::Status) {
            Ok(v) if v.get("error").is_none() => v,
            _ => json!({ "alive": true, "legacy_daemon": true }),
        }
    } else {
        Value::Null
    };

    let repo_cfg = RepoConfig::load(git_paths);
    let detected_runner = runner_backend_label(&detect_test_runner_kind(
        &git_paths.worktree_root,
        &repo_cfg,
    ));
    let receipts = read_receipt_stats(&git_paths.shared_db_path());
    let metrics = read_tx_metrics(&git_paths.shared_db_path())
        .or_else(|| read_tx_metrics(&git_paths.graph_db_path()))
        .unwrap_or_else(|| {
            json!({
                "available": false,
                "transactions": 0,
                "passed": 0,
                "failed": 0,
                "total_ms": 0.0,
                "estimated_saved_ms": 0.0
            })
        });

    Ok(json!({
        "repo_root": git_paths.worktree_root.display().to_string(),
        "running": running,
        "socket": sock.display().to_string(),
        "runner": daemon_info
            .get("runner_backend")
            .or_else(|| daemon_info.get("runner"))
            .and_then(|v| v.as_str())
            .unwrap_or(detected_runner),
        "daemon": daemon_info,
        "receipts": receipts,
        "metrics": metrics
    }))
}

pub fn print_status_human(status: &Value) {
    let repo = status["repo_root"].as_str().unwrap_or("");
    let running = status["running"].as_bool().unwrap_or(false);
    let socket = status["socket"].as_str().unwrap_or("");
    let runner = status["runner"].as_str().unwrap_or("unknown");
    let daemon = &status["daemon"];

    println!("txd status — {repo}");
    if running {
        let mut meta = Vec::new();
        if let Some(pid) = daemon.get("pid").and_then(|v| v.as_u64()) {
            meta.push(format!("PID {pid}"));
        }
        if let Some(secs) = daemon
            .get("uptime_secs")
            .and_then(|v| v.as_u64())
            .or_else(|| {
                daemon
                    .get("uptime_ms")
                    .and_then(|v| v.as_u64())
                    .map(|ms| ms / 1000)
            })
        {
            meta.push(format!("uptime {}", format_duration_secs(secs)));
        }
        if meta.is_empty() {
            println!("  Daemon   : ● running");
        } else {
            println!("  Daemon   : ● running ({})", meta.join(", "));
        }
    } else {
        println!("  Daemon   : ○ stopped");
    }

    println!("  Socket   : {socket}");

    let slots_str = daemon
        .get("slots")
        .or_else(|| daemon.get("slot_count"))
        .and_then(|v| v.as_u64())
        .map(|n| format!(" ({n} CoW slots)"))
        .unwrap_or_default();
    println!("  Runner   : {runner}{slots_str}");

    let verified_trees = status["receipts"]["verified_trees"].as_u64().unwrap_or(0);
    let stage_receipts = status["receipts"]["stage_receipts"].as_u64().unwrap_or(0);
    println!("  Receipts : {verified_trees} verified trees ({stage_receipts} stage receipts)");

    let metrics = &status["metrics"];
    if metrics["available"].as_bool() == Some(true) {
        let txs = metrics["transactions"].as_u64().unwrap_or(0);
        let passed = metrics["passed"].as_u64().unwrap_or(0);
        let saved_ms = metrics["estimated_saved_ms"].as_f64().unwrap_or(0.0);
        let total_ms = metrics["total_ms"].as_f64().unwrap_or(0.0);
        println!(
            "  ROI      : {txs} transactions ({passed} passed), {} saved (avg {:.0}ms)",
            format_duration_ms(saved_ms),
            if txs > 0 { total_ms / txs as f64 } else { 0.0 }
        );
    } else {
        println!("  ROI      : no tx_metrics recorded yet");
    }
}

fn read_receipt_stats(shared_db: &Path) -> Value {
    if !shared_db.is_file() {
        return json!({
            "verified_trees": 0,
            "stage_receipts": 0,
            "total_specs_executed": 0
        });
    }
    let Ok(conn) = Connection::open_with_flags(shared_db, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return json!({
            "verified_trees": 0,
            "stage_receipts": 0,
            "total_specs_executed": 0
        });
    };
    let trees: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT tree_sha) FROM stage_receipts",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let stages: i64 = conn
        .query_row("SELECT COUNT(*) FROM stage_receipts", [], |r| r.get(0))
        .unwrap_or(0);
    let specs: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(specs_executed), 0) FROM stage_receipts",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    json!({
        "verified_trees": trees.max(0),
        "stage_receipts": stages.max(0),
        "total_specs_executed": specs.max(0)
    })
}

/// Reads cumulative ROI metrics from SQLite `tx_metrics` if the table exists.
/// Inspects column names via `PRAGMA table_info(tx_metrics)` so it stays forward-compatible
/// across Wave 1 schema additions and returns `None` gracefully on pre-metrics DBs.
fn read_tx_metrics(db_path: &Path) -> Option<Value> {
    if !db_path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='tx_metrics' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if !exists {
        return None;
    }

    let mut cols = BTreeSet::new();
    if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(tx_metrics)") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for name in rows.flatten() {
                cols.insert(name);
            }
        }
    }

    let total_txs: i64 = conn
        .query_row("SELECT COUNT(*) FROM tx_metrics", [], |r| r.get(0))
        .unwrap_or(0);

    let ok_col = ["ok", "success", "passed"]
        .into_iter()
        .find(|c| cols.contains(*c));
    let passed: i64 = if let Some(c) = ok_col {
        conn.query_row(
            &format!("SELECT COALESCE(SUM(CASE WHEN {c} != 0 THEN 1 ELSE 0 END), 0) FROM tx_metrics"),
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
    } else {
        total_txs
    };

    let dur_col = ["total_ms", "elapsed_ms", "duration_ms"]
        .into_iter()
        .find(|c| cols.contains(*c));
    let total_ms: f64 = if let Some(c) = dur_col {
        conn.query_row(
            &format!("SELECT COALESCE(SUM(CAST({c} AS REAL)), 0.0) FROM tx_metrics"),
            [],
            |r| r.get(0),
        )
        .unwrap_or(0.0)
    } else {
        0.0
    };

    let saved_col = ["saved_ms", "estimated_saved_ms", "time_saved_ms"]
        .into_iter()
        .find(|c| cols.contains(*c));
    let saved_ms: f64 = if let Some(c) = saved_col {
        conn.query_row(
            &format!("SELECT COALESCE(SUM(CAST({c} AS REAL)), 0.0) FROM tx_metrics"),
            [],
            |r| r.get(0),
        )
        .unwrap_or(0.0)
    } else if let (Some(b), Some(d)) = (
        ["baseline_ms", "cold_ms"]
            .into_iter()
            .find(|c| cols.contains(*c)),
        dur_col,
    ) {
        conn.query_row(
            &format!(
                "SELECT COALESCE(SUM(MAX(0.0, CAST({b} AS REAL) - CAST({d} AS REAL))), 0.0) FROM tx_metrics"
            ),
            [],
            |r| r.get(0),
        )
        .unwrap_or(0.0)
    } else {
        0.0
    };

    Some(json!({
        "available": true,
        "transactions": total_txs.max(0),
        "passed": passed.max(0),
        "failed": (total_txs - passed).max(0),
        "total_ms": total_ms,
        "estimated_saved_ms": saved_ms
    }))
}

fn format_duration_secs(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn format_duration_ms(ms: f64) -> String {
    if ms < 1000.0 {
        format!("{ms:.0}ms")
    } else if ms < 60_000.0 {
        format!("{:.1}s", ms / 1000.0)
    } else {
        let secs = ms / 1000.0;
        let mins = (secs / 60.0).floor() as u64;
        let rem = secs - (mins as f64 * 60.0);
        format!("{mins}m {rem:.1}s")
    }
}

// ============================================================================
// `txd clean` & `txd uninstall`
// ============================================================================

pub fn run_clean(git_paths: Option<&GitPaths>, all: bool) -> Result<(), String> {
    let home = home_dir();
    let (stopped, removed) = clean_with_home(git_paths, all, &home)?;
    println!(
        "✔ Cleaned txd state ({stopped} daemon(s) stopped, {} path(s) removed)",
        removed.len()
    );
    for p in removed {
        println!("  removed: {}", p.display());
    }
    Ok(())
}

pub fn run_uninstall(git_paths: &GitPaths) -> Result<(), String> {
    let home = home_dir();
    let (stopped, removed) = uninstall_with_home(git_paths, &home)?;

    println!(
        "✔ Uninstalled txd from {} ({stopped} daemon(s) stopped, {} item(s) removed)",
        git_paths.worktree_root.display(),
        removed.len()
    );
    for p in removed {
        println!("  removed: {}", p.display());
    }

    if json_has_txd_mcp(&git_paths.worktree_root.join(".mcp.json"))
        || json_has_txd_mcp(&git_paths.worktree_root.join(".cursor/mcp.json"))
    {
        println!(
            "  note   : tracked MCP config (.mcp.json / .cursor/mcp.json) was left untouched; remove `mcpServers.txd` if no longer needed"
        );
    }
    Ok(())
}

pub fn uninstall_with_home(
    git_paths: &GitPaths,
    home: &Path,
) -> Result<(usize, Vec<PathBuf>), String> {
    let (stopped, mut removed) = clean_with_home(Some(git_paths), false, home)?;

    let graph_db = git_paths.graph_db_path();
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", graph_db.display()));
        if p.exists() {
            fs::remove_file(&p).map_err(|e| format!("failed to remove {}: {e}", p.display()))?;
            removed.push(p);
        }
    }

    let info_dir = git_paths.txd_info_dir();
    if info_dir.exists() {
        fs::remove_dir_all(&info_dir)
            .map_err(|e| format!("failed to remove {}: {e}", info_dir.display()))?;
        removed.push(info_dir);
    }

    Ok((stopped, removed))
}

pub fn clean_with_home(
    git_paths: Option<&GitPaths>,
    all: bool,
    home: &Path,
) -> Result<(usize, Vec<PathBuf>), String> {
    let mut stopped = 0usize;
    let mut removed = Vec::new();

    if all {
        let socks_dir = home.join(".txd/socks");
        if let Ok(entries) = fs::read_dir(&socks_dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("sock") {
                    if stop_daemon_at_sock(&p) {
                        stopped += 1;
                    }
                }
            }
        }
        let all_slots = home.join(".txd/slots");
        remove_dir_if_exists(&all_slots, &mut removed)?;

        if let Some(gp) = git_paths {
            if let Some(parent) = gp.worktree_root.parent() {
                remove_dir_if_exists(&parent.join(".txd-slots"), &mut removed)?;
            }
        }
    } else if let Some(gp) = git_paths {
        let hash = repo_hash(&gp.worktree_root);
        let sock = home.join(".txd/socks").join(format!("{hash}.sock"));
        if stop_daemon_at_sock(&sock) {
            stopped += 1;
        }

        let home_slots = home.join(".txd/slots").join(&hash);
        remove_dir_if_exists(&home_slots, &mut removed)?;

        if let Some(parent) = gp.worktree_root.parent() {
            let sib_slots = parent.join(".txd-slots");
            let sib_repo_slots = sib_slots.join(&hash);
            if sib_repo_slots.exists() {
                remove_dir_if_exists(&sib_repo_slots, &mut removed)?;
                if sib_slots
                    .read_dir()
                    .map(|mut d| d.next().is_none())
                    .unwrap_or(false)
                {
                    let _ = fs::remove_dir(&sib_slots);
                }
            } else if sib_slots.is_dir() && dir_has_direct_slots(&sib_slots) {
                remove_dir_if_exists(&sib_slots, &mut removed)?;
            }
        }
    }

    Ok((stopped, removed))
}

fn stop_daemon_at_sock(sock: &Path) -> bool {
    if !sock.exists() {
        return false;
    }
    let was_alive = match UnixStream::connect(sock) {
        Ok(mut stream) => {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = writeln!(stream, r#"{{"op":"shutdown"}}"#);
            let _ = stream.flush();
            let mut buf = String::new();
            let _ = BufReader::new(stream).read_line(&mut buf);
            let deadline = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < deadline {
                if !sock.exists() || UnixStream::connect(sock).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            true
        }
        Err(_) => false,
    };
    let _ = fs::remove_file(sock);
    was_alive
}

fn dir_has_direct_slots(dir: &Path) -> bool {
    fs::read_dir(dir)
        .ok()
        .map(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("slot_")
            })
        })
        .unwrap_or(false)
}

fn remove_dir_if_exists(dir: &Path, removed: &mut Vec<PathBuf>) -> Result<(), String> {
    if dir.exists() {
        fs::remove_dir_all(dir)
            .map_err(|e| format!("failed to remove {}: {e}", dir.display()))?;
        removed.push(dir.to_path_buf());
    }
    Ok(())
}

// ============================================================================
// Shared Filesystem & Utility Helpers
// ============================================================================

fn repo_hash(worktree_root: &Path) -> String {
    blake3::hash(worktree_root.to_string_lossy().as_bytes()).to_hex()[..12].to_string()
}

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string()))
}

fn atomic_write_text(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let tmp = path.with_file_name(format!(
        ".{}.txd.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    fs::write(&tmp, content).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed to rename into {}: {e}", path.display())
    })
}

fn first_existing_file<'a>(dir: &Path, names: &'a [&'a str]) -> Option<&'a str> {
    names.iter().copied().find(|n| dir.join(n).is_file())
}

fn has_any_file(dir: &Path, names: &[&str]) -> bool {
    first_existing_file(dir, names).is_some()
}

fn command_exists(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "txd_cli_dx_{prefix}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn init_temp_git_repo(prefix: &str) -> PathBuf {
        let dir = make_temp_dir(prefix);
        let status = Command::new("/usr/bin/git")
            .current_dir(&dir)
            .args(["init", "-q", "--template="])
            .status()
            .expect("git init");
        assert!(status.success());
        dir
    }

    #[test]
    fn merge_mcp_json_preserves_existing_keys_and_servers() {
        let dir = make_temp_dir("mcp_merge");
        let mcp_path = dir.join(".mcp.json");
        fs::write(
            &mcp_path,
            r#"{
  "version": 1,
  "mcpServers": {
    "github": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-github"] }
  }
}
"#,
        )
        .unwrap();

        merge_mcp_json(&mcp_path, Path::new("/usr/local/bin/txd")).unwrap();

        let parsed: Value = serde_json::from_str(&fs::read_to_string(&mcp_path).unwrap()).unwrap();
        assert_eq!(parsed["version"], json!(1));
        assert_eq!(parsed["mcpServers"]["github"]["command"], json!("npx"));
        assert_eq!(
            parsed["mcpServers"]["txd"],
            json!({ "command": "/usr/local/bin/txd", "args": ["mcp"] })
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_codex_config_is_idempotent() {
        let dir = make_temp_dir("codex");
        let cfg = dir.join(".codex/config.toml");
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        fs::write(&cfg, "model = \"gpt-5\"\n").unwrap();

        let first = upsert_codex_config(&cfg, Path::new("/opt/bin/txd")).unwrap();
        assert_eq!(first, CodexWriteOutcome::Added);
        let after_first = fs::read_to_string(&cfg).unwrap();
        assert!(after_first.contains("[mcp_servers.txd]"));
        assert!(after_first.contains("command = \"/opt/bin/txd\""));

        let second = upsert_codex_config(&cfg, Path::new("/opt/bin/txd")).unwrap();
        assert_eq!(second, CodexWriteOutcome::AlreadyPresent);
        assert_eq!(fs::read_to_string(&cfg).unwrap(), after_first);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inject_txd_stage_guard_preserves_security_and_wraps_checks() {
        let raw = r#"#!/usr/bin/env sh
. "$(dirname -- "$0")/_/husky.sh"

gitleaks protect --staged
squawk migrations/*.sql
if [ -n "$STAGED_TSX" ]; then
  echo "Checking components..."
  # shellcheck disable=SC2086
  npx eslint $STAGED_TSX
fi
npx @biomejs/biome check src
bun run typecheck
bun scripts/run-tests.ts --changed
bun run test:db
"#;
        let injected = inject_txd_stage_guard(raw);
        assert!(injected.contains("# txd:stage-guard"));
        assert!(injected.contains("txd_stage_verified()"));
        assert!(injected.contains("\"$TXD_BIN\" verify --staged || exit $?"));

        // Protected safety gates remain bare, unwrapped commands
        assert!(injected.contains("\ngitleaks protect --staged\n"));
        assert!(injected.contains("\nsquawk migrations/*.sql\n"));
        assert!(injected.contains("\nbun run test:db\n"));

        // Conditional staged linter `if` block + top-level lint, typecheck, and affected tests are stage-guarded
        assert!(injected.contains(
            "if [ -n \"$STAGED_TSX\" ] && ! txd_stage_verified \"eslint\"; then"
        ));
        assert!(injected.contains(
            "if ! txd_stage_verified \"biome-check\"; then\n  npx @biomejs/biome check src\nfi"
        ));
        assert!(injected.contains(
            "if ! txd_stage_verified \"typecheck\"; then\n  bun run typecheck\nfi"
        ));
        assert!(injected.contains(
            "if ! txd_stage_verified \"tests:affected\"; then\n  bun scripts/run-tests.ts --changed\nfi"
        ));

        // Idempotent when re-injected after stripping legacy helper
        let re_injected = inject_txd_stage_guard(&strip_existing_stage_guard_helper(&injected));
        assert_eq!(re_injected, injected);
    }

    #[test]
    fn init_mcp_and_hooks_then_doctor_json_in_temp_git_repo() {
        let dir = init_temp_git_repo("init_doctor");
        fs::write(dir.join("biome.json"), "{}\n").unwrap();
        fs::write(dir.join("vitest.config.ts"), "export default {};\n").unwrap();
        fs::write(dir.join("tsconfig.json"), "{}\n").unwrap();
        let tsserver = dir.join("node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(tsserver.parent().unwrap()).unwrap();
        fs::write(&tsserver, "// stub\n").unwrap();

        let git_paths = GitPaths::resolve(&dir).unwrap();
        let exe = Path::new("/usr/local/bin/txd");
        let opts = InitOptions {
            mcp: true,
            cursor: true,
            claude: true,
            codex: false,
            antigravity: true,
            hooks: true,
            write: true,
        };
        run_init_extensions_with_home(&git_paths, exe, &opts, &dir).unwrap();

        // Verify .mcp.json, .cursor/mcp.json, Antigravity mcp_config.json, AGENT_INSTRUCTIONS.md, and .git/hooks/pre-commit
        assert!(json_has_txd_mcp(&dir.join(".mcp.json")));
        assert!(json_has_txd_mcp(&dir.join(".cursor/mcp.json")));
        assert!(json_has_txd_mcp(&dir.join(".gemini/config/mcp_config.json")));
        assert!(git_paths.txd_info_dir().join("AGENT_INSTRUCTIONS.md").is_file());

        let hook_path = git_paths.common_dir.join("hooks/pre-commit");
        assert!(hook_path.is_file());
        let hook_mode = fs::metadata(&hook_path).unwrap().permissions().mode();
        assert_ne!(hook_mode & 0o111, 0, "pre-commit hook must be executable");
        assert!(fs::read_to_string(&hook_path).unwrap().contains("# txd:stage-guard"));

        // Verify doctor JSON report structure and check outcomes
        let report = run_doctor_with_home(&git_paths, &dir);
        let serialized = serde_json::to_value(&report).unwrap();
        assert_eq!(serialized["checks"].as_array().unwrap().len(), 7);
        let mcp_check = report.checks.iter().find(|c| c.id == "mcp_hooks").unwrap();
        assert_eq!(mcp_check.status, "ok");
        let linter_check = report.checks.iter().find(|c| c.id == "linters_formatters").unwrap();
        assert_eq!(linter_check.status, "ok");
        let runner_check = report.checks.iter().find(|c| c.id == "test_runner").unwrap();
        assert_eq!(runner_check.status, "ok");

        // Verify clean_with_home removes repo slot dirs without touching real $HOME
        let fake_home = make_temp_dir("fake_home");
        let hash = repo_hash(&git_paths.worktree_root);
        let slot_dir = fake_home.join(".txd/slots").join(&hash).join("slot_1");
        fs::create_dir_all(&slot_dir).unwrap();
        let (_, removed) = clean_with_home(Some(&git_paths), false, &fake_home).unwrap();
        assert!(!slot_dir.exists());
        assert!(!removed.is_empty());

        let _ = fs::remove_dir_all(&fake_home);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_reads_metrics_even_when_daemon_stopped() {
        let dir = init_temp_git_repo("status_metrics");
        let git_paths = GitPaths::resolve(&dir).unwrap();
        let shared_db = git_paths.shared_db_path();
        fs::create_dir_all(shared_db.parent().unwrap()).unwrap();
        let conn = Connection::open(&shared_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE stage_receipts (
                tree_sha TEXT NOT NULL,
                lockfile_sha TEXT NOT NULL,
                stage TEXT NOT NULL,
                specs_executed INTEGER NOT NULL,
                verified_at_ms INTEGER NOT NULL,
                PRIMARY KEY (tree_sha, lockfile_sha, stage)
            );
            INSERT INTO stage_receipts VALUES ('abc', 'lock1', 'typecheck', 2, 1000);
            CREATE TABLE tx_metrics (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ok INTEGER NOT NULL,
                total_ms REAL NOT NULL,
                saved_ms REAL NOT NULL
            );
            INSERT INTO tx_metrics (ok, total_ms, saved_ms) VALUES (1, 450.0, 4200.0);
            INSERT INTO tx_metrics (ok, total_ms, saved_ms) VALUES (0, 150.0, 0.0);",
        )
        .unwrap();

        let status = collect_status(&git_paths).unwrap();
        assert_eq!(status["running"], json!(false));
        assert_eq!(status["receipts"]["verified_trees"], json!(1));
        assert_eq!(status["metrics"]["available"], json!(true));
        assert_eq!(status["metrics"]["transactions"], json!(2));
        assert_eq!(status["metrics"]["passed"], json!(1));
        assert_eq!(status["metrics"]["failed"], json!(1));
        assert_eq!(status["metrics"]["estimated_saved_ms"], json!(4200.0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wire_hooks_injects_husky_idempotently() {
        let dir = init_temp_git_repo("husky_wire");
        let git_paths = GitPaths::resolve(&dir).unwrap();
        let husky = git_paths.worktree_root.join(".husky/pre-commit");
        fs::create_dir_all(husky.parent().unwrap()).unwrap();
        fs::write(
            &husky,
            "#!/bin/sh\nset -e\ngitleaks protect --staged\nbun run typecheck\n",
        )
        .unwrap();

        let first = wire_hooks(&git_paths).unwrap();
        assert_eq!(first, HookWriteOutcome::InjectedHusky(husky.clone()));

        let content_after_first = fs::read_to_string(&husky).unwrap();
        assert!(content_after_first.contains("# txd:stage-guard"));
        assert!(content_after_first.contains("\ngitleaks protect --staged\n"));
        assert!(content_after_first.contains("if ! txd_stage_verified \"typecheck\"; then"));

        let second = wire_hooks(&git_paths).unwrap();
        assert_eq!(second, HookWriteOutcome::AlreadyWired(husky.clone()));
        assert_eq!(fs::read_to_string(&husky).unwrap(), content_after_first);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wire_hooks_preserves_existing_custom_git_hook_and_uninstall_cleans_dbs() {
        let dir = init_temp_git_repo("custom_hook_uninstall");
        let git_paths = GitPaths::resolve(&dir).unwrap();

        // Existing custom .git/hooks/pre-commit (e.g. gitleaks global template) is never clobbered
        let existing_hook = git_paths.common_dir.join("hooks/pre-commit");
        fs::create_dir_all(existing_hook.parent().unwrap()).unwrap();
        fs::write(&existing_hook, "#!/bin/sh\ngitleaks protect --staged\n").unwrap();
        assert_eq!(
            wire_hooks(&git_paths).unwrap(),
            HookWriteOutcome::SkippedExisting(existing_hook.clone())
        );

        // Create pnpm tsserver layout and verify doctor finds it
        let pnpm_ts =
            dir.join("node_modules/.pnpm/typescript@5.9.3/node_modules/typescript/lib/tsserver.js");
        fs::create_dir_all(pnpm_ts.parent().unwrap()).unwrap();
        fs::write(&pnpm_ts, "// stub\n").unwrap();
        assert_eq!(find_tsserver_comprehensive(&dir), Some(pnpm_ts));

        // Create txd state files + slots and verify uninstall removes them cleanly
        let fake_home = make_temp_dir("fake_home_uninstall");
        let slot_dir = fake_home
            .join(".txd/slots")
            .join(repo_hash(&git_paths.worktree_root))
            .join("slot_1");
        fs::create_dir_all(&slot_dir).unwrap();
        fs::write(git_paths.graph_db_path(), "db").unwrap();
        fs::create_dir_all(git_paths.txd_info_dir()).unwrap();
        fs::write(git_paths.shared_db_path(), "shared").unwrap();

        uninstall_with_home(&git_paths, &fake_home).unwrap();
        assert!(!slot_dir.exists());
        assert!(!git_paths.graph_db_path().exists());
        assert!(!git_paths.txd_info_dir().exists());

        let _ = fs::remove_dir_all(&fake_home);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_respects_core_hooks_path_husky_and_ignores_inactive_git_hooks() {
        let dir = init_temp_git_repo("doctor_husky_hookspath");
        let status = Command::new("/usr/bin/git")
            .current_dir(&dir)
            .args(["config", "core.hooksPath", ".husky/_"])
            .status()
            .unwrap();
        assert!(status.success());

        let husky_pc = dir.join(".husky/pre-commit");
        fs::create_dir_all(husky_pc.parent().unwrap()).unwrap();
        fs::write(&husky_pc, "#!/bin/sh\n# txd:stage-guard\n").unwrap();
        // Unwired optional pre-push hook remains informational, not a doctor warning.
        fs::write(dir.join(".husky/pre-push"), "#!/bin/sh\necho push\n").unwrap();

        let git_paths = GitPaths::resolve(&dir).unwrap();
        // Inactive legacy .git/hooks/pre-commit exists and is unwired; Git ignores it under core.hooksPath.
        let inactive = git_paths.common_dir.join("hooks/pre-commit");
        fs::create_dir_all(inactive.parent().unwrap()).unwrap();
        fs::write(&inactive, "#!/bin/sh\necho unwired\n").unwrap();

        let fake_home = make_temp_dir("doctor_fake_home");
        merge_mcp_json(
            &fake_home.join(".gemini/config/mcp_config.json"),
            Path::new("/usr/local/bin/txd"),
        )
        .unwrap();

        let report = run_doctor_with_home(&git_paths, &fake_home);
        let mcp_check = report.checks.iter().find(|c| c.id == "mcp_hooks").unwrap();
        assert_eq!(mcp_check.status, "ok", "unexpected details: {:?}", mcp_check.details);
        assert!(mcp_check.details.iter().any(|d| d.contains("core.hooksPath   : .husky/_")));
        assert!(!mcp_check.details.iter().any(|d| d.contains("unwired hooks")));

        let _ = fs::remove_dir_all(&fake_home);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inject_txd_stage_guard_wraps_subshells_in_parent_shell() {
        let raw = r#"#!/bin/sh
(
  gitleaks protect --staged --verbose
) >"$CHECK_TMP/gitleaks.log" 2>&1 &
PID_GITLEAKS=$!

(
  run_biome check --no-errors-on-unmatched src
) >"$CHECK_TMP/biome.log" 2>&1 &
PID_BIOME=$!

if [ -n "$TC_FILTERS" ]; then
  (
    run_typecheck
  ) >"$CHECK_TMP/typecheck.log" 2>&1 &
  PID_TYPECHECK=$!
fi

(
  bun scripts/run-tests.ts --changed
) >"$CHECK_TMP/tests.log" 2>&1 &
PID_TESTS=$!
"#;
        let injected = inject_txd_stage_guard(raw);
        assert!(injected.contains(">/dev/null 2>&1 && return 0"));
        assert!(injected.contains("if ! txd_stage_verified \"biome-check\"; then\n  (\n    run_biome check"));
        assert!(injected.contains("if [ -n \"$TC_FILTERS\" ] && ! txd_stage_verified \"typecheck\"; then"));
        assert!(injected.contains("if ! txd_stage_verified \"tests:affected\"; then\n  (\n    bun scripts/run-tests.ts --changed\n  )"));
        // gitleaks subshell remains unguarded
        assert!(injected.contains("\n(\n  gitleaks protect --staged --verbose\n) >\"$CHECK_TMP/gitleaks.log\""));
    }
}
