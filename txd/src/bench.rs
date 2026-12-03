use crate::cow::clone_path_cow;
use crate::daemon::{
    ApplyResponse, DaemonRequest, FileEdit, HunkPatch, PrepareResponse, StatusResponse,
    send_request, slots_root_for_repo, sock_path_for_repo,
};
use crate::db::StateDb;
use crate::git_tree::{GitPaths, install_shims};
use crate::spec_index::index_repository;
use serde::Serialize;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

#[derive(Debug, Serialize)]
pub struct BenchReport {
    pub prepare_ms: f64,
    pub prepare_transitive_specs: Vec<String>,
    pub ssi_conflict_detected: bool,
    pub guardrail_reject_ms: f64,
    pub type_error_reject_ms: f64,
    pub delete_importer_caught: bool,
    pub hunk_patch_and_rename_passed: bool,
    pub chained_uncommitted_apply_passed: bool,
    pub worktree_git_file_passed: bool,
    pub divergent_worktree_graph_isolated: bool,
    pub safety_hook_still_ran_with_receipt: bool,
    pub legacy_single_pass_ms: f64,
    pub legacy_with_one_bounce_ms: f64,
    pub txd_apply_ms: f64,
    pub txd_lint_ms: f64,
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
    pub path_traversal_blocked: bool,
    pub fuzzy_hunk_whitespace_passed: bool,
    pub dry_run_left_repo_clean: bool,
    pub verify_worktree_minted_receipt: bool,
    pub cold_start_stampede_safe: bool,
    pub timeout_kills_infinite_loop: bool,
}

