use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn remove_existing_path(dst: &Path) -> io::Result<()> {
    if dst.exists() || dst.is_symlink() {
        if dst.is_dir() && !dst.is_symlink() {
            fs::remove_dir_all(dst)?;
        } else {
            fs::remove_file(dst)?;
        }
    }
    Ok(())
}

/// Clones a file or entire directory tree via APFS `clonefile(2)` on macOS.
/// `dst` MUST reside outside `src` on the same APFS volume.
#[cfg(target_os = "macos")]
pub fn clone_path_cow(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    const CLONE_NOFOLLOW: u32 = 0x0001;

    remove_existing_path(dst)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }

    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in src path"))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in dst path"))?;

    let rc = unsafe { libc::clonefile(c_src.as_ptr(), c_dst.as_ptr(), CLONE_NOFOLLOW) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Clones a file or directory tree on Linux using `FICLONE` ioctl reflinks when supported,
/// falling back on `EXDEV`/`EOPNOTSUPP` to hardlinks under `node_modules` and permission-preserving
/// copies elsewhere.
#[cfg(target_os = "linux")]
pub fn clone_path_cow(src: &Path, dst: &Path) -> io::Result<()> {
    remove_existing_path(dst)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    clone_tree_linux(src, dst, path_has_node_modules(src))
}

#[cfg(target_os = "linux")]
fn clone_tree_linux(src: &Path, dst: &Path, in_node_modules: bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let ft = meta.file_type();

    if ft.is_symlink() {
        let target = fs::read_link(src)?;
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }

    if ft.is_dir() {
        fs::create_dir_all(dst)?;
        let _ = fs::set_permissions(dst, meta.permissions());
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let name = entry.file_name();
            let child_in_nm = in_node_modules || name == "node_modules";
            clone_tree_linux(&entry.path(), &dst.join(&name), child_in_nm)?;
        }
        return Ok(());
    }

    clone_file_linux(src, dst, meta.permissions(), in_node_modules)
}

#[cfg(target_os = "linux")]
fn clone_file_linux(
    src: &Path,
    dst: &Path,
    perms: fs::Permissions,
    in_node_modules: bool,
) -> io::Result<()> {
    use std::fs::{File, OpenOptions};
    use std::os::unix::io::AsRawFd;

    const FICLONE: libc::c_ulong = 0x4004_9409;

    let src_file = File::open(src)?;
    let dst_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)?;

    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE as _, src_file.as_raw_fd()) };
    if rc == 0 {
        drop(dst_file);
        fs::set_permissions(dst, perms)?;
        return Ok(());
    }

    let err = io::Error::last_os_error();
    drop(dst_file);
    let _ = fs::remove_file(dst);

    match err.raw_os_error() {
        Some(libc::EXDEV) | Some(libc::EOPNOTSUPP) | Some(libc::EINVAL) => {
            if in_node_modules && fs::hard_link(src, dst).is_ok() {
                return Ok(());
            }
            fs::copy(src, dst)?;
            fs::set_permissions(dst, perms)?;
            Ok(())
        }
        _ => Err(err),
    }
}

/// Fallback recursive clone for other Unix targets without APFS `clonefile` or Linux `FICLONE`.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn clone_path_cow(src: &Path, dst: &Path) -> io::Result<()> {
    remove_existing_path(dst)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    clone_tree_fallback(src, dst, path_has_node_modules(src))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clone_tree_fallback(src: &Path, dst: &Path, in_node_modules: bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src)?;
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    if ft.is_dir() {
        fs::create_dir_all(dst)?;
        let _ = fs::set_permissions(dst, meta.permissions());
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let name = entry.file_name();
            let child_in_nm = in_node_modules || name == "node_modules";
            clone_tree_fallback(&entry.path(), &dst.join(&name), child_in_nm)?;
        }
        return Ok(());
    }
    if in_node_modules && fs::hard_link(src, dst).is_ok() {
        return Ok(());
    }
    fs::copy(src, dst)?;
    fs::set_permissions(dst, meta.permissions())?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn path_has_node_modules(path: &Path) -> bool {
    path.components()
        .any(|c| c.as_os_str() == "node_modules")
}

