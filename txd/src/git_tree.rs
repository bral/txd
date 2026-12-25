use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ZERO_OID: &str = "0000000000000000000000000000000000000000";

struct TempIndexGuard(PathBuf);

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Worktree-safe Git directory paths resolved via `git rev-parse`.
/// Inside `git worktree` checkouts (such as T3 Code worktrees), `<worktree>/.git` is a plain file
/// (`gitdir: ...`), NOT a directory—so all index/info paths must resolve through `git_dir` / `common_dir`.
#[derive(Debug, Clone)]
pub struct GitPaths {
    pub worktree_root: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

impl GitPaths {
    pub fn resolve(start_dir: &Path) -> Result<Self, String> {
        let out = Command::new("/usr/bin/git")
            .current_dir(start_dir)
            .args([
                "rev-parse",
                "--show-toplevel",
                "--git-dir",
                "--git-common-dir",
            ])
            .output()
            .map_err(|e| format!("failed to run git rev-parse in {}: {e}", start_dir.display()))?;

        if !out.status.success() {
            return Err(format!(
                "not a git repository ({}): {}",
                start_dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }

        let text = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() < 3 {
            return Err("unexpected git rev-parse output".to_string());
        }

        let worktree_root = resolve_maybe_rel(start_dir, lines[0])?;
        let git_dir = resolve_maybe_rel(start_dir, lines[1])?;
        let common_dir = resolve_maybe_rel(start_dir, lines[2])?;

        Ok(Self {
            worktree_root,
            git_dir,
            common_dir,
        })
    }

    pub fn txd_info_dir(&self) -> PathBuf {
        self.common_dir.join("info/txd")
    }

    /// Shared across all worktrees of the repository: stores `stage_receipts` and `symbol_locks`.
    pub fn shared_db_path(&self) -> PathBuf {
        self.txd_info_dir().join("index.sqlite")
    }

    /// Isolated per worktree (`<git_dir>/txd_graph.sqlite`): stores `import_edges`,
    /// `exported_symbols`, and `spec_assertions` so divergent worktree branches never clobber each other.
    pub fn graph_db_path(&self) -> PathBuf {
        self.git_dir.join("txd_graph.sqlite")
    }

    pub fn shims_dir(&self) -> PathBuf {
        self.txd_info_dir().join("shims")
    }
}

#[derive(Debug, Clone, Default)]
pub struct DirtyWorktreePaths {
    pub present: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
    pub untracked: std::collections::BTreeSet<String>,
}

/// Lists all staged, unstaged, untracked (non-ignored), renamed, and deleted paths in `worktree_root`
/// via `git status --porcelain=v1 -z -uall` so chained uncommitted `tx_apply` calls stay in sync
/// across CoW slots and `TreeSHA` receipts.
pub fn list_worktree_dirty_paths(git_paths: &GitPaths) -> Result<DirtyWorktreePaths, String> {
    let out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .env("GIT_WORK_TREE", &git_paths.worktree_root)
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .output()
        .map_err(|e| format!("git status failed: {e}"))?;

    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }

    let mut candidates = std::collections::BTreeSet::new();
    let mut untracked = std::collections::BTreeSet::new();
    let mut iter = out.stdout.split(|&b| b == 0);
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        let path_str = String::from_utf8_lossy(&entry[3..]).into_owned();
        if !path_str.is_empty() {
            if x == b'?' && y == b'?' {
                untracked.insert(path_str.replace('\\', "/"));
            }
            candidates.insert(path_str);
        }
        if x == b'R' || x == b'C' {
            if let Some(orig) = iter.next() {
                if !orig.is_empty() {
                    candidates.insert(String::from_utf8_lossy(orig).into_owned());
                }
            }
        }
    }

