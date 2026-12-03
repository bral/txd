mod bench;
mod cow;
mod daemon;
mod db;
mod git_tree;
mod mcp;
mod spec_index;
mod swarm;
mod warm_ts;
mod warm_vitest;

use daemon::{DaemonRequest, FileEdit, db_path_for_repo, run_daemon, send_request};
use db::StateDb;
use git_tree::install_shims;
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
    let repo_root = parse_repo_flag(&args[2..])?;

    match subcmd {
        "init" => {
            let t0 = Instant::now();
            let db = StateDb::open(&db_path_for_repo(&repo_root))?;
            let (edges, specs) = index_repository(&repo_root, &db)?;
            let exe = env::current_exe().map_err(|e| e.to_string())?;
            let shims_dir = install_shims(&repo_root, &exe)?;
            println!(
                "✔ Attached invisibly in {:.1}ms ({edges} import edges, {specs} spec assertions indexed)",
                t0.elapsed().as_secs_f64() * 1000.0
            );
            println!("  State DB : {}", db_path_for_repo(&repo_root).display());
            println!("  PATH shim: export PATH=\"{}:$PATH\"", shims_dir.display());
            println!(
                "  MCP cmd  : {} mcp --repo {}",
                exe.display(),
                repo_root.display()
            );
        }
        "daemon" => {
            let slots = parse_usize_flag(&args[2..], "--slots").unwrap_or(2);
            run_daemon(&repo_root, slots)?;
        }
        "prepare" => {
            let paths = positional_args(&args[2..]);
            if paths.is_empty() {
                return Err("usage: txd prepare <rel_path>... [--repo <dir>]".to_string());
            }
            let resp = send_request(&repo_root, &DaemonRequest::Prepare { paths })?;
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
            let resp = send_request(
                &repo_root,
                &DaemonRequest::Apply {
                    edits,
                    branch,
                    message,
                    agent_id,
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            if resp.get("ok").and_then(|b| b.as_bool()) != Some(true) {
                std::process::exit(2);
            }
        }
        "shutdown" => {
            let resp = send_request(&repo_root, &DaemonRequest::Shutdown)?;
            println!("{resp}");
        }
        "check-receipt" => {
            let pos = positional_args(&args[2..]);
            let sha = pos.first().ok_or("missing <tree_sha>")?;
            let db_p = db_path_for_repo(&repo_root);
            if !db_p.exists() {
                std::process::exit(1);
            }
            let db = StateDb::open(&db_p)?;
            if !db.has_receipt(sha)? {
                std::process::exit(1);
            }
        }
        "mcp" => {
            mcp::run_mcp_stdio(&repo_root)?;
        }
        "bench" => {
            let exe = env::current_exe().map_err(|e| e.to_string())?;
            let report = bench::run_full_benchmark(&repo_root, &exe)?;
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
        }
        "swarm" => {
            let exe = env::current_exe().map_err(|e| e.to_string())?;
            let slots = parse_usize_flag(&args[2..], "--slots").unwrap_or(6);
            let tiers = if let Some(n) = parse_usize_flag(&args[2..], "--agents") {
                vec![n]
            } else {
                vec![16, 32, 64, 128]
            };
            let report = swarm::run_swarm_stress(&repo_root, &exe, slots, &tiers)?;
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
        }
        _ => {
            print_usage();
            return Err(format!("unknown subcommand: {subcmd}"));
        }
    }
    Ok(())
}

fn parse_repo_flag(args: &[String]) -> Result<PathBuf, String> {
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
        "txd — Zero-Bounce Agentic Inner-Loop Daemon & CoW Slot Governor
Usage:
  txd init     [--repo <dir>]
  txd daemon   [--repo <dir>] [--slots <N>]
  txd prepare  <path>... [--repo <dir>]
  txd apply    --json '[{{ \"path\": \"...\", \"content\": \"...\" }}]' [--branch <name>] [--repo <dir>]
  txd mcp      [--repo <dir>]
  txd bench    [--repo <dir>]
  txd shutdown [--repo <dir>]"
    );
}
