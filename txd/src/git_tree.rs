use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// Computes exact Git tree SHA for `sandbox_repo` using an isolated temporary index file stored
/// in `scratch_dir` (never inside `sandbox_repo/.git`, which is a plain file in `git worktree`s!).
pub fn compute_sandbox_tree_sha(
    git_paths: &GitPaths,
    sandbox_repo: &Path,
    scratch_dir: &Path,
    written_rel_paths: &[PathBuf],
    deleted_rel_paths: &[PathBuf],
) -> Result<String, String> {
    let tx_index = scratch_dir.join(format!(
        "txd_idx_{}_{}",
        std::process::id(),
        now_nanos()
    ));
    let base_index = git_paths.git_dir.join("index");
    if base_index.exists() {
        fs::copy(&base_index, &tx_index).map_err(|e| e.to_string())?;
    }

    if !deleted_rel_paths.is_empty() {
        let rm_out = Command::new("/usr/bin/git")
            .current_dir(sandbox_repo)
            .env("GIT_DIR", &git_paths.git_dir)
            .env("GIT_WORK_TREE", sandbox_repo)
            .env("GIT_INDEX_FILE", &tx_index)
            .args(["update-index", "--force-remove", "--"])
            .args(deleted_rel_paths)
            .output()
            .map_err(|e| e.to_string())?;
        if !rm_out.status.success() {
            let _ = fs::remove_file(&tx_index);
            return Err(String::from_utf8_lossy(&rm_out.stderr).into_owned());
        }
    }

    if !written_rel_paths.is_empty() {
        let add_out = Command::new("/usr/bin/git")
            .current_dir(sandbox_repo)
            .env("GIT_DIR", &git_paths.git_dir)
            .env("GIT_WORK_TREE", sandbox_repo)
            .env("GIT_INDEX_FILE", &tx_index)
            .args(["add", "--"])
            .args(written_rel_paths)
            .output()
            .map_err(|e| e.to_string())?;
        if !add_out.status.success() {
            let _ = fs::remove_file(&tx_index);
            return Err(String::from_utf8_lossy(&add_out.stderr).into_owned());
        }
    }

    let wt_out = Command::new("/usr/bin/git")
        .current_dir(sandbox_repo)
        .env("GIT_DIR", &git_paths.git_dir)
        .env("GIT_WORK_TREE", sandbox_repo)
        .env("GIT_INDEX_FILE", &tx_index)
        .arg("write-tree")
        .output()
        .map_err(|e| e.to_string())?;

    let _ = fs::remove_file(&tx_index);
    if !wt_out.status.success() {
        return Err(String::from_utf8_lossy(&wt_out.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&wt_out.stdout).trim().to_string())
}

/// Commits verified writes, renames, and deletions from `sandbox_repo` directly onto
/// `refs/heads/<branch_name>` without touching the live worktree or `.git/index`.
pub fn commit_sandbox_to_branch(
    git_paths: &GitPaths,
    sandbox_repo: &Path,
    scratch_dir: &Path,
    written_rel_paths: &[PathBuf],
    deleted_rel_paths: &[PathBuf],
    branch_name: &str,
    message: &str,
) -> Result<(String, String), String> {
    let tx_index = scratch_dir.join(format!(
        "txd_br_idx_{}_{}",
        branch_name.replace('/', "_"),
        now_nanos()
    ));

    let read_out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_INDEX_FILE", &tx_index)
        .args(["read-tree", "HEAD"])
        .output()
        .map_err(|e| e.to_string())?;
    if !read_out.status.success() {
        let _ = fs::remove_file(&tx_index);
        return Err(String::from_utf8_lossy(&read_out.stderr).into_owned());
    }

    if !deleted_rel_paths.is_empty() {
        let rm_out = Command::new("/usr/bin/git")
            .current_dir(&git_paths.worktree_root)
            .env("GIT_INDEX_FILE", &tx_index)
            .args(["update-index", "--force-remove", "--"])
            .args(deleted_rel_paths)
            .output()
            .map_err(|e| e.to_string())?;
        if !rm_out.status.success() {
            let _ = fs::remove_file(&tx_index);
            return Err(String::from_utf8_lossy(&rm_out.stderr).into_owned());
        }
    }

    for rel in written_rel_paths {
        let abs_sandbox_file = sandbox_repo.join(rel);
        let hash_out = Command::new("/usr/bin/git")
            .current_dir(&git_paths.worktree_root)
            .arg("hash-object")
            .arg("-w")
            .arg(&abs_sandbox_file)
            .output()
            .map_err(|e| e.to_string())?;
        if !hash_out.status.success() {
            let _ = fs::remove_file(&tx_index);
            return Err(String::from_utf8_lossy(&hash_out.stderr).into_owned());
        }
        let blob_sha = String::from_utf8_lossy(&hash_out.stdout).trim().to_string();
        let rel_str = rel.to_string_lossy().replace('\\', "/");

        let upd = Command::new("/usr/bin/git")
            .current_dir(&git_paths.worktree_root)
            .env("GIT_INDEX_FILE", &tx_index)
            .args([
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob_sha},{rel_str}"),
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if !upd.status.success() {
            let _ = fs::remove_file(&tx_index);
            return Err(String::from_utf8_lossy(&upd.stderr).into_owned());
        }
    }

    let wt_out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .env("GIT_INDEX_FILE", &tx_index)
        .arg("write-tree")
        .output()
        .map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&tx_index);
    if !wt_out.status.success() {
        return Err(String::from_utf8_lossy(&wt_out.stderr).into_owned());
    }
    let tree_sha = String::from_utf8_lossy(&wt_out.stdout).trim().to_string();

    let parent_sha = head_commit_sha(&git_paths.worktree_root);
    let ct_out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .args(["commit-tree", &tree_sha, "-p", &parent_sha, "-m", message])
        .output()
        .map_err(|e| e.to_string())?;
    if !ct_out.status.success() {
        return Err(String::from_utf8_lossy(&ct_out.stderr).into_owned());
    }
    let commit_sha = String::from_utf8_lossy(&ct_out.stdout).trim().to_string();

    let ref_name = format!("refs/heads/{branch_name}");
    let ur_out = Command::new("/usr/bin/git")
        .current_dir(&git_paths.worktree_root)
        .args(["update-ref", &ref_name, &commit_sha])
        .output()
        .map_err(|e| e.to_string())?;
    if !ur_out.status.success() {
        return Err(String::from_utf8_lossy(&ur_out.stderr).into_owned());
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
