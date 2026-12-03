use crate::cow::clone_path_cow;
use crate::daemon::{
    ApplyResponse, DaemonRequest, FileEdit, send_request, slots_root_for_repo, sock_path_for_repo,
};
use crate::db::StateDb;
use crate::git_tree::{GitPaths, install_shims};
use crate::spec_index::index_repository;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

#[derive(Debug, Serialize)]
pub struct TierMetrics {
    pub concurrent_agents: usize,
    pub warm_slots: usize,
    pub passed: usize,
    pub failed: usize,
    pub branches_verified_in_git: usize,
    pub wall_clock_ms: f64,
    pub throughput_agents_per_sec: f64,
    pub throughput_per_min: f64,
    pub p50_agent_ms: f64,
    pub p95_agent_ms: f64,
    pub max_agent_ms: f64,
    pub daemon_tree_rss_mb: f64,
    pub sequential_legacy_equiv_ms: f64,
    pub effective_speedup_vs_serial: f64,
}

#[derive(Debug, Serialize)]
pub struct SwarmReport {
    pub raw_unisolated_16_agents_wall_ms: f64,
    pub raw_unisolated_16_passed: usize,
    pub raw_unisolated_16_crashed: usize,
    pub single_legacy_pass_ms: f64,
    pub tiers: Vec<TierMetrics>,
    pub working_tree_stayed_clean: bool,
}

