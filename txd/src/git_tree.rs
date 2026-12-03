use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Computes exact Git tree SHA for `sandbox_repo` using an isolated temporary index file,
/// guaranteeing zero `.git/index.lock` contention on the developer's live repo.
pub fn compute_sandbox_tree_sha(
    sandbox_repo: &Path,
    touched_rel_paths: &[PathBuf],
) -> Result<String, String> {
    let git_dir = sandbox_repo.join(".git");
    let tx_index = git_dir.join(format!("txd_index_{}", std::process::id()));
    let base_index = git_dir.join("index");
    if base_index.exists() {
        fs::copy(&base_index, &tx_index).map_err(|e| e.to_string())?;
    }

    let add_out = Command::new("/usr/bin/git")
        .current_dir(sandbox_repo)
        .env("GIT_INDEX_FILE", &tx_index)
        .arg("add")
        .arg("--")
        .args(touched_rel_paths)
        .output()
        .map_err(|e| e.to_string())?;

    if !add_out.status.success() {
        let _ = fs::remove_file(&tx_index);
        return Err(String::from_utf8_lossy(&add_out.stderr).into_owned());
    }

    let wt_out = Command::new("/usr/bin/git")
        .current_dir(sandbox_repo)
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

/// Writes all blobs & trees from `sandbox_repo` into `live_repo`'s object store and creates/updates
/// `refs/heads/<branch_name>` via `git commit-tree` + `git update-ref` WITHOUT touching `live_repo`'s
/// working directory or `.git/index`! Enables 4+ agents committing branches in true parallel.
pub fn commit_sandbox_to_branch(
    sandbox_repo: &Path,
    live_repo: &Path,
    touched_rel_paths: &[PathBuf],
    branch_name: &str,
    message: &str,
) -> Result<(String, String), String> {
    let live_git_dir = live_repo.join(".git");
    let tx_index = live_git_dir.join(format!(
        "txd_branch_idx_{}_{}",
        branch_name.replace('/', "_"),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));

    // Read current HEAD tree into isolated temp index inside live_repo/.git
    let read_out = Command::new("/usr/bin/git")
        .current_dir(live_repo)
        .env("GIT_INDEX_FILE", &tx_index)
        .args(["read-tree", "HEAD"])
        .output()
        .map_err(|e| e.to_string())?;
    if !read_out.status.success() {
        let _ = fs::remove_file(&tx_index);
        return Err(String::from_utf8_lossy(&read_out.stderr).into_owned());
    }

    // Hash each verified sandbox file directly into live_repo/.git/objects and update temp index
    for rel in touched_rel_paths {
        let abs_sandbox_file = sandbox_repo.join(rel);
        let hash_out = Command::new("/usr/bin/git")
            .current_dir(live_repo)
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
            .current_dir(live_repo)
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
        .current_dir(live_repo)
        .env("GIT_INDEX_FILE", &tx_index)
        .arg("write-tree")
        .output()
        .map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&tx_index);
    if !wt_out.status.success() {
        return Err(String::from_utf8_lossy(&wt_out.stderr).into_owned());
    }
    let tree_sha = String::from_utf8_lossy(&wt_out.stdout).trim().to_string();

    let head_out = Command::new("/usr/bin/git")
        .current_dir(live_repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|e| e.to_string())?;
    let parent_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_string();

    let ct_out = Command::new("/usr/bin/git")
        .current_dir(live_repo)
        .args(["commit-tree", &tree_sha, "-p", &parent_sha, "-m", message])
        .output()
        .map_err(|e| e.to_string())?;
    if !ct_out.status.success() {
        return Err(String::from_utf8_lossy(&ct_out.stderr).into_owned());
    }
    let commit_sha = String::from_utf8_lossy(&ct_out.stdout).trim().to_string();

    let ref_name = format!("refs/heads/{branch_name}");
    let ur_out = Command::new("/usr/bin/git")
        .current_dir(live_repo)
        .args(["update-ref", &ref_name, &commit_sha])
        .output()
        .map_err(|e| e.to_string())?;
    if !ur_out.status.success() {
        return Err(String::from_utf8_lossy(&ur_out.stderr).into_owned());
    }

    Ok((tree_sha, commit_sha))
}

pub fn compute_lockfile_hash(repo_root: &Path) -> String {
    for name in ["bun.lock", "pnpm-lock.yaml", "package-lock.json", "Cargo.lock"] {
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

/// Installs PATH shims inside `.git/info/txd/shims/` so legacy agent shell commands
/// (`git commit`, `git push`) skip redundant Husky hooks ONLY when a valid SQLite TreeSHA receipt exists.
pub fn install_shims(repo_root: &Path, txd_bin: &Path) -> Result<PathBuf, String> {
    let shims_dir = repo_root.join(".git/info/txd/shims");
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

  if [[ -n "$TREE_SHA" ]] && "$TXD_BIN" check-receipt "$TREE_SHA" >/dev/null 2>&1; then
    export GIT_CONFIG_PARAMETERS="'core.hooksPath=/dev/null'"
  fi
fi

exec "$REAL_GIT" "$@"
"#
    );
    fs::write(&git_shim, git_script).map_err(|e| e.to_string())?;
    fs::set_permissions(&git_shim, fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;

    // Also install `txd` symlink in shims dir for convenience
    let txd_link = shims_dir.join("txd");
    let _ = fs::remove_file(&txd_link);
    let _ = std::os::unix::fs::symlink(txd_bin, &txd_link);

    Ok(shims_dir)
}
