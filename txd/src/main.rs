mod bench;
mod cli_dx;
mod config;
mod cow;
mod daemon;
mod db;
mod git_tree;
mod governor;
mod invariants;
mod mcp;
mod spec_index;
mod swarm;
mod warm_lint;
mod warm_ts;
mod warm_vitest;

use daemon::{DaemonRequest, FileEdit, run_daemon, send_request};
use db::StateDb;
use git_tree::{GitPaths, compute_lockfile_hash, install_shims};
use spec_index::index_repository;
use std::env;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn main() {
    if let Err(err) = try_main() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn try_main() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    if let Some(help_text) = dispatch_help_if_requested(&args)? {
        println!("{help_text}");
        return Ok(());
    }

    let subcmd = args[1].as_str();

    match subcmd {
        "-V" | "--version" => {
            println!("txd {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        "bench" => {
            let raw_repo = parse_raw_repo_dir(&args[2..])?;
            let exe = env::current_exe().map_err(|e| e.to_string())?;
            let report = bench::run_full_benchmark(&raw_repo, &exe)?;
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            return Ok(());
        }
        "swarm" => {
            let raw_repo = parse_raw_repo_dir(&args[2..])?;
            let exe = env::current_exe().map_err(|e| e.to_string())?;
            let slots = parse_usize_flag(&args[2..], "--slots").unwrap_or(6);
            let tiers = if let Some(n) = parse_usize_flag(&args[2..], "--agents") {
                vec![n]
            } else {
                vec![16, 32, 64, 128]
            };
            let report = swarm::run_swarm_stress(&raw_repo, &exe, slots, &tiers)?;
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            return Ok(());
        }
        "clean" if has_flag(&args[2..], "--all") => {
            let maybe_gp = parse_raw_repo_dir(&args[2..])
                .ok()
                .and_then(|d| GitPaths::resolve(&d).ok());
            cli_dx::run_clean(maybe_gp.as_ref(), true)?;
            return Ok(());
        }
        _ => {}
    }

    // All standard commands resolve worktree root + common `.git` dir automatically from `cwd` or `--repo`
    let start_dir = parse_raw_repo_dir(&args[2..])?;
    let git_paths = GitPaths::resolve(&start_dir)?;

    match subcmd {
        "init" => {
            let t0 = Instant::now();
            let db = StateDb::open(&git_paths)?;
            let (edges, specs) = index_repository(&git_paths.worktree_root, &db)?;
            let exe = env::current_exe().map_err(|e| e.to_string())?;
            let shims_dir = install_shims(&git_paths, &exe)?;
            println!(
                "✔ Attached invisibly in {:.1}ms ({edges} import edges, {specs} spec blocks indexed)",
                t0.elapsed().as_secs_f64() * 1000.0
            );
            println!("  Worktree : {}", git_paths.worktree_root.display());
            println!("  Graph DB : {}", git_paths.graph_db_path().display());
            println!("  Shared DB: {}", git_paths.shared_db_path().display());
            println!("  PATH shim: export PATH=\"{}:$PATH\"", shims_dir.display());
            println!("  MCP cmd  : {} mcp", exe.display());

            let init_opts = cli_dx::InitOptions {
                mcp: has_flag(&args[2..], "--mcp"),
                cursor: has_flag(&args[2..], "--cursor"),
                claude: has_flag(&args[2..], "--claude"),
                codex: has_flag(&args[2..], "--codex"),
                antigravity: has_flag(&args[2..], "--antigravity"),
                hooks: has_flag(&args[2..], "--hooks"),
                write: has_flag(&args[2..], "--write"),
            };
            cli_dx::run_init_extensions(&git_paths, &exe, &init_opts)?;
        }
        "doctor" => {
            let report = cli_dx::run_doctor(&git_paths);
            if has_flag(&args[2..], "--json") {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                cli_dx::print_doctor_human(&report);
            }
        }
        "verify" => {
            let staged = has_flag(&args[2..], "--staged");
            let ok = cli_dx::run_verify_cli(&git_paths, staged, has_flag(&args[2..], "--json"))?;
            if !ok {
                std::process::exit(2);
            }
        }
        "status" => {
            let status = cli_dx::collect_status(&git_paths)?;
            if has_flag(&args[2..], "--json") {
                println!("{}", serde_json::to_string_pretty(&status).unwrap());
            } else {
                cli_dx::print_status_human(&status);
            }
        }
        "daemon" => {
            let slots = parse_usize_flag(&args[2..], "--slots");
            run_daemon(&git_paths, slots)?;
        }
        "prepare" => {
            let paths = positional_args(&args[2..]);
            if paths.is_empty() {
                return Err("usage: txd prepare <rel_path>... [--repo <dir>]".to_string());
            }
            let resp = send_request(&git_paths.worktree_root, &DaemonRequest::Prepare { paths })?;
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
        }
        "apply" => {
            let raw_json =
                parse_str_flag(&args[2..], "--json").ok_or("missing --json '<edits>'")?;
            let edits: Vec<FileEdit> =
                serde_json::from_str(&raw_json).map_err(|e| format!("bad --json: {e}"))?;
            let branch = parse_str_flag(&args[2..], "--branch");
            let message = parse_str_flag(&args[2..], "--message");
            let agent_id = parse_str_flag(&args[2..], "--agent-id");
            let dry_run = has_flag(&args[2..], "--dry-run");
            let resp = send_request(
                &git_paths.worktree_root,
                &DaemonRequest::Apply {
                    edits,
                    branch,
                    message,
                    agent_id,
                    dry_run,
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            if resp.get("ok").and_then(|b| b.as_bool()) != Some(true) {
                std::process::exit(2);
            }
        }
        "clean" => {
            cli_dx::run_clean(Some(&git_paths), false)?;
        }
        "uninstall" => {
            cli_dx::run_uninstall(&git_paths)?;
        }
        "shutdown" => {
            let resp = send_request(&git_paths.worktree_root, &DaemonRequest::Shutdown)?;
            println!("{resp}");
        }
        "check-receipt" => {
            let sha = resolve_receipt_tree_sha(&git_paths, &args[2..])?;
            let stage = parse_str_flag(&args[2..], "--stage");
            let db_p = git_paths.shared_db_path();
            if !db_p.exists() {
                std::process::exit(1);
            }
            let db = StateDb::open_shared_only(&db_p)?;
            let lock_sha = compute_lockfile_hash(&git_paths.worktree_root);
            if !db.has_stage_receipt(&sha, &lock_sha, stage.as_deref())? {
                std::process::exit(1);
            }
        }
        "verified-stages" => {
            let sha = resolve_receipt_tree_sha(&git_paths, &args[2..])?;
            let db_p = git_paths.shared_db_path();
            if !db_p.exists() {
                return Ok(());
            }
            let db = StateDb::open_shared_only(&db_p)?;
            let lock_sha = compute_lockfile_hash(&git_paths.worktree_root);
            let stages = db.verified_stages(&sha, &lock_sha)?;
            if !stages.is_empty() {
                println!("{}", stages.join(","));
            }
        }
        "mcp" => {
            mcp::run_mcp_stdio(&git_paths.worktree_root)?;
        }
        _ => {
            eprintln!("{}", general_usage_text());
            return Err(format!("unknown subcommand: {subcmd}"));
        }
    }
    Ok(())
}

fn dispatch_help_if_requested(args: &[String]) -> Result<Option<String>, String> {
    if args.len() < 2 {
        return Ok(Some(general_usage_text()));
    }
    let subcmd = args[1].as_str();
    if matches!(subcmd, "-h" | "--help") {
        return Ok(Some(general_usage_text()));
    }
    if subcmd == "help" {
        if let Some(target) = args.get(2) {
            if let Some(msg) = subcommand_usage_text(target) {
                return Ok(Some(msg.to_string()));
            }
            return Err(format!("unknown subcommand: {target}"));
        }
        return Ok(Some(general_usage_text()));
    }
    if has_help_flag(&args[2..]) {
        if let Some(msg) = subcommand_usage_text(subcmd) {
            return Ok(Some(msg.to_string()));
        }
        return Err(format!("unknown subcommand: {subcmd}"));
    }
    Ok(None)
}

fn has_help_flag(args: &[String]) -> bool {
    const VALUE_FLAGS: &[&str] = &[
        "--json",
        "--message",
        "--branch",
        "--repo",
        "--stage",
        "--agent-id",
        "--slots",
        "--agents",
    ];
    let mut i = 0;
    while i < args.len() {
        let cur = args[i].as_str();
        if cur == "--" {
            break;
        }
        if cur == "-h" || cur == "--help" {
            return true;
        }
        if VALUE_FLAGS.contains(&cur) {
            i += 2;
        } else {
            i += 1;
        }
    }
    false
}

fn subcommand_usage_text(subcmd: &str) -> Option<&'static str> {
    match subcmd {
        "init" => Some(
            "txd init — Index graph, install stealth shims, and wire MCP / Git hooks\n\
Usage: txd init [--mcp] [--cursor] [--claude] [--codex] [--antigravity] [--hooks] [--write] [--repo <dir>]",
        ),
        "doctor" => Some(
            "txd doctor — Check CoW filesystem, Node/tsserver, linters, runner, MCP & active hooks\n\
Usage: txd doctor [--json] [--repo <dir>]",
        ),
        "verify" => Some(
            "txd verify — Verify uncommitted or staged edits inside an isolated CoW slot and mint receipts\n\
Usage: txd verify [--staged] [--json] [--repo <dir>]",
        ),
        "status" => Some(
            "txd status — Inspect daemon state, receipts, and cumulative saved-time metrics\n\
Usage: txd status [--json] [--repo <dir>]",
        ),
        "daemon" => Some(
            "txd daemon — Run the repository background transaction daemon\n\
Usage: txd daemon [--repo <dir>] [--slots <N>]",
        ),
        "prepare" => Some(
            "txd prepare — Return file contents, callers, exported symbols, affected specs & invariants\n\
Usage: txd prepare <rel_path>... [--repo <dir>]",
        ),
        "apply" => Some(
            "txd apply — Validate patches/writes/deletes inside a CoW slot and promote or commit\n\
Usage: txd apply --json '<edits>' [--dry-run] [--branch <name>] [--message <msg>] [--agent-id <id>] [--repo <dir>]",
        ),
        "check-receipt" => Some(
            "txd check-receipt — Exit 0 if a TreeSHA (or --staged index) has a verified receipt for --stage\n\
Usage: txd check-receipt [<tree_sha> | --staged] [--stage <stage>] [--repo <dir>]",
        ),
        "verified-stages" => Some(
            "txd verified-stages — Print comma-separated verified stages for a TreeSHA (or --staged index)\n\
Usage: txd verified-stages [<tree_sha> | --staged] [--repo <dir>]",
        ),
        "clean" => Some(
            "txd clean — Stop daemon(s) and remove cached CoW slot directories\n\
Usage: txd clean [--all] [--repo <dir>]",
        ),
        "uninstall" => Some(
            "txd uninstall — Stop repo daemon and remove slots, graph DB, and stealth .git/info/txd files\n\
Usage: txd uninstall [--repo <dir>]",
        ),
        "mcp" => Some(
            "txd mcp — Run MCP stdio server (2024-11-05 JSON-RPC 2.0, auto-binds from cwd)\n\
Usage: txd mcp [--repo <dir>]",
        ),
        "bench" => Some(
            "txd bench — Run full CoW benchmark and adversarial verification suite\n\
Usage: txd bench [--repo <dir>]",
        ),
        "swarm" => Some(
            "txd swarm — Stress test concurrent agent execution across bounded CoW slots\n\
Usage: txd swarm [--repo <dir>] [--agents <N>] [--slots <K>]",
        ),
        "shutdown" => Some(
            "txd shutdown — Stop the active daemon for a repository cleanly\n\
Usage: txd shutdown [--repo <dir>]",
        ),
        _ => None,
    }
}

fn parse_raw_repo_dir(args: &[String]) -> Result<PathBuf, String> {
    if let Some(p) = parse_str_flag(args, "--repo") {
        Path::new(&p)
            .canonicalize()
            .map_err(|e| format!("invalid --repo {p}: {e}"))
    } else {
        env::current_dir().map_err(|e| e.to_string())
    }
}

fn parse_str_flag(args: &[String], flag: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
        i += 1;
    }
    None
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn parse_usize_flag(args: &[String], flag: &str) -> Option<usize> {
    parse_str_flag(args, flag).and_then(|s| s.parse().ok())
}

fn positional_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i].starts_with("--") {
            i += 2;
        } else {
            out.push(args[i].clone());
            i += 1;
        }
    }
    out
}