pub fn run_swarm_stress(
    input_repo: &Path,
    txd_bin: &Path,
    slot_count: usize,
    tier_counts: &[usize],
) -> Result<SwarmReport, String> {
    if input_repo.join("package.json").exists() && !input_repo.join("node_modules").exists() {
        run_checked(input_repo, "bun", &["install"])?;
    }

    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let scratch = PathBuf::from(home).join(format!(".txd/swarm_run_{}", std::process::id()));
    clone_path_cow(input_repo, &scratch).map_err(|e| format!("clone fixture: {e}"))?;
    if !scratch.join(".git").is_dir() {
        run_checked(&scratch, "/usr/bin/git", &["init", "-q"])?;
    }
    run_checked(
        &scratch,
        "/usr/bin/git",
        &["config", "user.email", "swarm@txd.local"],
    )?;
    run_checked(&scratch, "/usr/bin/git", &["config", "user.name", "txd swarm"])?;
    if scratch.join(".husky").is_dir() {
        run_checked(&scratch, "/usr/bin/git", &["config", "core.hooksPath", ".husky"])?;
    }
    run_checked(&scratch, "/usr/bin/git", &["add", "-A"])?;
    let _ = Command::new("/usr/bin/git")
        .current_dir(&scratch)
        .env("GIT_CONFIG_PARAMETERS", "'core.hooksPath=/dev/null'")
        .args(["commit", "-q", "-m", "chore: swarm baseline"])
        .output();

    let repo_root = scratch.canonicalize().map_err(|e| e.to_string())?;
    let git_paths = GitPaths::resolve(&repo_root)?;
    let db = StateDb::open(&git_paths)?;
    index_repository(&repo_root, &db)?;
    install_shims(&git_paths, txd_bin)?;

    // 1. Measure 1 single legacy pass (`biome` + `tsc` + `vitest` + `.husky` commit) for serial baseline
    let single_legacy_pass_ms = measure_single_legacy_pass(&repo_root)?;

    // 2. Run 16 unisolated concurrent agents directly (`vitest run` sharing SQLite + cold Node processes)
    let raw_t0 = Instant::now();
    let mut raw_children = Vec::new();
    for _ in 0..16 {
        raw_children.push(
            Command::new("./node_modules/.bin/vitest")
                .current_dir(&repo_root)
                .args([
                    "run",
                    "tests/checkout.spec.ts",
                    "tests/stripe.spec.ts",
                    "--silent",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| e.to_string())?,
        );
    }
    let mut raw_passed = 0usize;
    let mut raw_crashed = 0usize;
    for mut c in raw_children {
        if c.wait().map(|s| s.success()).unwrap_or(false) {
            raw_passed += 1;
        } else {
            raw_crashed += 1;
        }
    }
    let raw_unisolated_16_agents_wall_ms = raw_t0.elapsed().as_secs_f64() * 1000.0;
    let _ = fs::remove_dir_all(repo_root.join("data"));

    // 3. Boot `txd daemon` with `slot_count` warm CoW slots
    let sock = sock_path_for_repo(&repo_root);
    let mut daemon_child = Command::new(txd_bin)
        .args([
            "daemon",
            "--repo",
            &repo_root.to_string_lossy(),
            "--slots",
            &slot_count.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("spawn daemon: {e}"))?;
    let daemon_pid = daemon_child.id();

    let deadline = Instant::now() + Duration::from_secs(25);
    while !(sock.exists() && send_request(&repo_root, &DaemonRequest::Ping).is_ok()) {
        if Instant::now() > deadline {
            let _ = daemon_child.kill();
            let _ = fs::remove_dir_all(&scratch);
            return Err("daemon timed out warming slots".to_string());
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    // Load the 6 target source templates for heterogeneous mixed-module agent tasks
    let targets: Vec<(String, String)> = [
        "src/orders/checkout.ts",
        "src/webhooks/stripe.ts",
        "src/billing/discount.ts",
        "src/billing/tax.ts",
        "src/auth/permissions.ts",
        "src/usage/metering.ts",
    ]
    .iter()
    .map(|rel| {
        let content = fs::read_to_string(repo_root.join(rel)).unwrap_or_default();
        (rel.to_string(), content)
    })
    .collect();

    let mut tiers = Vec::new();
    for &n_agents in tier_counts {
        eprintln!("[swarm] firing {n_agents} simultaneous agents across {slot_count} warm slots...");
        let barrier = Arc::new(Barrier::new(n_agents + 1));
        let mut handles = Vec::with_capacity(n_agents);

        for agent_idx in 1..=n_agents {
            let b = Arc::clone(&barrier);
            let rr = repo_root.clone();
            let (rel_path, base_src) = targets[(agent_idx - 1) % targets.len()].clone();
            let branch_name = format!("swarm/n{n_agents}/agent-{agent_idx:03}");
            // Intentionally unformatted TypeScript export to exercise Biome + tsserver + Vitest + Git commit-tree
            let mutated = format!(
                "{base_src}\nexport   function   swarmHelper_{n_agents}_{agent_idx}(v:number):number{{  return v + {agent_idx};  }}\n"
            );

            handles.push(std::thread::spawn(move || {
                b.wait();
                let t0 = Instant::now();
                let val = send_request(
                    &rr,
                    &DaemonRequest::Apply {
                        edits: vec![FileEdit {
                            path: rel_path,
                            content: Some(mutated),
                            ..Default::default()
                        }],
                        branch: Some(branch_name),
                        message: Some(format!("feat(swarm): agent {agent_idx}/{n_agents}")),
                        agent_id: Some(format!("swarm-{n_agents}-{agent_idx}")),
                        dry_run: false,
                    },
                )?;
                let resp: ApplyResponse =
                    serde_json::from_value(val).map_err(|e| e.to_string())?;
                let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
                Ok::<(ApplyResponse, f64), String>((resp, elapsed))
            }));
        }

        // Release all `n_agents` threads on the exact same nanosecond!
        barrier.wait();
        let wall_t0 = Instant::now();

        let mut passed = 0usize;
        let mut failed = 0usize;
        let mut latencies = Vec::with_capacity(n_agents);

        for h in handles {
            match h.join().map_err(|_| "swarm worker panicked".to_string())? {
                Ok((resp, ms)) => {
                    latencies.push(ms);
                    if resp.ok && resp.commit_sha.is_some() {
                        passed += 1;
                    } else {
                        eprintln!("[swarm] agent failure: {:?}", resp.errors);
                        failed += 1;
                    }
                }
                Err(e) => {
                    eprintln!("[swarm] rpc error: {e}");
                    failed += 1;
                }
            }
        }
        let wall_clock_ms = wall_t0.elapsed().as_secs_f64() * 1000.0;
        let daemon_tree_rss_mb = measure_process_tree_rss_mb(daemon_pid);

        // Verify all `n_agents` Git branches exist in `.git/refs/heads/swarm/n<N>/`
        let br_out = Command::new("/usr/bin/git")
            .current_dir(&repo_root)
            .args(["for-each-ref", &format!("refs/heads/swarm/n{n_agents}/"), "--format=%(refname)"])
            .output()
            .map_err(|e| e.to_string())?;
        let branches_verified_in_git = String::from_utf8_lossy(&br_out.stdout).lines().count();

        latencies.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = percentile(&latencies, 0.50);
        let p95 = percentile(&latencies, 0.95);
        let max_ms = latencies.last().copied().unwrap_or(0.0);
        let throughput_sec = (passed as f64) / (wall_clock_ms / 1000.0);
        let seq_equiv = single_legacy_pass_ms * (n_agents as f64);

        tiers.push(TierMetrics {
            concurrent_agents: n_agents,
            warm_slots: slot_count,
            passed,
            failed,
            branches_verified_in_git,
            wall_clock_ms,
            throughput_agents_per_sec: throughput_sec,
            throughput_per_min: throughput_sec * 60.0,
            p50_agent_ms: p50,
            p95_agent_ms: p95,
            max_agent_ms: max_ms,
            daemon_tree_rss_mb,
            sequential_legacy_equiv_ms: seq_equiv,
            effective_speedup_vs_serial: seq_equiv / wall_clock_ms,
        });
    }

    let wt_out = Command::new("/usr/bin/git")
        .current_dir(&repo_root)
        .args(["status", "--porcelain"])
        .output()
        .map_err(|e| e.to_string())?;
    let working_tree_stayed_clean = wt_out.stdout.is_empty();

    let _ = send_request(&repo_root, &DaemonRequest::Shutdown);
    let _ = daemon_child.wait();
    let _ = fs::remove_dir_all(slots_root_for_repo(&repo_root));
    let _ = fs::remove_dir_all(&scratch);

    Ok(SwarmReport {
        raw_unisolated_16_agents_wall_ms,
        raw_unisolated_16_passed: raw_passed,
        raw_unisolated_16_crashed: raw_crashed,
        single_legacy_pass_ms,
        tiers,
        working_tree_stayed_clean,
    })
}

fn measure_single_legacy_pass(repo_root: &Path) -> Result<f64, String> {
    let head = git_head(repo_root)?;
    let tax_path = repo_root.join("src/billing/tax.ts");
    let orig = fs::read_to_string(&tax_path).map_err(|e| e.to_string())?;
    fs::write(&tax_path, format!("{orig}\nexport const LEGACY_PROBE = 1;\n"))
        .map_err(|e| e.to_string())?;

    let t0 = Instant::now();
    run_checked(repo_root, "biome", &["check", "--write", "src", "tests"])?;
    run_checked(repo_root, "./node_modules/.bin/tsc", &["--noEmit"])?;
    run_checked(repo_root, "./node_modules/.bin/vitest", &["run", "--silent"])?;
    run_checked(repo_root, "/usr/bin/git", &["add", "src/billing/tax.ts"])?;
    run_checked(
        repo_root,
        "/usr/bin/git",
        &["commit", "-q", "-m", "chore: legacy probe"],
    )?;
    let ms = t0.elapsed().as_secs_f64() * 1000.0;

    run_checked(repo_root, "/usr/bin/git", &["reset", "--hard", &head])?;
    let _ = fs::remove_dir_all(repo_root.join("data"));
    Ok(ms)
}

fn measure_process_tree_rss_mb(daemon_pid: u32) -> f64 {
    let out = match Command::new("ps").args(["-axo", "pid=,ppid=,rss="]).output() {
        Ok(o) => o,
        Err(_) => return 0.0,
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut rows: Vec<(u32, u32, u64)> = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 3 {
            if let (Ok(pid), Ok(ppid), Ok(rss_kb)) = (
                parts[0].parse::<u32>(),
                parts[1].parse::<u32>(),
                parts[2].parse::<u64>(),
            ) {
                rows.push((pid, ppid, rss_kb));
            }
        }
    }

    let mut pids = std::collections::BTreeSet::new();
    pids.insert(daemon_pid);
    loop {
        let before = pids.len();
        for &(pid, ppid, _) in &rows {
            if pids.contains(&ppid) {
                pids.insert(pid);
            }
        }
        if pids.len() == before {
            break;
        }
    }

    let total_kb: u64 = rows
        .into_iter()
        .filter(|(pid, _, _)| pids.contains(pid))
        .map(|(_, _, rss)| rss)
        .sum();
    (total_kb as f64) / 1024.0
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn git_head(repo_root: &Path) -> Result<String, String> {
    let out = Command::new("/usr/bin/git")
        .current_dir(repo_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run_checked(cwd: &Path, bin: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(bin)
        .current_dir(cwd)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("exec {bin}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{bin} {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}
