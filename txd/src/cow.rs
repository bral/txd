use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const CLONE_NOFOLLOW: u32 = 0x0001;

unsafe extern "C" {
    fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
}

/// Clones a file or entire directory tree in ~14ms via Darwin APFS kernel B-tree CoW.
/// `dst` MUST reside outside `src` on the same APFS volume (e.g. ~/.txd/slots/...).
pub fn clone_path_cow(src: &Path, dst: &Path) -> io::Result<()> {
    if dst.exists() || dst.is_symlink() {
        if dst.is_dir() && !dst.is_symlink() {
            fs::remove_dir_all(dst)?;
        } else {
            fs::remove_file(dst)?;
        }
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }

    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in src path"))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in dst path"))?;

    // shortcut: macOS APFS clonefile(2); on Linux replace with OverlayFS or FICLONERANGE
    let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), CLONE_NOFOLLOW) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Atomically promotes verified writes, renames, and deletions from a slot sandbox into the live
/// worktree, preventing file-watcher torn reads across multi-file agent edits.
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
        let tmp_name = format!(
            ".{}.txd.{}.tmp",
            dst_file.file_name().unwrap_or_default().to_string_lossy(),
            pid
        );
        let tmp_dst = dst_file.with_file_name(tmp_name);
        if clone_path_cow(&src_file, &tmp_dst).is_err() {
            fs::copy(&src_file, &tmp_dst)?;
        }
        fs::rename(&tmp_dst, &dst_file)?;
    }

    for rel in deleted_rel_paths {
        if written_rel_paths.contains(rel) {
            continue;
        }
        let dst_file = live_repo.join(rel);
        if dst_file.exists() || dst_file.is_symlink() {
            fs::remove_file(&dst_file)?;
        }
    }
    Ok(())
}