fn general_usage_text() -> String {
    format!(
        "txd v{} — Zero-Bounce Agentic Transaction Engine & CoW Slot Governor
Usage:
  txd init            [--mcp] [--cursor] [--claude] [--codex] [--antigravity] [--hooks] [--write] [--repo <dir>]
  txd doctor          [--json] [--repo <dir>]
  txd verify          [--staged] [--json] [--repo <dir>]
  txd status          [--json] [--repo <dir>]
  txd daemon          [--repo <dir>] [--slots <N>]
  txd prepare         <path>... [--repo <dir>]
  txd apply           --json '[...]' [--dry-run] [--branch <name>] [--message <msg>] [--agent-id <id>] [--repo <dir>]
  txd check-receipt   [<tree_sha> | --staged] [--stage <stage>] [--repo <dir>]
  txd verified-stages [<tree_sha> | --staged] [--repo <dir>]
  txd clean           [--all] [--repo <dir>]
  txd uninstall       [--repo <dir>]
  txd mcp             [--repo <dir>]   (auto-detects active git worktree from cwd)
  txd bench           [--repo <dir>]
  txd swarm           [--repo <dir>] [--agents <N>] [--slots <K>]
  txd shutdown        [--repo <dir>]
  txd help            [<subcommand>]",
        env!("CARGO_PKG_VERSION")
    )
}

