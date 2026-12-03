mod bench;
mod cli_dx;
mod config;
mod cow;
mod daemon;
mod db;
mod git_tree;
mod invariants;
mod mcp;
mod spec_index;
mod swarm;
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
    if args.len() < 2 {
        print_usage();
        return Ok(());
    }

    let subcmd = args[1].as_str();

    match subcmd {
        "-h" | "--help" => {
            print_usage();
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
            let ok = cli_dx::run_verify_cli(&git_paths, has_flag(&args[2..], "--json"))?;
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
            let slots = parse_usize_flag(&args[2..], "--slots").unwrap_or(2);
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
            let resp = if dry_run {
                cli_dx::send_apply_dry_run(
                    &git_paths.worktree_root,
                    edits,
                    branch,
                    message,
                    agent_id,
                )?
            } else {
                send_request(
                    &git_paths.worktree_root,
                    &DaemonRequest::Apply {
                        edits,
                        branch,
                        message,
                        agent_id,
                    },
                )?
            };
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
            let pos = positional_args(&args[2..]);
            let sha = pos.first().ok_or("missing <tree_sha>")?;
            let stage = parse_str_flag(&args[2..], "--stage");
            let db_p = git_paths.shared_db_path();
            if !db_p.exists() {
                std::process::exit(1);
            }
            let db = StateDb::open_shared_only(&db_p)?;
            let lock_sha = compute_lockfile_hash(&git_paths.worktree_root);
            if !db.has_stage_receipt(sha, &lock_sha, stage.as_deref())? {
                std::process::exit(1);
            }
        }
        "verified-stages" => {
            let pos = positional_args(&args[2..]);
            let sha = pos.first().ok_or("missing <tree_sha>")?;
            let db_p = git_paths.shared_db_path();
            if !db_p.exists() {
                return Ok(());
            }
            let db = StateDb::open_shared_only(&db_p)?;
            let lock_sha = compute_lockfile_hash(&git_paths.worktree_root);
            let stages = db.verified_stages(sha, &lock_sha)?;
            if !stages.is_empty() {
                println!("{}", stages.join(","));
            }
        }
        "mcp" => {
            mcp::run_mcp_stdio(&git_paths.worktree_root)?;
        }
        _ => {
            print_usage();
            return Err(format!("unknown subcommand: {subcmd}"));
        }
    }
    Ok(())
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

fn print_usage() {
    eprintln!(
        "txd v{} — Zero-Bounce Agentic Transaction Engine & CoW Slot Governor
Usage:
  txd init            [--mcp] [--cursor] [--claude] [--codex] [--hooks] [--write] [--repo <dir>]
  txd doctor          [--json] [--repo <dir>]
  txd verify          [--json] [--repo <dir>]
  txd status          [--json] [--repo <dir>]
  txd daemon          [--repo <dir>] [--slots <N>]
  txd prepare         <path>... [--repo <dir>]
  txd apply           --json '[...]' [--dry-run] [--branch <name>] [--message <msg>] [--agent-id <id>] [--repo <dir>]
  txd check-receipt   <tree_sha> [--stage <stage>] [--repo <dir>]
  txd verified-stages <tree_sha> [--repo <dir>]
  txd clean           [--all] [--repo <dir>]
  txd uninstall       [--repo <dir>]
  txd mcp             [--repo <dir>]   (auto-detects active git worktree from cwd)
  txd bench           [--repo <dir>]
  txd swarm           [--repo <dir>] [--agents <N>] [--slots <K>]
  txd shutdown        [--repo <dir>]",
        env!("CARGO_PKG_VERSION")
    );
}