pub fn run_full_benchmark(input_repo: &Path, txd_bin: &Path) -> Result<BenchReport, String> {
    if input_repo.join("package.json").exists() && !input_repo.join("node_modules").exists() {
        let installer = if Command::new("bun").arg("--version").output().is_ok() {
            ("bun", vec!["install"])
        } else {
            ("npm", vec!["install"])
        };
        run_checked(input_repo, installer.0, &installer.1)?;
    }

    let (bench_repo, scratch_cleanup): (PathBuf, Option<PathBuf>) =
        if input_repo.join(".git").exists() {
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
    let git_paths = GitPaths::resolve(repo_root)?;
    let db = StateDb::open(&git_paths)?;
    index_repository(repo_root, &db)?;
    let shims_dir = install_shims(&git_paths, txd_bin)?;
    let git_shim = shims_dir.join("git");

    reset_repo_clean(repo_root)?;
    let baseline_head = git_rev_parse_head(repo_root)?;

    let mut daemon_child = Some(boot_daemon_bg(txd_bin, repo_root, 2)?);
    let result = execute_scenarios(repo_root, txd_bin, &git_shim, &baseline_head, &mut daemon_child);

    let _ = send_request(repo_root, &DaemonRequest::Shutdown);
    if let Some(mut child) = daemon_child.take() {
        let _ = child.wait();
    }
    wait_for_sock_gone(&sock_path_for_repo(repo_root), Duration::from_secs(3));

    if let Some(sc) = scratch_cleanup {
        let _ = fs::remove_dir_all(slots_root_for_repo(repo_root));
        let _ = fs::remove_dir_all(&sc);
    } else {
        let _ = reset_to_commit(repo_root, &baseline_head);
    }

    result
}

fn wait_for_sock_gone(sock: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn boot_daemon_bg(
    txd_bin: &Path,
    repo_root: &Path,
    slots: usize,
) -> Result<std::process::Child, String> {
    let sock = sock_path_for_repo(repo_root);
    if sock.exists() {
        let _ = send_request(repo_root, &DaemonRequest::Shutdown);
        std::thread::sleep(Duration::from_millis(150));
    }

    let mut child = Command::new(txd_bin)
        .args([
            "daemon",
            "--repo",
            &repo_root.to_string_lossy(),
            "--slots",
            &slots.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("spawn daemon: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(18);
    loop {
        if sock.exists() && send_request(repo_root, &DaemonRequest::Ping).is_ok() {
            return Ok(child);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            return Err("daemon failed to become ready within 18s".to_string());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn execute_scenarios(
    repo_root: &Path,
    txd_bin: &Path,
    git_shim: &Path,
    baseline_head: &str,
    daemon_child: &mut Option<Child>,
) -> Result<BenchReport, String> {
    // 1. Pre-flight + SSI lock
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
    let _ = send_request(
        repo_root,
        &DaemonRequest::ReleaseLocks {
            agent_id: "agent-alpha".to_string(),
        },
    )?;

    let prep_val = send_request(
        repo_root,
        &DaemonRequest::Prepare {
            paths: vec!["src/billing/discount.ts".to_string()],
        },
    )?;
    let prep: PrepareResponse = serde_json::from_value(prep_val).map_err(|e| e.to_string())?;
    assert!(
        prep.affected_specs.contains(&"tests/discount.spec.ts".to_string())
            && prep.affected_specs.contains(&"tests/checkout.spec.ts".to_string()),
        "Transitive reverse-import cone failed: {:?}",
        prep.affected_specs
    );

    // 2. Guardrail, Caller Typecheck, & Delete-Breaks-Importer Rejects
    let g_resp: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/billing/discount.ts".to_string(),
                content: Some(
                    "import { openLedgerDb } from '../db/client.js';\nexport const x = 1;\n"
                        .to_string(),
                ),
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    assert!(!g_resp.ok && g_resp.stage_failed.as_deref() == Some("guardrails"));
    let guardrail_reject_ms = g_resp.timings.total_ms;

    let ts_resp: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/billing/discount.ts".to_string(),
                content: Some(
                    "export function computeDiscountCents(x: string): string { return x; }\n"
                        .to_string(),
                ),
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    assert!(!ts_resp.ok && ts_resp.stage_failed.as_deref() == Some("typecheck"));
    let type_error_reject_ms = ts_resp.timings.total_ms;

    // Deleting `src/billing/tax.ts` while `src/orders/checkout.ts` still imports it MUST fail typecheck!
    let del_resp: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/billing/tax.ts".to_string(),
                delete: true,
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    let delete_importer_caught =
        !del_resp.ok && del_resp.stage_failed.as_deref() == Some("typecheck");
    assert!(
        delete_importer_caught,
        "Deleting tax.ts must fail typecheck on importer checkout.ts!"
    );

    // 3. Patch Hunks + File Rename/Move + Delete test
    let create_tmp: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/usage/temp_helper.ts".to_string(),
                content: Some("export function bonusUnits(u: number): number { return u * 2; }\n".to_string()),
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    assert!(create_tmp.ok);

    let rename_patch: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                from: Some("src/usage/temp_helper.ts".to_string()),
                to: Some("src/usage/bonus_helper.ts".to_string()),
                patches: vec![HunkPatch {
                    old: "return u * 2;".to_string(),
                    new: "return u * 3;".to_string(),
                }],
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    assert!(
        rename_patch.ok
            && !repo_root.join("src/usage/temp_helper.ts").exists()
            && repo_root.join("src/usage/bonus_helper.ts").exists()
    );

    let clean_del: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/usage/bonus_helper.ts".to_string(),
                delete: true,
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    let hunk_patch_and_rename_passed =
        clean_del.ok && !repo_root.join("src/usage/bonus_helper.ts").exists();
    assert!(hunk_patch_and_rename_passed);
    reset_to_commit(repo_root, baseline_head)?;

    // 3b. Chained Uncommitted `tx_apply` Sync + Combined TreeSHA Receipt + Fail-Closed Proof
    let chain_1: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/usage/chain_a.ts".to_string(),
                content: Some("export function chainVal(): number { return 42; }\n".to_string()),
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    assert!(chain_1.ok);

    // Hold one slot concurrently or run second uncommitted `tx_apply` importing `chain_a.ts`
    let chain_2: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "tests/chain_b.spec.ts".to_string(),
                content: Some(
                    "import { describe, expect, it } from 'vitest';\nimport { chainVal } from '../src/usage/chain_a.js';\ndescribe('chain', () => { it('reads uncommitted chain_a', () => { expect(chainVal()).toBe(42); }); });\n"
                        .to_string(),
                ),
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    assert!(chain_2.ok, "chained tx_apply #2 failed: {:?}", chain_2.errors);

    run_checked(repo_root, "/usr/bin/git", &["add", "-A"])?;
    let wt_out = Command::new("/usr/bin/git")
        .current_dir(repo_root)
        .arg("write-tree")
        .output()
        .map_err(|e| e.to_string())?;
    let staged_chain_sha = String::from_utf8_lossy(&wt_out.stdout).trim().to_string();
    let chain_receipt_ok = Command::new(txd_bin)
        .current_dir(repo_root)
        .args(["check-receipt", &staged_chain_sha, "--stage", "tests:affected"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    // Fail-closed check: introduce an UNVERIFIED direct disk edit before `tx_apply #3`
    fs::write(
        repo_root.join("src/usage/unverified_raw.ts"),
        "export const rawUnverified = 1;\n",
    )
    .map_err(|e| e.to_string())?;
    let chain_3: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/usage/chain_c.ts".to_string(),
                content: Some("export const chainC = 99;\n".to_string()),
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    let fail_closed_on_unverified = chain_3.ok && chain_3.verified_stages.is_empty();
    let chained_uncommitted_apply_passed = chain_receipt_ok && fail_closed_on_unverified;
    assert!(
        chained_uncommitted_apply_passed,
        "Chained uncommitted apply check failed (receipt_ok={chain_receipt_ok}, fail_closed={fail_closed_on_unverified})"
    );
    reset_to_commit(repo_root, baseline_head)?;
    // Re-index clean baseline after resetting chained test files
    {
        let gp = GitPaths::resolve(repo_root)?;
        let db = StateDb::open(&gp)?;
        let _ = index_repository(repo_root, &db);
    }

    // 4. Head-to-Head Stopwatch + Stage-Scoped Hook Verification (Safety Hook Still Runs!)
    let original_discount =
        fs::read_to_string(repo_root.join("src/billing/discount.ts")).map_err(|e| e.to_string())?;
    let messy_valid_edit = format!(
        "{original_discount}\nexport   function   computeLoyaltyBonusCents(subtotalCents:number):number{{\n    if(subtotalCents<=0){{return 0;}}\n  return Math.floor(subtotalCents * 0.05);\n}}\n"
    );

    let leg_bounce_t0 = Instant::now();
    fs::write(repo_root.join("src/billing/discount.ts"), &messy_valid_edit)
        .map_err(|e| e.to_string())?;
    let _ = Command::new("biome")
        .current_dir(repo_root)
        .args(["check", "src", "tests"])
        .output();
    let _ = Command::new("biome")
        .current_dir(repo_root)
        .args(["check", "--write", "src", "tests"])
        .output();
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
    let bounce_extra_t0 = Instant::now();
    run_checked(repo_root, "./node_modules/.bin/tsc", &["--noEmit"])?;
    run_checked(repo_root, "./node_modules/.bin/vitest", &["run", "--silent"])?;
    let legacy_with_one_bounce_ms = leg_bounce_t0.elapsed().as_secs_f64() * 1000.0
        + bounce_extra_t0.elapsed().as_secs_f64() * 1000.0;

    reset_to_commit(repo_root, baseline_head)?;
    let marker = repo_root.join(".git/txd_safety_hook_ran");
    let _ = fs::remove_file(&marker);

    // Measure `txd` using surgical hunk `patches`!
    let txd_total_t0 = Instant::now();
    let apply_resp: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/billing/discount.ts".to_string(),
                patches: vec![HunkPatch {
                    old: "return Math.floor((input.subtotalCents * clampedPct) / 100);\n}".to_string(),
                    new: "return Math.floor((input.subtotalCents * clampedPct) / 100);\n}\n\nexport   function   computeLoyaltyBonusCents(subtotalCents:number):number{\n    if(subtotalCents<=0){return 0;}\n  return Math.floor(subtotalCents * 0.05);\n}".to_string(),
                }],
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: Some("casey-agent".to_string()),
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    assert!(apply_resp.ok, "txd apply failed: {:?}", apply_resp.errors);
    assert!(apply_resp.verified_stages.contains(&"biome-check".to_string()));
    assert!(apply_resp.verified_stages.contains(&"typecheck".to_string()));
    assert!(apply_resp.verified_stages.contains(&"tests:affected".to_string()));

    let commit_t0 = Instant::now();
    run_checked(repo_root, "/usr/bin/git", &["add", "src/billing/discount.ts"])?;
    run_checked(
        repo_root,
        &git_shim.to_string_lossy(),
        &["commit", "-m", "feat: txd verified loyalty bonus"],
    )?;
    let txd_shimmed_commit_ms = commit_t0.elapsed().as_secs_f64() * 1000.0;
    let txd_total_inner_loop_ms = txd_total_t0.elapsed().as_secs_f64() * 1000.0;

    // Crucial P0 #1 proof: `.husky/pre-commit` STILL RAN its top safety guard (`.git/txd_safety_hook_ran`)
    // while skipping only the verified `biome-check`, `typecheck`, and `tests:affected` stages!
    let safety_hook_still_ran_with_receipt = marker.exists();
    assert!(
        safety_hook_still_ran_with_receipt,
        "Husky safety guard must STILL execute (never core.hooksPath=/dev/null)!"
    );

    reset_to_commit(repo_root, baseline_head)?;

    // 5. Real `git worktree` `.git`-File Compatibility Proof (P0 #5)!
    let wt_dir = repo_root
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join(format!("txd_wt_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&wt_dir);
    run_checked(
        repo_root,
        "/usr/bin/git",
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "t3/worktree-proof",
            &wt_dir.to_string_lossy(),
            "HEAD",
        ],
    )?;
    // Copy node_modules via APFS CoW into the git worktree (where `.git` is a PLAIN FILE!)
    clone_path_cow(
        &repo_root.join("node_modules"),
        &wt_dir.join("node_modules"),
    )
    .map_err(|e| e.to_string())?;
    assert!(
        wt_dir.join(".git").is_file(),
        "git worktree .git must be a plain file"
    );

    let mut wt_daemon = boot_daemon_bg(txd_bin, &wt_dir, 1)?;
    let wt_resp: ApplyResponse = serde_json::from_value(send_request(
        &wt_dir,
        &DaemonRequest::Apply {
            edits: vec![
                FileEdit {
                    path: "src/billing/tax.ts".to_string(),
                    patches: vec![HunkPatch {
                        old: "CA: 13,".to_string(),
                        new: "CA: 13,\n    AU: 10,".to_string(),
                    }],
                    ..Default::default()
                },
                FileEdit {
                    path: "tests/wt_exclusive.spec.ts".to_string(),
                    content: Some(
                        "import { describe, expect, it } from 'vitest';\ndescribe('wt', () => { it('isolated graph', () => { expect(1).toBe(1); }); });\n"
                            .to_string(),
                    ),
                    ..Default::default()
                },
            ],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    let worktree_git_file_passed = wt_resp.ok && wt_resp.tree_sha.is_some();

    // Verify per-worktree `txd_graph.sqlite` isolation + shared `index.sqlite` receipt visibility!
    let main_gp = GitPaths::resolve(repo_root)?;
    let wt_gp = GitPaths::resolve(&wt_dir)?;
    let main_specs = StateDb::open(&main_gp)?.all_indexed_specs()?;
    let wt_specs = StateDb::open(&wt_gp)?.all_indexed_specs()?;
    let shared_receipt_visible = if let Some(ref wt_sha) = wt_resp.tree_sha {
        Command::new(txd_bin)
            .current_dir(repo_root)
            .args(["check-receipt", wt_sha, "--stage", "typecheck"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else {
        false
    };
    let divergent_worktree_graph_isolated = wt_gp.graph_db_path() != main_gp.graph_db_path()
        && wt_specs.contains(&"tests/wt_exclusive.spec.ts".to_string())
        && !main_specs.contains(&"tests/wt_exclusive.spec.ts".to_string())
        && main_specs.contains(&"tests/checkout.spec.ts".to_string())
        && shared_receipt_visible;

    let _ = send_request(&wt_dir, &DaemonRequest::Shutdown);
    let _ = wt_daemon.wait();
    let _ = fs::remove_dir_all(slots_root_for_repo(&wt_dir));
    let _ = Command::new("/usr/bin/git")
        .current_dir(repo_root)
        .args(["worktree", "remove", "--force", &wt_dir.to_string_lossy()])
        .output();
    let _ = Command::new("/usr/bin/git")
        .current_dir(repo_root)
        .args(["branch", "-D", "t3/worktree-proof"])
        .output();
    assert!(
        worktree_git_file_passed,
        "txd must succeed inside git worktree where .git is a file!"
    );
    assert!(
        divergent_worktree_graph_isolated,
        "divergent worktrees must isolate txd_graph.sqlite while sharing receipts!"
    );

    // 6. 4 Concurrent DB-Mutating Agents Torture Test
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
        if !p.wait().map(|s| s.success()).unwrap_or(false) {
            unisolated_parallel_failures += 1;
        }
    }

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
                        content: Some(edited),
                        ..Default::default()
                    }],
                    branch: Some(format!("agent/parallel-{idx}")),
                    message: Some(format!("feat: parallel agent {idx}")),
                    agent_id: Some(format!("isaac-agent-{idx}")),
                    dry_run: false,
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
    assert_eq!(txd_parallel_passed, 4);

    for idx in 1..=4usize {
        let _ = Command::new("/usr/bin/git")
            .current_dir(repo_root)
            .args(["branch", "-D", &format!("agent/parallel-{idx}")])
            .output();
    }

    // 7. Unverified Edit Fallback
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
    assert!(unverified_edit_blocked_by_husky);

    reset_to_commit(repo_root, baseline_head)?;

    // 8. Adversarial Path Traversal & `.git/config` Guard
    let outside_target = repo_root
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join("outside.ts");
    let _ = fs::remove_file(&outside_target);
    let git_config_before =
        fs::read_to_string(repo_root.join(".git/config")).map_err(|e| e.to_string())?;

    let trav_apply: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "../outside.ts".to_string(),
                content: Some("export const pwn = true;\n".to_string()),
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    let git_cfg_apply: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: ".git/config".to_string(),
                content: Some("[core]\n\thooksPath = /dev/null\n".to_string()),
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    let trav_prepare = send_request(
        repo_root,
        &DaemonRequest::Prepare {
            paths: vec!["../outside.ts".to_string()],
        },
    )?;
    let git_config_after =
        fs::read_to_string(repo_root.join(".git/config")).map_err(|e| e.to_string())?;

    let path_traversal_blocked = !trav_apply.ok
        && trav_apply.stage_failed.as_deref() == Some("patch")
        && !outside_target.exists()
        && !git_cfg_apply.ok
        && git_cfg_apply.stage_failed.as_deref() == Some("patch")
        && git_config_before == git_config_after
        && trav_prepare.get("error").is_some()
        && trav_prepare.get("files").is_none();
    assert!(
        path_traversal_blocked,
        "path traversal or .git/config write was not blocked cleanly"
    );

    // 9. Fuzzy Hunk Whitespace/CRLF Normalization + Closest-Lines Miss Hint
    fs::write(
        repo_root.join("src/usage/fuzzy_crlf.ts"),
        "export function fuzzyCalc(n: number): number {   \r\n  const doubled = n * 2;  \t\r\n  return doubled;\r\n}\r\n",
    )
    .map_err(|e| e.to_string())?;
    let fuzzy_ok: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/usage/fuzzy_crlf.ts".to_string(),
                patches: vec![HunkPatch {
                    old: "export function fuzzyCalc(n: number): number {\n  const doubled = n * 2;\n  return doubled;"
                        .to_string(),
                    new: "export function fuzzyCalc(n: number): number {\n  const doubled = n * 3;\n  return doubled;"
                        .to_string(),
                }],
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    let fuzzy_miss: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![FileEdit {
                path: "src/billing/discount.ts".to_string(),
                patches: vec![HunkPatch {
                    old: "export function computeDiscountCents(input: DiscountInput): number {\n  return 99999999;\n}"
                        .to_string(),
                    new: "export function computeDiscountCents(): number { return 0; }".to_string(),
                }],
                ..Default::default()
            }],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: false,
        },
    )?)
    .map_err(|e| e.to_string())?;
    let fuzzy_hunk_whitespace_passed = fuzzy_ok.ok
        && fuzzy_ok
            .formatted_files
            .iter()
            .any(|f| f.path == "src/usage/fuzzy_crlf.ts" && f.content.contains("n * 3"))
        && !fuzzy_miss.ok
        && fuzzy_miss.stage_failed.as_deref() == Some("patch")
        && fuzzy_miss.errors.iter().any(|e| e.contains("closest lines L"));
    assert!(
        fuzzy_hunk_whitespace_passed,
        "fuzzy hunk whitespace/CRLF or miss hint check failed (ok={:?}, miss={:?})",
        fuzzy_ok.errors, fuzzy_miss.errors
    );
    reset_to_commit(repo_root, baseline_head)?;
    {
        let gp = GitPaths::resolve(repo_root)?;
        let db = StateDb::open(&gp)?;
        let _ = index_repository(repo_root, &db);
    }

    // 10. Dry-Run Apply Leaves Live Disk Clean
    let discount_before_dry =
        fs::read_to_string(repo_root.join("src/billing/discount.ts")).map_err(|e| e.to_string())?;
    let dry_new_path = repo_root.join("src/usage/dry_run_only.ts");
    let _ = fs::remove_file(&dry_new_path);
    let dry_resp: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Apply {
            edits: vec![
                FileEdit {
                    path: "src/billing/discount.ts".to_string(),
                    patches: vec![HunkPatch {
                        old: "return Math.floor((input.subtotalCents * clampedPct) / 100);\n}"
                            .to_string(),
                        new: "return Math.floor((input.subtotalCents * clampedPct) / 100);\n}\n\nexport   function   dryRunPreviewHelper(v:number):number{return v+1;}"
                            .to_string(),
                    }],
                    ..Default::default()
                },
                FileEdit {
                    path: "src/usage/dry_run_only.ts".to_string(),
                    content: Some("export const dryRunOnly = true;\n".to_string()),
                    ..Default::default()
                },
            ],
            branch: None,
            message: None,
            agent_id: None,
            dry_run: true,
        },
    )?)
    .map_err(|e| e.to_string())?;
    let discount_after_dry =
        fs::read_to_string(repo_root.join("src/billing/discount.ts")).map_err(|e| e.to_string())?;
    let dry_run_left_repo_clean = dry_resp.ok
        && dry_resp.tree_sha.is_none()
        && dry_resp.verified_stages.contains(&"biome-check".to_string())
        && dry_resp.verified_stages.contains(&"typecheck".to_string())
        && dry_resp.verified_stages.contains(&"tests:affected".to_string())
        && dry_resp.formatted_files.len() == 2
        && discount_before_dry == discount_after_dry
        && !dry_new_path.exists();
    assert!(
        dry_run_left_repo_clean,
        "dry_run apply mutated disk or skipped checks: {:?}",
        dry_resp.errors
    );

    // 11. Human Direct-Disk Edit -> `VerifyWorktree` Mints Receipt + Safety Hook Still Runs
    let human_edit = format!(
        "{discount_before_dry}\nexport function computeHumanTierBonusCents(subtotalCents: number): number {{\n  if (subtotalCents <= 0) {{\n    return 0;\n  }}\n  return Math.floor(subtotalCents * 0.02);\n}}\n"
    );
    fs::write(repo_root.join("src/billing/discount.ts"), &human_edit).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&marker);
    let verify_resp: ApplyResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::VerifyWorktree,
    )?)
    .map_err(|e| e.to_string())?;
    run_checked(repo_root, "/usr/bin/git", &["add", "src/billing/discount.ts"])?;
    let verify_wt_out = Command::new("/usr/bin/git")
        .current_dir(repo_root)
        .arg("write-tree")
        .output()
        .map_err(|e| e.to_string())?;
    let verify_staged_sha = String::from_utf8_lossy(&verify_wt_out.stdout).trim().to_string();
    let verify_receipt_ok = Command::new(txd_bin)
        .current_dir(repo_root)
        .args(["check-receipt", &verify_staged_sha, "--stage", "tests:affected"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let verify_commit_ok = Command::new(git_shim)
        .current_dir(repo_root)
        .args(["commit", "-m", "feat: human verify worktree edit"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let verify_worktree_minted_receipt = verify_resp.ok
        && verify_resp.tree_sha.as_deref() == Some(verify_staged_sha.as_str())
        && verify_receipt_ok
        && verify_commit_ok
        && marker.exists();
    assert!(
        verify_worktree_minted_receipt,
        "VerifyWorktree failed (ok={}, errors={:?}, receipt_ok={verify_receipt_ok}, commit_ok={verify_commit_ok}, safety_ran={})",
        verify_resp.ok,
        verify_resp.errors,
        marker.exists()
    );
    reset_to_commit(repo_root, baseline_head)?;

    // 12. Cold-Start Stampede Protection (6 Concurrent `Prepare` Calls -> 1 Singleton Daemon PID)
    let _ = send_request(repo_root, &DaemonRequest::Shutdown);
    if let Some(mut child) = daemon_child.take() {
        let _ = child.wait();
    }
    wait_for_sock_gone(&sock_path_for_repo(repo_root), Duration::from_secs(3));

    let stampede_barrier = Arc::new(Barrier::new(6));
    let mut stampede_handles = Vec::with_capacity(6);
    for _ in 0..6 {
        let b = Arc::clone(&stampede_barrier);
        let rr = repo_root.to_path_buf();
        stampede_handles.push(std::thread::spawn(move || {
            b.wait();
            let val = send_request(
                &rr,
                &DaemonRequest::Prepare {
                    paths: vec!["src/billing/discount.ts".to_string()],
                },
            )?;
            serde_json::from_value::<PrepareResponse>(val).map_err(|e| e.to_string())
        }));
    }
    let mut stampede_all_ok = true;
    for h in stampede_handles {
        match h.join().map_err(|_| "stampede thread panicked".to_string())? {
            Ok(p) => {
                if !p.affected_specs.contains(&"tests/discount.spec.ts".to_string()) {
                    stampede_all_ok = false;
                }
            }
            Err(_) => stampede_all_ok = false,
        }
    }
    let status_1: StatusResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Status,
    )?)
    .map_err(|e| e.to_string())?;
    let status_2: StatusResponse = serde_json::from_value(send_request(
        repo_root,
        &DaemonRequest::Status,
    )?)
    .map_err(|e| e.to_string())?;
    let daemon_procs = count_daemon_processes_for_repo(repo_root);
    let cold_start_stampede_safe = stampede_all_ok
        && status_1.ok
        && status_2.ok
        && status_1.pid > 0
        && status_1.pid == status_2.pid
        && daemon_procs == 1;
    assert!(
        cold_start_stampede_safe,
        "cold-start stampede check failed (all_ok={stampede_all_ok}, pid1={}, pid2={}, daemon_procs={daemon_procs})",
        status_1.pid, status_2.pid
    );

    // 13. Test Runner Timeout Kills Infinite Loop + Slot Recovers Cleanly
    let timeout_kills_infinite_loop = run_timeout_recovery_check()?;
    assert!(
        timeout_kills_infinite_loop,
        "timeout runner did not promptly abort infinite loop and recover slot"
    );

    Ok(BenchReport {
        prepare_ms: prep.elapsed_ms,
        prepare_transitive_specs: prep.affected_specs,
        ssi_conflict_detected,
        guardrail_reject_ms,
        type_error_reject_ms,
        delete_importer_caught,
        hunk_patch_and_rename_passed,
        chained_uncommitted_apply_passed,
        worktree_git_file_passed,
        divergent_worktree_graph_isolated,
        safety_hook_still_ran_with_receipt,
        legacy_single_pass_ms,
        legacy_with_one_bounce_ms,
        txd_apply_ms: apply_resp.timings.total_ms,
        txd_lint_ms: apply_resp.timings.lint_ms,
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
        path_traversal_blocked,
        fuzzy_hunk_whitespace_passed,
        dry_run_left_repo_clean,
        verify_worktree_minted_receipt,
        cold_start_stampede_safe,
        timeout_kills_infinite_loop,
    })
}

fn count_daemon_processes_for_repo(repo_root: &Path) -> usize {
    let target = repo_root.to_string_lossy();
    let Ok(out) = Command::new("ps").args(["-axo", "pid=,command="]).output() else {
        return 0;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.contains(" daemon ") && line.contains("--repo") && line.contains(target.as_ref()))
        .count()
}

fn run_timeout_recovery_check() -> Result<bool, String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let scratch = PathBuf::from(home).join(format!(".txd/bench_timeout_{}", std::process::id()));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(scratch.join("src")).map_err(|e| e.to_string())?;
    fs::create_dir_all(scratch.join("tests")).map_err(|e| e.to_string())?;

    let res = (|| -> Result<bool, String> {
        run_checked(&scratch, "/usr/bin/git", &["init", "-q"])?;
        run_checked(&scratch, "/usr/bin/git", &["config", "user.email", "timeout@txd.local"])?;
        run_checked(&scratch, "/usr/bin/git", &["config", "user.name", "txd timeout"])?;

        let runner_script = scratch.join("run-test.sh");
        fs::write(
            &runner_script,
            "#!/bin/sh\nif grep -q \"INFINITE_LOOP\" src/app.js; then\n  sleep 5\n  exit 0\nfi\nexit 0\n",
        )
        .map_err(|e| e.to_string())?;
        fs::set_permissions(&runner_script, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;

        fs::write(scratch.join("src/app.js"), "export const ok = 1;\n")
            .map_err(|e| e.to_string())?;
        fs::write(
            scratch.join("tests/app.test.js"),
            "import '../src/app.js';\n// timeout harness\n",
        )
        .map_err(|e| e.to_string())?;

        run_checked(&scratch, "/usr/bin/git", &["add", "-A"])?;
        let commit_out = Command::new("/usr/bin/git")
            .current_dir(&scratch)
            .env("GIT_CONFIG_PARAMETERS", "'core.hooksPath=/dev/null'")
            .args(["commit", "-q", "-m", "init timeout repo"])
            .output()
            .map_err(|e| e.to_string())?;
        if !commit_out.status.success() {
            return Err("failed to commit timeout scratch repo".to_string());
        }

        let canon = scratch.canonicalize().map_err(|e| e.to_string())?;
        let gp = GitPaths::resolve(&canon)?;
        let cfg_path = gp.txd_info_dir().join("config.toml");
        if let Some(p) = cfg_path.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        fs::write(
            &cfg_path,
            "[daemon]\nslots = 1\ntest_timeout_secs = 1\n\n[test]\nrunner = \"custom\"\ncommand = \"./run-test.sh {specs}\"\n",
        )
        .map_err(|e| e.to_string())?;

        // Auto-start daemon via `Prepare` so daemon boot time is excluded from timeout assertion
        let _ = send_request(
            &canon,
            &DaemonRequest::Prepare {
                paths: vec!["src/app.js".to_string()],
            },
        )?;

        let t0 = Instant::now();
        let hang_resp: ApplyResponse = serde_json::from_value(send_request(
            &canon,
            &DaemonRequest::Apply {
                edits: vec![FileEdit {
                    path: "src/app.js".to_string(),
                    content: Some("// INFINITE_LOOP\nexport const ok = 1;\n".to_string()),
                    ..Default::default()
                }],
                branch: None,
                message: None,
                agent_id: None,
                dry_run: false,
            },
        )?)
        .map_err(|e| e.to_string())?;
        let hang_elapsed = t0.elapsed();

        let timed_out_promptly = !hang_resp.ok
            && hang_resp.stage_failed.as_deref() == Some("specs")
            && hang_resp.errors.iter().any(|e| e.contains("timed out"))
            && hang_elapsed < Duration::from_secs(4);

        // Immediately verify the exact same recovered slot (`slots = 1`) passes a valid transaction
        let recover_resp: ApplyResponse = serde_json::from_value(send_request(
            &canon,
            &DaemonRequest::Apply {
                edits: vec![FileEdit {
                    path: "src/app.js".to_string(),
                    content: Some("export const ok = 2;\n".to_string()),
                    ..Default::default()
                }],
                branch: None,
                message: None,
                agent_id: None,
                dry_run: false,
            },
        )?)
        .map_err(|e| e.to_string())?;
        let recovered_ok = recover_resp.ok
            && recover_resp.slot_used == 1
            && recover_resp.verified_stages.contains(&"tests:affected".to_string())
            && !recover_resp.verified_stages.contains(&"typecheck".to_string())
            && fs::read_to_string(canon.join("src/app.js")).ok().as_deref()
                == Some("export const ok = 2;\n");

        Ok(timed_out_promptly && recovered_ok)
    })();

    if let Ok(canon) = scratch.canonicalize() {
        let _ = send_request(&canon, &DaemonRequest::Shutdown);
        wait_for_sock_gone(&sock_path_for_repo(&canon), Duration::from_secs(3));
        let _ = fs::remove_dir_all(slots_root_for_repo(&canon));
    }
    let _ = fs::remove_dir_all(&scratch);
    res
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