fn resolve_receipt_tree_sha(git_paths: &GitPaths, args: &[String]) -> Result<String, String> {
    if has_flag(args, "--staged") {
        let out = std::process::Command::new("/usr/bin/git")
            .current_dir(&git_paths.worktree_root)
            .env("GIT_DIR", &git_paths.git_dir)
            .arg("write-tree")
            .output()
            .map_err(|e| format!("git write-tree: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if sha.is_empty() {
            return Err("git write-tree returned empty SHA".to_string());
        }
        return Ok(sha);
    }
    let pos = positional_args(args);
    pos.first()
        .cloned()
        .ok_or_else(|| "missing <tree_sha> (or pass --staged)".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn subcommand_help_short_circuits_before_git_or_daemon_dispatch() {
        for subcmd in [
            "init", "verify", "apply", "prepare", "daemon", "swarm", "bench", "clean", "doctor",
        ] {
            let out = dispatch_help_if_requested(&vec_args(&["txd", subcmd, "--help"]))
                .unwrap()
                .expect("expected help text");
            assert!(out.contains(subcmd), "help output missing {subcmd}: {out}");

            let short = dispatch_help_if_requested(&vec_args(&["txd", subcmd, "-h"]))
                .unwrap()
                .expect("expected -h text");
            assert_eq!(short, out);
        }

        let help_sub = dispatch_help_if_requested(&vec_args(&["txd", "help", "verify"]))
            .unwrap()
            .expect("expected help subcommand text");
        assert!(help_sub.contains("--staged"));

        assert!(
            dispatch_help_if_requested(&vec_args(&["txd", "nonexistent", "--help"])).is_err()
        );
    }

    #[test]
    fn value_flags_do_not_misinterpret_flag_values_as_help() {
        let out = dispatch_help_if_requested(&vec_args(&[
            "txd",
            "apply",
            "--message",
            "--help",
            "--json",
            "[]",
        ]))
        .unwrap();
        assert!(out.is_none());

        let out_short = dispatch_help_if_requested(&vec_args(&[
            "txd",
            "verify",
            "--repo",
            "-h",
        ]))
        .unwrap();
        assert!(out_short.is_none());
    }

    #[test]
    fn resolve_receipt_tree_sha_supports_explicit_sha_and_staged_index() {
        let tmp = std::env::temp_dir().join(format!("txd_main_staged_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("/usr/bin/git")
                    .current_dir(&tmp)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(tmp.join("a.txt"), "hello\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "--no-verify", "-m", "init"]);

        let gp = GitPaths::resolve(&tmp).unwrap();
        assert_eq!(
            resolve_receipt_tree_sha(&gp, &vec_args(&["abc123", "--stage", "typecheck"])).unwrap(),
            "abc123"
        );
        let staged = resolve_receipt_tree_sha(&gp, &vec_args(&["--staged"])).unwrap();
        assert_eq!(staged.len(), 40);
        assert!(resolve_receipt_tree_sha(&gp, &vec_args(&["--stage", "typecheck"])).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