/// Resolves a slots directory guaranteed to sit on the same filesystem volume as `worktree_root`
/// so CoW clones never fail with `EXDEV` on external SSDs or separate mount points.
#[allow(dead_code)]
pub fn resolve_same_volume_slots_root(worktree_root: &Path) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let default_base = PathBuf::from(home).join(".txd/slots");
    let _ = fs::create_dir_all(&default_base);

    let wt_dev = fs::metadata(worktree_root).ok().map(|m| m.dev());
    let base_dev = fs::metadata(&default_base).ok().map(|m| m.dev());
    select_slots_root_by_dev(worktree_root, &default_base, wt_dev, base_dev)
}

fn select_slots_root_by_dev(
    worktree_root: &Path,
    default_base: &Path,
    wt_dev: Option<u64>,
    base_dev: Option<u64>,
) -> PathBuf {
    let repo_hash = &blake3::hash(worktree_root.to_string_lossy().as_bytes()).to_hex()[..12];
    match (wt_dev, base_dev) {
        (Some(w), Some(b)) if w != b => {
            if let Some(parent) = worktree_root.parent() {
                parent.join(".txd-slots").join(repo_hash)
            } else {
                default_base.join(repo_hash)
            }
        }
        _ => default_base.join(repo_hash),
    }
}

/// Atomically promotes verified writes, renames, and deletions from a slot sandbox into the live
/// worktree, preserving executable mode bits and pruning newly-empty parent directories.
pub fn promote_mutations_atomic(
    sandbox_repo: &Path,
    live_repo: &Path,
    written_rel_paths: &[PathBuf],
    deleted_rel_paths: &[PathBuf],
) -> io::Result<()> {
    let pid = std::process::id();
    for rel in written_rel_paths {
        let src_file = sandbox_repo.join(rel);
        let dst_file = live_repo.join(rel);
        if let Some(parent) = dst_file.parent() {
            fs::create_dir_all(parent)?;
        }

        let existing_dst_mode = fs::metadata(&dst_file).ok().map(|m| m.permissions().mode());
        let src_mode = fs::metadata(&src_file).ok().map(|m| m.permissions().mode());
        let exec_bits = (existing_dst_mode.unwrap_or(0) | src_mode.unwrap_or(0)) & 0o111;

        let tmp_name = format!(
            ".{}.txd.{}.tmp",
            dst_file.file_name().unwrap_or_default().to_string_lossy(),
            pid
        );
        let tmp_dst = dst_file.with_file_name(tmp_name);
        unlink_if_exists(&tmp_dst)?;

        if clone_path_cow(&src_file, &tmp_dst).is_err() {
            unlink_if_exists(&tmp_dst)?;
            fs::copy(&src_file, &tmp_dst)?;
        }

        if exec_bits != 0 {
            let cur_mode = fs::metadata(&tmp_dst)?.permissions().mode();
            if (cur_mode & exec_bits) != exec_bits {
                fs::set_permissions(&tmp_dst, fs::Permissions::from_mode(cur_mode | exec_bits))?;
            }
        }

        fs::rename(&tmp_dst, &dst_file)?;
    }

    let mut deleted_files = Vec::new();
    for rel in deleted_rel_paths {
        if written_rel_paths.contains(rel) {
            continue;
        }
        let dst_file = live_repo.join(rel);
        if dst_file.exists() || dst_file.is_symlink() {
            fs::remove_file(&dst_file)?;
            deleted_files.push(dst_file);
        }
    }

    for dst_file in deleted_files {
        prune_empty_parents(&dst_file, live_repo);
    }
    Ok(())
}

