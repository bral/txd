use crate::cow::clone_path_cow;
use crate::daemon::{
    ApplyResponse, DaemonRequest, FileEdit, PrepareResponse, send_request, sock_path_for_repo,
};
use crate::db::StateDb;
use crate::git_tree::install_shims;
use crate::spec_index::index_repository;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Serialize)]
pub struct BenchReport {
    pub prepare_ms: f64,
    pub prepare_transitive_specs: Vec<String>,
    pub ssi_conflict_detected: bool,
    pub guardrail_reject_ms: f64,
    pub type_error_reject_ms: f64,
    pub legacy_single_pass_ms: f64,
    pub legacy_with_one_bounce_ms: f64,
    pub txd_apply_ms: f64,
    pub txd_format_ms: f64,
    pub txd_typecheck_ms: f64,
    pub txd_specs_ms: f64,
    pub txd_shimmed_commit_ms: f64,
    pub txd_total_inner_loop_ms: f64,
    pub speedup_vs_single_pass: f64,
    pub speedup_vs_one_bounce: f64,
    pub unisolated_parallel_failures: usize,
    pub txd_parallel_4_agents_ms: f64,
    pub txd_parallel_passed: usize,
    pub unverified_edit_blocked_by_husky: bool,
}

pub fn run_full_benchmark(input_repo: &Path, txd_bin: &Path) -> Result<BenchReport, String> {
    // Ensure dependencies exist if running from a fresh git clone
    if input_repo.join("package.json").exists() && !input_repo.join("node_modules").exists() {
        eprintln!("[bench] hydrating node_modules in {}...", input_repo.display());
        let installer = if Command::new("bun").arg("--version").output().is_ok() {
            ("bun", vec!["install"])
        } else {
            ("npm", vec!["install"])
        };
        run_checked(input_repo, installer.0, &installer.1)?;
    }

    // If `input_repo` is a tracked fixture subfolder without its own `.git` directory,
    // materialize an isolated standalone Git repo via APFS CoW so benchmarks never touch parent git.
    let (bench_repo, scratch_cleanup): (PathBuf, Option<PathBuf>) =
        if input_repo.join(".git").is_dir() {
            (input_repo.to_path_buf(), None)
        } else {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            let scratch = PathBuf::from(home).join(format!(".txd/bench_run_{}", std::process::id()));
            clone_path_cow(input_repo, &scratch).map_err(|e| format!("clone fixture: {e}"))?;
            run_checked(&scratch, "/usr/bin/git", &["init", "-q"])?;
            run_checked(&scratch, "/usr/bin/git", &["config", "user.email", "bench@txd.local"])?;
            run_checked(&scratch, "/usr/bin/git", &["config", "user.name", "txd bench"])?;
            if scratch.join(".husky").is_dir() {
                run_checked(&scratch, "/usr/bin/git", &["config", "core.hooksPath", ".husky"])?;
            }
            run_checked(&scratch, "/usr/bin/git", &["add", "-A"])?;
            let out = Command::new("/usr/bin/git")
                .current_dir(&scratch)
                .env("GIT_CONFIG_PARAMETERS", "'core.hooksPath=/dev/null'")
                .args(["commit", "-q", "-m", "chore: benchmark fixture baseline"])
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err("failed to commit benchmark fixture baseline".to_string());
            }
            (scratch.canonicalize().map_err(|e| e.to_string())?, Some(scratch))
        };

    let repo_root = bench_repo.as_path();
    let db_path = repo_root.join(".git/info/txd/index.sqlite");
    let db = StateDb::open(&db_path)?;
    index_repository(repo_root, &db)?;
    let shims_dir = install_shims(repo_root, txd_bin)?;
    let git_shim = shims_dir.join("git");

    reset_repo_clean(repo_root)?;
    let baseline_head = git_rev_parse_head(repo_root)?;

    let sock = sock_path_for_repo(repo_root);
    if sock.exists() {
        let _ = send_request(repo_root, &DaemonRequest::Shutdown);
        std::thread::sleep(Duration::from_millis(150));
    }

    let mut daemon_child = Command::new(txd_bin)
        .args([
            "daemon",
            "--repo",
            &repo_root.to_string_lossy(),
            "--slots",
            "2",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("spawn daemon: {e}"))?;

    let boot_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if sock.exists() && send_request(repo_root, &DaemonRequest::Ping).is_ok() {
            break;
        }
        if Instant::now() > boot_deadline {
            let _ = daemon_child.kill();
            if let Some(sc) = &scratch_cleanup {
                let _ = fs::remove_dir_all(sc);
            }
            return Err("daemon failed to become ready within 15s".to_string());
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    let result = execute_scenarios(repo_root, &git_shim, &baseline_head);

    let _ = send_request(repo_root, &DaemonRequest::Shutdown);
    let _ = daemon_child.wait();
    if let Some(sc) = scratch_cleanup {
        let _ = fs::remove_dir_all(&sc);
        // Also clean up ephemeral bench slots
        let _ = fs::remove_dir_all(crate::daemon::slots_root_for_repo(repo_root));
    } else {
        let _ = reset_to_commit(repo_root, &baseline_head);
    }

    result
}

fn execute_scenarios(
    repo_root: &Path,
    git_shim: &Path,
    baseline_head: &str,
) -> Result<BenchReport, String> {
    // -------------------------------------------------------------------------
    // SCENARIO 1: Pre-Flight Contract & Transitive Spec Discovery + Live SSI Lock
    // -------------------------------------------------------------------------
    let _ = send_request(
        repo_root,
        &DaemonRequest::LockSymbol {
            path: "src/billing/discount.ts".to_string(),
            symbol: "computeDiscountCents".to_string(),
            agent_id: "agent-alpha".to_string(),
        },
    )?;
    let ssi_try = send_request(
        repo_root,
        &DaemonRequest::LockSymbol {
            path: "src/billing/discount.ts".to_string(),
            symbol: "computeDiscountCents".to_string(),
            agent_id: "agent-beta".to_string(),
        },
    )?;
    let ssi_conflict_detected = ssi_try["acquired"] == serde_json::json!(false);
    assert!(ssi_conflict_detected, "SSI lock must detect colliding agent");

    let prep_val = send_request(
        repo_root,
        &DaemonRequest::Prepare {
            paths: vec!["src/billing/discount.ts".to_string()],
        },
    )?;
    let prep: PrepareResponse = serde_json::from_value(prep_val).map_err(|e| e.to_string())?;
    // Must find BOTH direct `tests/discount.spec.ts` AND transitive `tests/checkout.spec.ts`!
    assert!(
        prep.affected_specs.contains(&"tests/discount.spec.ts".to_string())
            && prep.affected_specs.contains(&"tests/checkout.spec.ts".to_string()),
        "Transitive reverse-import cone failed: {:?}",
        prep.affected_specs
    );
    let _ = send_request(
        repo_root,
        &DaemonRequest::ReleaseLocks {
            agent_id: "agent-alpha".to_string(),
        },
    )?;

    // -------------------------------------------------------------------------
    // SCENARIO 2: Instant Guardrail & Warm tsserver Rejection (Zero Working-Tree Pollution)
    // -------------------------------------------------------------------------
    let g_val = send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/billing/discount.ts".to_string(),
                content: "import { openLedgerDb } from '../db/client.js';\nexport const x = 1;\n"
                    .to_string(),
            }],
            branch: None,
            message: None,
            agent_id: None,
        },
    )?;
    let g_resp: ApplyResponse = serde_json::from_value(g_val).map_err(|e| e.to_string())?;
    assert!(!g_resp.ok && g_resp.stage_failed.as_deref() == Some("guardrails"));
    let guardrail_reject_ms = g_resp.timings.total_ms;

    let ts_val = send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/billing/discount.ts".to_string(),
                content: "export function computeDiscountCents(x: string): string { return x; }\n"
                    .to_string(),
            }],
            branch: None,
            message: None,
            agent_id: None,
        },
    )?;
    let ts_resp: ApplyResponse = serde_json::from_value(ts_val).map_err(|e| e.to_string())?;
    assert!(
        !ts_resp.ok && ts_resp.stage_failed.as_deref() == Some("typecheck"),
        "Warm tsserver must catch broken caller in checkout.ts!"
    );
    let type_error_reject_ms = ts_resp.timings.total_ms;

    // -------------------------------------------------------------------------
    // SCENARIO 3: Head-to-Head Stopwatch — Legacy Loop vs. `txd` Zero-Bounce Loop
    // -------------------------------------------------------------------------
    let original_discount =
        fs::read_to_string(repo_root.join("src/billing/discount.ts")).map_err(|e| e.to_string())?;

    // Deliberately messy formatting (bad indentation, extra spaces) to test write-time Biome auto-fix
    let messy_valid_edit = format!(
        "{original_discount}\nexport   function   computeLoyaltyBonusCents(subtotalCents:number):number{{\n    if(subtotalCents<=0){{return 0;}}\n  return Math.floor(subtotalCents * 0.05);\n}}\n"
    );

    // 3A. Measure Legacy Cold Workflow:
    //   1) Agent writes messy code -> runs `biome check` (fails!) -> runs `biome check --write`
    //   2) Agent runs `tsc --noEmit` + `vitest run` to verify
    //   3) Agent runs `git add` + `git commit` (which triggers `.husky/pre-commit` re-running all 3!)
    let leg_bounce_t0 = Instant::now();
    fs::write(repo_root.join("src/billing/discount.ts"), &messy_valid_edit)
        .map_err(|e| e.to_string())?;
    // Failed lint check + fix bounce
    let _ = Command::new("biome")
        .current_dir(repo_root)
        .args(["check", "src", "tests"])
        .output();
    let _ = Command::new("biome")
        .current_dir(repo_root)
        .args(["check", "--write", "src", "tests"])
        .output();
    // Single-pass verification timer starts after format fix:
    let leg_single_t0 = Instant::now();
    run_checked(repo_root, "./node_modules/.bin/tsc", &["--noEmit"])?;
    run_checked(repo_root, "./node_modules/.bin/vitest", &["run", "--silent"])?;
    run_checked(repo_root, "/usr/bin/git", &["add", "src/billing/discount.ts"])?;
    run_checked(
        repo_root,
        "/usr/bin/git",
        &["commit", "-m", "feat: legacy loyalty bonus"],
    )?;
    let legacy_single_pass_ms = leg_single_t0.elapsed().as_secs_f64() * 1000.0;
    // Add realistic 1-bounce failed spec/lint run (one extra cold vitest + tsc pass before fix)
    let bounce_extra_t0 = Instant::now();
    run_checked(repo_root, "./node_modules/.bin/tsc", &["--noEmit"])?;
    run_checked(repo_root, "./node_modules/.bin/vitest", &["run", "--silent"])?;
    let legacy_with_one_bounce_ms =
        leg_bounce_t0.elapsed().as_secs_f64() * 1000.0 + bounce_extra_t0.elapsed().as_secs_f64() * 1000.0;

    // Reset repo back to exact baseline before measuring `txd`!
    reset_to_commit(repo_root, baseline_head)?;

    // 3B. Measure `txd` Atomic Inner Loop on the EXACT same messy input:
    let txd_total_t0 = Instant::now();
    let apply_val = send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/billing/discount.ts".to_string(),
                content: messy_valid_edit.clone(),
            }],
            branch: None,
            message: None,
            agent_id: Some("casey-agent".to_string()),
        },
    )?;
    let apply_resp: ApplyResponse = serde_json::from_value(apply_val).map_err(|e| e.to_string())?;
    assert!(apply_resp.ok, "txd apply failed: {:?}", apply_resp.errors);

    let commit_t0 = Instant::now();
    run_checked(repo_root, "/usr/bin/git", &["add", "src/billing/discount.ts"])?;
    run_checked(
        repo_root,
        &git_shim.to_string_lossy(),
        &["commit", "-m", "feat: txd verified loyalty bonus"],
    )?;
    let txd_shimmed_commit_ms = commit_t0.elapsed().as_secs_f64() * 1000.0;
    let txd_total_inner_loop_ms = txd_total_t0.elapsed().as_secs_f64() * 1000.0;

    reset_to_commit(repo_root, baseline_head)?;

    // -------------------------------------------------------------------------
    // SCENARIO 4: 4 Concurrent DB-Mutating Agents Torture Test (Bran's Crash vs txd)
    // -------------------------------------------------------------------------
    // 4A. Unisolated shared SQLite DB: 4 concurrent processes running checkout + stripe integration specs
    let mut raw_procs = Vec::new();
    for _ in 0..4 {
        raw_procs.push(
            Command::new("./node_modules/.bin/vitest")
                .current_dir(repo_root)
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
    let mut unisolated_parallel_failures = 0usize;
    for mut p in raw_procs {
        let st = p.wait().map_err(|e| e.to_string())?;
        if !st.success() {
            unisolated_parallel_failures += 1;
        }
    }

    // 4B. `txd`: 4 concurrent threads each modifying checkout/webhook files & running stateful DB specs
    // simultaneously onto 4 isolated Git branches (`agent/parallel-1..4`)!
    let base_checkout =
        fs::read_to_string(repo_root.join("src/orders/checkout.ts")).map_err(|e| e.to_string())?;
    let par_t0 = Instant::now();
    let mut handles = Vec::new();
    for idx in 1..=4usize {
        let rr = repo_root.to_path_buf();
        let edited = format!(
            "{base_checkout}\nexport const PARALLEL_AGENT_TAG_{idx} = 'agent-{idx}';\n"
        );
        handles.push(std::thread::spawn(move || {
            let val = send_request(
                &rr,
                &DaemonRequest::Apply {
                    edits: vec![FileEdit {
                        path: "src/orders/checkout.ts".to_string(),
                        content: edited,
                    }],
                    branch: Some(format!("agent/parallel-{idx}")),
                    message: Some(format!("feat: parallel agent {idx} checkout enhancement")),
                    agent_id: Some(format!("isaac-agent-{idx}")),
                },
            )?;
            serde_json::from_value::<ApplyResponse>(val).map_err(|e| e.to_string())
        }));
    }

    let mut txd_parallel_passed = 0usize;
    for h in handles {
        let r = h.join().map_err(|_| "parallel thread panicked".to_string())??;
        if r.ok && r.commit_sha.is_some() {
            txd_parallel_passed += 1;
        }
    }
    let txd_parallel_4_agents_ms = par_t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(txd_parallel_passed, 4, "All 4 parallel txd agents must pass!");

    // Verify working tree in live repo remained 100% clean during 4 parallel branch commits!
    let wt_status = Command::new("/usr/bin/git")
        .current_dir(repo_root)
        .args(["status", "--porcelain"])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        wt_status.stdout.is_empty(),
        "Live working tree must remain untouched during parallel branch commits!"
    );

    // Clean up created benchmark branches
    for idx in 1..=4usize {
        let _ = Command::new("/usr/bin/git")
            .current_dir(repo_root)
            .args(["branch", "-D", &format!("agent/parallel-{idx}")])
            .output();
    }

    // -------------------------------------------------------------------------
    // SCENARIO 5: Security Proof — Unverified Direct Edit MUST Still Trigger Husky!
    // -------------------------------------------------------------------------
    fs::write(
        repo_root.join("src/billing/tax.ts"),
        "export const brokenType: number = 'unverified-direct-edit';\n",
    )
    .map_err(|e| e.to_string())?;
    run_checked(repo_root, "/usr/bin/git", &["add", "src/billing/tax.ts"])?;
    let unverified_commit = Command::new(git_shim)
        .current_dir(repo_root)
        .args(["commit", "-m", "should be blocked by husky"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?;
    let unverified_edit_blocked_by_husky = !unverified_commit.success();
    assert!(
        unverified_edit_blocked_by_husky,
        "Unverified TreeSHA must NOT bypass Husky pre-commit!"
    );

    reset_to_commit(repo_root, baseline_head)?;

    Ok(BenchReport {
        prepare_ms: prep.elapsed_ms,
        prepare_transitive_specs: prep.affected_specs,
        ssi_conflict_detected,
        guardrail_reject_ms,
        type_error_reject_ms,
        legacy_single_pass_ms,
        legacy_with_one_bounce_ms,
        txd_apply_ms: apply_resp.timings.total_ms,
        txd_format_ms: apply_resp.timings.format_ms,
        txd_typecheck_ms: apply_resp.timings.typecheck_ms,
        txd_specs_ms: apply_resp.timings.specs_ms,
        txd_shimmed_commit_ms,
        txd_total_inner_loop_ms,
        speedup_vs_single_pass: legacy_single_pass_ms / txd_total_inner_loop_ms,
        speedup_vs_one_bounce: legacy_with_one_bounce_ms / txd_total_inner_loop_ms,
        unisolated_parallel_failures,
        txd_parallel_4_agents_ms,
        txd_parallel_passed,
        unverified_edit_blocked_by_husky,
    })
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

fn git_rev_parse_head(repo_root: &Path) -> Result<String, String> {
    let out = Command::new("/usr/bin/git")
        .current_dir(repo_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn reset_repo_clean(repo_root: &Path) -> Result<(), String> {
    run_checked(repo_root, "/usr/bin/git", &["reset", "--hard", "HEAD"])?;
    run_checked(repo_root, "/usr/bin/git", &["clean", "-fd"])?;
    Ok(())
}

fn reset_to_commit(repo_root: &Path, commit: &str) -> Result<(), String> {
    run_checked(repo_root, "/usr/bin/git", &["reset", "--hard", commit])?;
    run_checked(repo_root, "/usr/bin/git", &["clean", "-fd"])?;
    Ok(())
}