    let mut dirty = DirtyWorktreePaths {
        present: Vec::new(),
        deleted: Vec::new(),
        untracked,
    };
    for rel_s in candidates {
        let rel = PathBuf::from(&rel_s);
        let full = git_paths.worktree_root.join(&rel);
        if full.is_file() || full.is_symlink() {
            dirty.present.push(rel);
        } else if !full.exists() {
            dirty.deleted.push(rel);
        }
    }
    Ok(dirty)
}

fn resolve_maybe_rel(base: &Path, raw: &str) -> Result<PathBuf, String> {
    let p = Path::new(raw.trim());
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    abs.canonicalize()
        .or_else(|_| Ok(abs))
        .map_err(|e: std::io::Error| e.to_string())
}

/// Computes exact Git tree SHA for `sandbox_repo` using a hermetic temporary index seeded from
/// `HEAD` (never copying live `.git/index`), so concurrent `git add` changes cannot sneak unverified
/// blobs into a `stage_receipt`.
pub fn compute_sandbox_tree_sha(
    git_paths: &GitPaths,
    sandbox_repo: &Path,
    scratch_dir: &Path,
    written_rel_paths: &[PathBuf],
    deleted_rel_paths: &[PathBuf],
) -> Result<String, String> {
    let tx_index = TempIndexGuard(scratch_dir.join(format!(
        "txd_idx_{}_{}",
        std::process::id(),
        now_nanos()
    )));

    let has_head = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .args(["rev-parse", "--verify", "-q", "HEAD"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if has_head {
        let read_out = Command::new("/usr/bin/git")
            .current_dir(&git_paths.worktree_root)
            .env("GIT_DIR", &git_paths.git_dir)
            .env("GIT_INDEX_FILE", &tx_index.0)
            .args(["read-tree", "HEAD"])
            .output()
            .map_err(|e| e.to_string())?;
        if !read_out.status.success() {
            return Err(String::from_utf8_lossy(&read_out.stderr).into_owned());
        }
    }

    if !deleted_rel_paths.is_empty() {
        let rm_out = Command::new("/usr/bin/git")
            .current_dir(sandbox_repo)
            .env("GIT_DIR", &git_paths.git_dir)
            .env("GIT_WORK_TREE", sandbox_repo)
            .env("GIT_INDEX_FILE", &tx_index.0)
            .args(["update-index", "--force-remove", "--"])
            .args(deleted_rel_paths)
            .output()
            .map_err(|e| e.to_string())?;
        if !rm_out.status.success() {
            return Err(String::from_utf8_lossy(&rm_out.stderr).into_owned());
        }
    }

    if !written_rel_paths.is_empty() {
        let add_out = Command::new("/usr/bin/git")
            .current_dir(sandbox_repo)
            .env("GIT_DIR", &git_paths.git_dir)
            .env("GIT_WORK_TREE", sandbox_repo)
            .env("GIT_INDEX_FILE", &tx_index.0)
            .args(["add", "--"])
            .args(written_rel_paths)
            .output()
            .map_err(|e| e.to_string())?;
        if !add_out.status.success() {
            return Err(String::from_utf8_lossy(&add_out.stderr).into_owned());
        }
    }

    let wt_out = Command::new("/usr/bin/git")
        .current_dir(sandbox_repo)
        .env("GIT_DIR", &git_paths.git_dir)
        .env("GIT_WORK_TREE", sandbox_repo)
        .env("GIT_INDEX_FILE", &tx_index.0)
        .arg("write-tree")
        .output()
        .map_err(|e| e.to_string())?;

    if !wt_out.status.success() {
        return Err(String::from_utf8_lossy(&wt_out.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&wt_out.stdout).trim().to_string())
}

/// Validates `branch_name` and resolves `refs/heads/<branch_name>` to its current commit OID,
/// or `None` when the branch does not yet exist.
pub fn resolve_branch_tip(git_paths: &GitPaths, branch_name: &str) -> Result<Option<String>, String> {
    let ref_name = format!("refs/heads/{branch_name}");
    let chk = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .args(["check-ref-format", &ref_name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("git check-ref-format: {e}"))?;
    if !chk.success() {
        return Err(format!("invalid branch name: '{branch_name}'"));
    }

    let out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .args(["rev-parse", "--verify", "-q", &ref_name])
        .output()
        .map_err(|e| format!("git rev-parse {ref_name}: {e}"))?;
    if out.status.success() {
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !oid.is_empty() {
            return Ok(Some(oid));
        }
    }
    Ok(None)
}

/// Reads UTF-8 file content of `rel_path` at `commit_oid` without touching the working tree.
pub fn read_blob_at_commit(
    git_paths: &GitPaths,
    commit_oid: &str,
    rel_path: &str,
) -> Result<String, String> {
    let spec = format!("{commit_oid}:{rel_path}");
    let out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .args(["show", &spec])
        .output()
        .map_err(|e| format!("git show {spec}: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    String::from_utf8(out.stdout).map_err(|e| format!("non-UTF-8 blob at {spec}: {e}"))
}

pub struct RefSyncPlan {
    pub checkout_paths: Vec<PathBuf>,
    pub remove_paths: Vec<PathBuf>,
}

/// Brings `slot_repo` (which starts from `live_repo` = `HEAD + live_dirty`) into exact parity
/// with `commit_oid` by restoring/removing all paths in `live_dirty` and any paths differing
/// between `HEAD` and `commit_oid`.
pub fn sync_slot_to_commit(
    git_paths: &GitPaths,
    commit_oid: &str,
    live_dirty: &DirtyWorktreePaths,
    slot_repo: &Path,
    scratch_dir: &Path,
) -> Result<RefSyncPlan, String> {
    let mut candidates: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    for p in &live_dirty.present {
        candidates.insert(p.clone());
    }
    for d in &live_dirty.deleted {
        candidates.insert(d.clone());
    }

    let head = head_commit_sha(&git_paths.worktree_root);
    if !head.is_empty() && head != commit_oid {
        let diff_out = Command::new("/usr/bin/git")
            .current_dir(&git_paths.worktree_root)
            .env("GIT_DIR", &git_paths.git_dir)
            .args([
                "diff-tree",
                "-r",
                "--no-commit-id",
                "-z",
                "--name-only",
                &head,
                commit_oid,
            ])
            .output()
            .map_err(|e| format!("git diff-tree: {e}"))?;
        if !diff_out.status.success() {
            return Err(String::from_utf8_lossy(&diff_out.stderr).trim().to_string());
        }
        for tok in diff_out.stdout.split(|&b| b == 0).filter(|t| !t.is_empty()) {
            candidates.insert(PathBuf::from(String::from_utf8_lossy(tok).into_owned()));
        }
    }

    if candidates.is_empty() {
        return Ok(RefSyncPlan {
            checkout_paths: Vec::new(),
            remove_paths: Vec::new(),
        });
    }

    let tx_index = TempIndexGuard(scratch_dir.join(format!(
        "txd_ref_sync_{}_{}",
        std::process::id(),
        now_nanos()
    )));
    let read_out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .env("GIT_INDEX_FILE", &tx_index.0)
        .args(["read-tree", commit_oid])
        .output()
        .map_err(|e| format!("git read-tree {commit_oid}: {e}"))?;
    if !read_out.status.success() {
        return Err(String::from_utf8_lossy(&read_out.stderr).trim().to_string());
    }

    let candidate_vec: Vec<PathBuf> = candidates.iter().cloned().collect();
    let mut present_in_ref: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    for chunk in candidate_vec.chunks(256) {
        let ls_out = Command::new("/usr/bin/git")
            .current_dir(&git_paths.worktree_root)
            .env("GIT_DIR", &git_paths.git_dir)
            .env("GIT_INDEX_FILE", &tx_index.0)
            .args(["ls-files", "-z", "--"])
            .args(chunk)
            .output()
            .map_err(|e| format!("git ls-files: {e}"))?;
        if !ls_out.status.success() {
            return Err(String::from_utf8_lossy(&ls_out.stderr).trim().to_string());
        }
        for tok in ls_out.stdout.split(|&b| b == 0).filter(|t| !t.is_empty()) {
            present_in_ref.insert(PathBuf::from(String::from_utf8_lossy(tok).into_owned()));
        }
    }

    let mut checkout_paths = Vec::new();
    let mut remove_paths = Vec::new();
    for p in candidates {
        if present_in_ref.contains(&p) {
            checkout_paths.push(p);
        } else {
            let _ = fs::remove_file(slot_repo.join(&p));
            remove_paths.push(p);
        }
    }

    if !checkout_paths.is_empty() {
        checkout_index_paths_to_dir(git_paths, Some(&tx_index.0), slot_repo, &checkout_paths)?;
    }

    Ok(RefSyncPlan {
        checkout_paths,
        remove_paths,
    })
}

/// Commits verified writes, renames, and deletions from `sandbox_repo` directly onto
/// `refs/heads/<branch_name>` without touching the live worktree or `.git/index`.
///
/// - When `expected_old_oid` is `Some(oid)`, reads `oid`'s tree, chains `-p oid`, and advances
///   `refs/heads/<branch_name>` via atomic `git update-ref <ref> <new> <oid>`.
/// - When `expected_old_oid` is `None`, branches from `HEAD` and creates `refs/heads/<branch_name>`
///   atomically via `git update-ref <ref> <new> 0000...` so concurrent creators cannot clobber it.
/// - Preserves executable (`100755`) and symlink (`120000`) file modes from `sandbox_repo`.
#[allow(clippy::too_many_arguments)]
pub fn commit_sandbox_to_branch(
    git_paths: &GitPaths,
    sandbox_repo: &Path,
    scratch_dir: &Path,
    written_rel_paths: &[PathBuf],
    deleted_rel_paths: &[PathBuf],
    branch_name: &str,
    message: &str,
    expected_old_oid: Option<&str>,
) -> Result<(String, String), String> {
    let ref_name = format!("refs/heads/{branch_name}");
    let chk = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .args(["check-ref-format", &ref_name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("git check-ref-format: {e}"))?;
    if !chk.success() {
        return Err(format!("invalid branch name: '{branch_name}'"));
    }

    let parent_sha = match expected_old_oid {
        Some(oid) => oid.to_string(),
        None => {
            let head = head_commit_sha(&git_paths.worktree_root);
            if head.is_empty() {
                return Err("cannot commit to branch: repository has no HEAD commit".to_string());
            }
            head
        }
    };

    let tx_index = TempIndexGuard(scratch_dir.join(format!(
        "txd_br_idx_{}_{}",
        branch_name.replace('/', "_"),
        now_nanos()
    )));

    let read_out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .env("GIT_INDEX_FILE", &tx_index.0)
        .args(["read-tree", &parent_sha])
        .output()
        .map_err(|e| e.to_string())?;
    if !read_out.status.success() {
        return Err(String::from_utf8_lossy(&read_out.stderr).into_owned());
    }

    if !deleted_rel_paths.is_empty() {
        let rm_out = Command::new("/usr/bin/git")
            .current_dir(&git_paths.worktree_root)
            .env("GIT_DIR", &git_paths.git_dir)
            .env("GIT_INDEX_FILE", &tx_index.0)
            .args(["update-index", "--force-remove", "--"])
            .args(deleted_rel_paths)
            .output()
            .map_err(|e| e.to_string())?;
        if !rm_out.status.success() {
            return Err(String::from_utf8_lossy(&rm_out.stderr).into_owned());
        }
    }

    for rel in written_rel_paths {
        let abs_sandbox_file = sandbox_repo.join(rel);
        let meta = fs::symlink_metadata(&abs_sandbox_file)
            .map_err(|e| format!("stat {}: {e}", abs_sandbox_file.display()))?;

        let (mode_str, blob_sha) = if meta.file_type().is_symlink() {
            let target = fs::read_link(&abs_sandbox_file)
                .map_err(|e| format!("readlink {}: {e}", abs_sandbox_file.display()))?;
            let mut child = Command::new("/usr/bin/git")
                .current_dir(&git_paths.worktree_root)
                .env("GIT_DIR", &git_paths.git_dir)
                .args(["hash-object", "-w", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(target.as_os_str().as_bytes())
                    .map_err(|e| e.to_string())?;
            }
            let hash_out = child.wait_with_output().map_err(|e| e.to_string())?;
            if !hash_out.status.success() {
                return Err(String::from_utf8_lossy(&hash_out.stderr).into_owned());
            }
            (
                "120000",
                String::from_utf8_lossy(&hash_out.stdout).trim().to_string(),
            )
        } else {
            let hash_out = Command::new("/usr/bin/git")
                .current_dir(&git_paths.worktree_root)
                .env("GIT_DIR", &git_paths.git_dir)
                .arg("hash-object")
                .arg("-w")
                .arg(&abs_sandbox_file)
                .output()
                .map_err(|e| e.to_string())?;
            if !hash_out.status.success() {
                return Err(String::from_utf8_lossy(&hash_out.stderr).into_owned());
            }
            let mode = if (meta.permissions().mode() & 0o111) != 0 {
                "100755"
            } else {
                "100644"
            };
            (
                mode,
                String::from_utf8_lossy(&hash_out.stdout).trim().to_string(),
            )
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");

        let upd = Command::new("/usr/bin/git")
            .current_dir(&git_paths.worktree_root)
            .env("GIT_DIR", &git_paths.git_dir)
            .env("GIT_INDEX_FILE", &tx_index.0)
            .args([
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("{mode_str},{blob_sha},{rel_str}"),
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if !upd.status.success() {
            return Err(String::from_utf8_lossy(&upd.stderr).into_owned());
        }
    }

    let wt_out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .env("GIT_INDEX_FILE", &tx_index.0)
        .arg("write-tree")
        .output()
        .map_err(|e| e.to_string())?;
    if !wt_out.status.success() {
        return Err(String::from_utf8_lossy(&wt_out.stderr).into_owned());
    }
    let tree_sha = String::from_utf8_lossy(&wt_out.stdout).trim().to_string();

    let ct_out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .args(["commit-tree", &tree_sha, "-p", &parent_sha, "-m", message])
        .output()
        .map_err(|e| e.to_string())?;
    if !ct_out.status.success() {
        return Err(String::from_utf8_lossy(&ct_out.stderr).into_owned());
    }
    let commit_sha = String::from_utf8_lossy(&ct_out.stdout).trim().to_string();

    let cas_old = expected_old_oid.unwrap_or(ZERO_OID);
    let ur_out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .args(["update-ref", &ref_name, &commit_sha, cas_old])
        .output()
        .map_err(|e| e.to_string())?;
    if !ur_out.status.success() {
        let stderr = String::from_utf8_lossy(&ur_out.stderr).trim().to_string();
        return Err(format!(
            "branch ref conflict updating {ref_name} (expected {cas_old}): {stderr}"
        ));
    }

    Ok((tree_sha, commit_sha))
}

pub fn compute_lockfile_hash(repo_root: &Path) -> String {
    for name in ["bun.lock", "bun.lockb", "pnpm-lock.yaml", "package-lock.json", "Cargo.lock"] {
        let p = repo_root.join(name);
        if let Ok(bytes) = fs::read(&p) {
            return blake3::hash(&bytes).to_hex().to_string();
        }
    }
    "no-lockfile".to_string()
}

pub fn head_commit_sha(repo_root: &Path) -> String {
    Command::new("/usr/bin/git")
        .current_dir(repo_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// Installs stage-scoped PATH `git` shim inside `<common_dir>/info/txd/shims/`.
/// NEVER sets `core.hooksPath=/dev/null`! Instead exports `TXD_TREE_SHA` and `TXD_VERIFIED_STAGES`
/// (comma-separated, e.g. `biome-check,eslint,typecheck,tests:affected`) so `.husky/pre-commit` and
/// `pre-push` keep running `gitleaks`, branch protection, `squawk`, `test:db`, and `review-hook.ts`,
/// skipping ONLY the exact stages `txd` already proved for `(TreeSHA, LockfileSHA)`.
pub fn install_shims(git_paths: &GitPaths, txd_bin: &Path) -> Result<PathBuf, String> {
    let shims_dir = git_paths.shims_dir();
    fs::create_dir_all(&shims_dir).map_err(|e| e.to_string())?;

    let git_shim = shims_dir.join("git");
    let txd_path = txd_bin.to_string_lossy();
    let git_script = format!(
        r#"#!/bin/zsh
REAL_GIT="/usr/bin/git"
TXD_BIN="{txd_path}"
SUBCMD="$1"

if [[ "$SUBCMD" == "commit" || "$SUBCMD" == "push" ]]; then
  if [[ "$SUBCMD" == "commit" ]]; then
    DIFF_WT=$("$REAL_GIT" diff --name-only 2>/dev/null)
    if [[ -z "$DIFF_WT" ]]; then
      TREE_SHA=$("$REAL_GIT" write-tree 2>/dev/null)
    else
      TREE_SHA=""
    fi
  else
    TREE_SHA=$("$REAL_GIT" rev-parse "HEAD^{{tree}}" 2>/dev/null)
  fi

  if [[ -n "$TREE_SHA" ]]; then
    STAGES=$("$TXD_BIN" verified-stages "$TREE_SHA" 2>/dev/null || true)
    if [[ -n "$STAGES" ]]; then
      export TXD_TREE_SHA="$TREE_SHA"
      export TXD_VERIFIED_STAGES="$STAGES"
    fi
  fi
fi

exec "$REAL_GIT" "$@"
"#
    );
    fs::write(&git_shim, git_script).map_err(|e| e.to_string())?;
    fs::set_permissions(&git_shim, fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;

    let txd_link = shims_dir.join("txd");
    let _ = fs::remove_file(&txd_link);
    let _ = std::os::unix::fs::symlink(txd_bin, &txd_link);

    Ok(shims_dir)
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

pub struct StagedSnapshot {
    pub tree_sha: String,
    pub staged_present: Vec<PathBuf>,
    pub staged_deleted: Vec<PathBuf>,
    pub index_all: std::collections::BTreeSet<PathBuf>,
}

/// Validates an optional `GIT_INDEX_FILE` path so socket callers can only reference index files
/// inside `<git_dir>` or `<common_dir>` (e.g. `.git/index.lock` during `git commit -a`).
pub fn validate_git_index_file(
    git_paths: &GitPaths,
    raw: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.contains('\0') {
        return Err("invalid GIT_INDEX_FILE: NUL byte".to_string());
    }
    let p = Path::new(s);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        git_paths.worktree_root.join(p)
    };
    let parent = joined
        .parent()
        .and_then(|par| par.canonicalize().ok())
        .ok_or_else(|| format!("invalid GIT_INDEX_FILE parent: {}", joined.display()))?;
    let file_name = joined
        .file_name()
        .ok_or_else(|| format!("invalid GIT_INDEX_FILE name: {}", joined.display()))?;
    let canon = parent.join(file_name);
    if !canon.starts_with(&git_paths.git_dir) && !canon.starts_with(&git_paths.common_dir) {
        return Err(format!(
            "GIT_INDEX_FILE must reside inside git_dir: {}",
            canon.display()
        ));
    }
    if !canon.is_file() {
        return Err(format!("GIT_INDEX_FILE does not exist: {}", canon.display()));
    }
    Ok(Some(canon))
}

fn git_index_cmd(git_paths: &GitPaths, index_file: Option<&Path>) -> Command {
    let mut cmd = Command::new("/usr/bin/git");
    cmd.current_dir(&git_paths.worktree_root)
        .env("GIT_DIR", &git_paths.git_dir)
        .env("GIT_WORK_TREE", &git_paths.worktree_root);
    if let Some(idx) = index_file {
        cmd.env("GIT_INDEX_FILE", idx);
    } else {
        cmd.env_remove("GIT_INDEX_FILE");
    }
    cmd
}

/// Reads exact staged tree SHA, staged present/deleted paths vs `HEAD`, and all indexed paths.
pub fn read_staged_snapshot(
    git_paths: &GitPaths,
    index_file: Option<&Path>,
) -> Result<StagedSnapshot, String> {
    let wt_out = git_index_cmd(git_paths, index_file)
        .arg("write-tree")
        .output()
        .map_err(|e| format!("git write-tree: {e}"))?;
    if !wt_out.status.success() {
        return Err(String::from_utf8_lossy(&wt_out.stderr).trim().to_string());
    }
    let tree_sha = String::from_utf8_lossy(&wt_out.stdout).trim().to_string();

    let ls_out = git_index_cmd(git_paths, index_file)
        .args(["ls-files", "-z"])
        .output()
        .map_err(|e| format!("git ls-files: {e}"))?;
    if !ls_out.status.success() {
        return Err(String::from_utf8_lossy(&ls_out.stderr).trim().to_string());
    }
    let index_all: std::collections::BTreeSet<PathBuf> = ls_out
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|b| PathBuf::from(String::from_utf8_lossy(b).into_owned()))
        .collect();

    let has_head = git_index_cmd(git_paths, index_file)
        .args(["rev-parse", "--verify", "-q", "HEAD"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !has_head {
        return Ok(StagedSnapshot {
            tree_sha,
            staged_present: index_all.iter().cloned().collect(),
            staged_deleted: Vec::new(),
            index_all,
        });
    }

    let diff_out = git_index_cmd(git_paths, index_file)
        .args(["diff-index", "--cached", "-z", "--name-status", "HEAD"])
        .output()
        .map_err(|e| format!("git diff-index: {e}"))?;
    if !diff_out.status.success() {
        return Err(String::from_utf8_lossy(&diff_out.stderr).trim().to_string());
    }

    let mut toks = diff_out.stdout.split(|&b| b == 0).filter(|t| !t.is_empty());
    let mut present_set = std::collections::BTreeSet::new();
    let mut deleted_set = std::collections::BTreeSet::new();

    while let Some(status_b) = toks.next() {
        let code = status_b[0];
        if code == b'R' || code == b'C' {
            let Some(old_b) = toks.next() else { break };
            let Some(new_b) = toks.next() else { break };
            if code == b'R' {
                deleted_set.insert(PathBuf::from(String::from_utf8_lossy(old_b).into_owned()));
            }
            present_set.insert(PathBuf::from(String::from_utf8_lossy(new_b).into_owned()));
        } else {
            let Some(path_b) = toks.next() else { break };
            let p = PathBuf::from(String::from_utf8_lossy(path_b).into_owned());
            if code == b'D' {
                deleted_set.insert(p);
            } else {
                present_set.insert(p);
            }
        }
    }
    for p in &present_set {
        deleted_set.remove(p);
    }

    Ok(StagedSnapshot {
        tree_sha,
        staged_present: present_set.into_iter().collect(),
        staged_deleted: deleted_set.into_iter().collect(),
        index_all,
    })
}

/// Materializes exact staged index blobs (preserving executable bits and binary files) into `dst_dir`.
pub fn checkout_index_paths_to_dir(
    git_paths: &GitPaths,
    index_file: Option<&Path>,
    dst_dir: &Path,
    rel_paths: &[PathBuf],
) -> Result<(), String> {
    if rel_paths.is_empty() {
        return Ok(());
    }
    for rel in rel_paths {
        let _ = fs::remove_file(dst_dir.join(rel));
    }
    let mut prefix = dst_dir.to_string_lossy().into_owned();
    if !prefix.ends_with('/') {
        prefix.push('/');
    }
    for chunk in rel_paths.chunks(256) {
        let out = git_index_cmd(git_paths, index_file)
            .args(["checkout-index", "-f", &format!("--prefix={prefix}"), "--"])
            .args(chunk)
            .output()
            .map_err(|e| format!("git checkout-index: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_snapshot_isolates_staged_blobs_from_unstaged_and_untracked() {
        let tmp = std::env::temp_dir().join(format!("txd_git_staged_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let run = |args: &[&str]| {
            let s = Command::new("/usr/bin/git")
                .current_dir(&tmp)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success());
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "Test"]);
        fs::write(tmp.join("a.ts"), "export const a = 1;\n").unwrap();
        fs::write(tmp.join("b.ts"), "export const b = 1;\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "--no-verify", "-m", "init"]);

        // Stage an edit to a.ts, then make an unstaged edit to a.ts + b.ts + untracked scratch.sh
        fs::write(tmp.join("a.ts"), "export const a = 2;\n").unwrap();
        run(&["add", "a.ts"]);
        fs::write(tmp.join("a.ts"), "export const a = 'BROKEN_UNSTAGED';\n").unwrap();
        fs::write(tmp.join("b.ts"), "export const b = 'UNSTAGED';\n").unwrap();
        fs::write(tmp.join("scratch.sh"), "echo hi\n").unwrap();

        let gp = GitPaths::resolve(&tmp).unwrap();
        //Reject index path outside .git
        assert!(validate_git_index_file(&gp, Some("/etc/passwd")).is_err());

        // Copy index to `.git/next-index.lock` to simulate `git commit -a` / custom GIT_INDEX_FILE
        let lock_idx = gp.git_dir.join("next-index.lock");
        fs::copy(gp.git_dir.join("index"), &lock_idx).unwrap();
        let validated = validate_git_index_file(&gp, Some(lock_idx.to_str().unwrap()))
            .unwrap()
            .unwrap();

        let snap = read_staged_snapshot(&gp, Some(&validated)).unwrap();
        assert_eq!(snap.staged_present, vec![PathBuf::from("a.ts")]);
        assert!(snap.staged_deleted.is_empty());
        assert!(!snap.index_all.contains(Path::new("scratch.sh")));

        let slot = tmp.join(".slot_out");
        fs::create_dir_all(&slot).unwrap();
        checkout_index_paths_to_dir(
            &gp,
            Some(&validated),
            &slot,
            &[PathBuf::from("a.ts"), PathBuf::from("b.ts")],
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(slot.join("a.ts")).unwrap(),
            "export const a = 2;\n"
        );
        assert_eq!(
            fs::read_to_string(slot.join("b.ts")).unwrap(),
            "export const b = 1;\n"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn compute_sandbox_tree_sha_ignores_concurrent_staged_index_file() {
        let tmp = std::env::temp_dir().join(format!(
            "txd_git_hermetic_{}_{}",
            std::process::id(),
            now_nanos()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let run = |args: &[&str]| {
            let s = Command::new("/usr/bin/git")
                .current_dir(&tmp)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success());
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "Test"]);
        fs::write(tmp.join("a.ts"), "export const a = 1;\n").unwrap();
        fs::write(tmp.join("b.ts"), "export const b = 1;\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "--no-verify", "-m", "init"]);

        let gp = GitPaths::resolve(&tmp).unwrap();
        let sandbox = tmp.join(".sandbox");
        let scratch = tmp.join(".scratch");
        fs::create_dir_all(&sandbox).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::write(sandbox.join("a.ts"), "export const a = 2;\n").unwrap();
        fs::write(sandbox.join("b.ts"), "export const b = 1;\n").unwrap();

        // Compute clean expected tree SHA (HEAD + a.ts=2) BEFORE staging unverified b.ts.
        let clean_sha = compute_sandbox_tree_sha(
            &gp,
            &sandbox,
            &scratch,
            &[PathBuf::from("a.ts")],
            &[],
        )
        .unwrap();

        // Concurrent `git add b.ts` stages an unverified edit into `.git/index`!
        fs::write(tmp.join("b.ts"), "export const b = 'UNVERIFIED';\n").unwrap();
        run(&["add", "b.ts"]);

        let sha_with_staged_b = compute_sandbox_tree_sha(
            &gp,
            &sandbox,
            &scratch,
            &[PathBuf::from("a.ts")],
            &[],
        )
        .unwrap();

        assert_eq!(
            sha_with_staged_b, clean_sha,
            "compute_sandbox_tree_sha must not leak concurrently staged .git/index entries into receipt TreeSHA"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn commit_sandbox_to_branch_advances_tip_enforces_cas_and_preserves_exec_mode() {
        let tmp = std::env::temp_dir().join(format!(
            "txd_git_branch_cas_{}_{}",
            std::process::id(),
            now_nanos()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let run = |args: &[&str]| {
            let s = Command::new("/usr/bin/git")
                .current_dir(&tmp)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success());
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "Test"]);
        fs::write(tmp.join("a.ts"), "export const a = 1;\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "--no-verify", "-m", "init"]);

        let gp = GitPaths::resolve(&tmp).unwrap();
        let sandbox = tmp.join(".sandbox");
        let scratch = tmp.join(".scratch");
        fs::create_dir_all(sandbox.join("bin")).unwrap();
        fs::create_dir_all(&scratch).unwrap();

        // First commit: create branch with executable script bin/run.sh.
        fs::write(sandbox.join("bin/run.sh"), "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(sandbox.join("bin/run.sh"), fs::Permissions::from_mode(0o755))
            .unwrap();
        assert_eq!(resolve_branch_tip(&gp, "feat/x").unwrap(), None);

        let (_, c1) = commit_sandbox_to_branch(
            &gp,
            &sandbox,
            &scratch,
            &[PathBuf::from("bin/run.sh")],
            &[],
            "feat/x",
            "first",
            None,
        )
        .unwrap();
        assert_eq!(resolve_branch_tip(&gp, "feat/x").unwrap().as_deref(), Some(c1.as_str()));

        // Verify executable mode 100755 was preserved on the branch tree.
        let ls_tree = Command::new("/usr/bin/git")
            .current_dir(&tmp)
            .args(["ls-tree", &c1, "bin/run.sh"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&ls_tree.stdout).starts_with("100755 blob "));

        // Concurrent creator with expected_old_oid = None must fail CAS instead of clobbering c1!
        fs::write(sandbox.join("c.ts"), "export const c = 1;\n").unwrap();
        let err = commit_sandbox_to_branch(
            &gp,
            &sandbox,
            &scratch,
            &[PathBuf::from("c.ts")],
            &[],
            "feat/x",
            "stale create",
            None,
        )
        .unwrap_err();
        assert!(err.contains("conflict"), "expected CAS conflict, got: {err}");
        assert_eq!(resolve_branch_tip(&gp, "feat/x").unwrap().as_deref(), Some(c1.as_str()));

        // Sequential commit advancing c1 -> c2 succeeds and keeps BOTH bin/run.sh and c.ts!
        let (_, c2) = commit_sandbox_to_branch(
            &gp,
            &sandbox,
            &scratch,
            &[PathBuf::from("c.ts")],
            &[],
            "feat/x",
            "second",
            Some(&c1),
        )
        .unwrap();
        assert_eq!(resolve_branch_tip(&gp, "feat/x").unwrap().as_deref(), Some(c2.as_str()));
        let parent_out = Command::new("/usr/bin/git")
            .current_dir(&tmp)
            .args(["rev-parse", &format!("{c2}^1")])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&parent_out.stdout).trim(), c1);
        assert_eq!(
            read_blob_at_commit(&gp, &c2, "bin/run.sh").unwrap(),
            "#!/bin/sh\necho ok\n"
        );
        assert_eq!(
            read_blob_at_commit(&gp, &c2, "c.ts").unwrap(),
            "export const c = 1;\n"
        );

        // Stale update against old tip c1 must fail CAS now that tip is c2!
        fs::write(sandbox.join("a.ts"), "export const a = 2;\n").unwrap();
        let stale_err = commit_sandbox_to_branch(
            &gp,
            &sandbox,
            &scratch,
            &[PathBuf::from("a.ts")],
            &[],
            "feat/x",
            "stale advance",
            Some(&c1),
        )
        .unwrap_err();
        assert!(stale_err.contains("conflict"), "expected CAS conflict, got: {stale_err}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sync_slot_to_commit_restores_dirty_worktree_to_head_and_materializes_branch_tip() {
        let tmp = std::env::temp_dir().join(format!(
            "txd_git_sync_ref_{}_{}",
            std::process::id(),
            now_nanos()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let run = |args: &[&str]| {
            let s = Command::new("/usr/bin/git")
                .current_dir(&tmp)
                .args(args)
                .status()
                .unwrap();
            assert!(s.success());
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "Test"]);
        fs::write(tmp.join("a.ts"), "export const a = 1;\n").unwrap();
        fs::write(tmp.join("b.ts"), "export const b = 1;\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "--no-verify", "-m", "init"]);

        let gp = GitPaths::resolve(&tmp).unwrap();
        let head = head_commit_sha(&tmp);

        // Create branch commit modifying b.ts = 2.
        let scratch = tmp.join(".scratch");
        let seed_sandbox = tmp.join(".seed_sandbox");
        fs::create_dir_all(&scratch).unwrap();
        fs::create_dir_all(&seed_sandbox).unwrap();
        fs::write(seed_sandbox.join("b.ts"), "export const b = 2;\n").unwrap();
        let (_, br_oid) = commit_sandbox_to_branch(
            &gp,
            &seed_sandbox,
            &scratch,
            &[PathBuf::from("b.ts")],
            &[],
            "feat/y",
            "branch b=2",
            None,
        )
        .unwrap();

        // Dirty live worktree: modify a.ts, add untracked junk.ts, delete b.ts.
        fs::write(tmp.join("a.ts"), "export const a = 999;\n").unwrap();
        fs::write(tmp.join("junk.ts"), "export const junk = true;\n").unwrap();
        fs::remove_file(tmp.join("b.ts")).unwrap();
        let dirty = list_worktree_dirty_paths(&gp).unwrap();

        // Simulate slot mirroring dirty live worktree.
        let slot = tmp.join(".slot_repo");
        fs::create_dir_all(&slot).unwrap();
        fs::write(slot.join("a.ts"), "export const a = 999;\n").unwrap();
        fs::write(slot.join("junk.ts"), "export const junk = true;\n").unwrap();

        // 1. Syncing to HEAD restores a.ts=1, b.ts=1 and deletes untracked junk.ts.
        let plan_head = sync_slot_to_commit(&gp, &head, &dirty, &slot, &scratch).unwrap();
        assert_eq!(fs::read_to_string(slot.join("a.ts")).unwrap(), "export const a = 1;\n");
        assert_eq!(fs::read_to_string(slot.join("b.ts")).unwrap(), "export const b = 1;\n");
        assert!(!slot.join("junk.ts").exists());
        assert!(plan_head.remove_paths.contains(&PathBuf::from("junk.ts")));

        // 2. Syncing to branch tip restores a.ts=1, materializes b.ts=2, removes junk.ts.
        fs::write(slot.join("a.ts"), "export const a = 999;\n").unwrap();
        fs::write(slot.join("junk.ts"), "export const junk = true;\n").unwrap();
        let _plan_br = sync_slot_to_commit(&gp, &br_oid, &dirty, &slot, &scratch).unwrap();
        assert_eq!(fs::read_to_string(slot.join("a.ts")).unwrap(), "export const a = 1;\n");
        assert_eq!(fs::read_to_string(slot.join("b.ts")).unwrap(), "export const b = 2;\n");
        assert!(!slot.join("junk.ts").exists());

        let _ = fs::remove_dir_all(&tmp);
    }
}