fn unlink_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn prune_empty_parents(deleted_file: &Path, live_repo: &Path) {
    let mut cur = deleted_file.parent();
    while let Some(dir) = cur {
        if dir == live_repo || !dir.starts_with(live_repo) {
            break;
        }
        match fs::remove_dir(dir) {
            Ok(()) => cur = dir.parent(),
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn make_temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "txd_cow_test_{}_{}_{}",
            tag,
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn same_volume_and_cross_volume_slots_root_resolution() {
        let dir = make_temp_dir("vol");
        let worktree = dir.join("my-repo");
        fs::create_dir_all(&worktree).unwrap();
        let expected_hash =
            &blake3::hash(worktree.to_string_lossy().as_bytes()).to_hex()[..12];

        let default_base = PathBuf::from("/Users/test/.txd/slots");
        let same = select_slots_root_by_dev(&worktree, &default_base, Some(10), Some(10));
        assert_eq!(same, default_base.join(expected_hash));

        let cross = select_slots_root_by_dev(&worktree, &default_base, Some(42), Some(10));
        assert_eq!(cross, dir.join(".txd-slots").join(expected_hash));

        // Real filesystem call returns a deterministic hash suffix on this host
        let real = resolve_same_volume_slots_root(&worktree);
        assert_eq!(real.file_name().unwrap().to_string_lossy(), expected_hash);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn promote_preserves_exec_bits_and_prunes_empty_parent_dirs() {
        let dir = make_temp_dir("promote");
        let sandbox = dir.join("sandbox");
        let live = dir.join("live");
        fs::create_dir_all(sandbox.join("scripts")).unwrap();
        fs::create_dir_all(live.join("scripts")).unwrap();
        fs::create_dir_all(live.join("src/nested/deep")).unwrap();
        fs::create_dir_all(live.join("src/keep")).unwrap();

        // Existing executable in live, non-exec updated file in sandbox -> preserve 0o111
        let live_script = live.join("scripts/run.sh");
        fs::write(&live_script, "#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&live_script, fs::Permissions::from_mode(0o755)).unwrap();

        let sandbox_script = sandbox.join("scripts/run.sh");
        fs::write(&sandbox_script, "#!/bin/sh\necho new\n").unwrap();
        fs::set_permissions(&sandbox_script, fs::Permissions::from_mode(0o644)).unwrap();

        // New executable file created only in sandbox -> preserve 0o111 from src
        let sandbox_new = sandbox.join("scripts/new.sh");
        fs::write(&sandbox_new, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&sandbox_new, fs::Permissions::from_mode(0o755)).unwrap();

        // File to delete inside nested empty dirs, plus sibling dir that must remain
        fs::write(live.join("src/nested/deep/obsolete.ts"), "export const x = 1;\n").unwrap();
        fs::write(live.join("src/keep/stay.ts"), "export const y = 2;\n").unwrap();

        promote_mutations_atomic(
            &sandbox,
            &live,
            &[
                PathBuf::from("scripts/run.sh"),
                PathBuf::from("scripts/new.sh"),
            ],
            &[PathBuf::from("src/nested/deep/obsolete.ts")],
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(&live_script).unwrap(),
            "#!/bin/sh\necho new\n"
        );
        assert_ne!(fs::metadata(&live_script).unwrap().permissions().mode() & 0o111, 0);
        assert_ne!(
            fs::metadata(live.join("scripts/new.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );

        assert!(!live.join("src/nested/deep/obsolete.ts").exists());
        assert!(!live.join("src/nested/deep").exists());
        assert!(!live.join("src/nested").exists());
        assert!(live.join("src/keep/stay.ts").is_file());
        assert!(live.is_dir());

        // Deleting the last remaining file under `src/keep` prunes `src/keep` and `src`
        // while stopping strictly below `live`.
        promote_mutations_atomic(&sandbox, &live, &[], &[PathBuf::from("src/keep/stay.ts")])
            .unwrap();
        assert!(!live.join("src").exists());
        assert!(live.is_dir());

        let _ = fs::remove_dir_all(&dir);
    }
}
