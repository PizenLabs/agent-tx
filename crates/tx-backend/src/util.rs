//! Shared helpers for the directory-based adapters.

use std::path::{Component, Path};

use anyhow::{Context, Result};
use tx_core::fsutil::WalkKind;

/// Copy every included entry from `source` into `dest`, preserving the
/// relative layout (regular files and safe workspace-internal symlinks).
/// When `clone` is set, a platform CoW/reflink clone is attempted first with
/// an automatic fallback to a plain copy.
pub(crate) fn copy_tree(
    source: &Path,
    dest: &Path,
    excludes: &[String],
    clone: bool,
) -> Result<()> {
    if let Ok(md) = std::fs::symlink_metadata(dest) {
        if md.file_type().is_symlink() {
            std::fs::remove_file(dest)
                .with_context(|| format!("removing symlink {}", dest.display()))?;
        }
    }
    std::fs::create_dir_all(dest).with_context(|| format!("creating shadow {}", dest.display()))?;
    let entries = tx_core::fsutil::collect_entries(source, excludes)?;
    for entry in entries {
        let rel_path = Path::new(&entry.rel);
        if let Some(parent_rel) = rel_path.parent() {
            ensure_safe_parent(dest, parent_rel)?;
        }
        let target = dest.join(rel_path);
        match entry.kind {
            WalkKind::File => {
                ensure_replaceable_file(&target)?;
                if clone {
                    clone_or_copy(&entry.abs, &target)?;
                } else {
                    std::fs::copy(&entry.abs, &target).with_context(|| {
                        format!("copying {} -> {}", entry.abs.display(), target.display())
                    })?;
                }
            }
            WalkKind::Symlink(link_target) => {
                remove_existing(&target)?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(&link_target, &target).with_context(|| {
                    format!("creating symlink {} -> {}", target.display(), link_target)
                })?;
                #[cfg(not(unix))]
                {
                    let _ = link_target;
                    anyhow::bail!("symlink copying requires Unix");
                }
            }
        }
    }
    Ok(())
}

/// Ensure every component of `parent_rel` under `dest` is a real directory,
/// removing symlinks/files that a shadow command may have planted so a copy
/// can never follow a symlink out of the destination tree.
fn ensure_safe_parent(dest: &Path, parent_rel: &Path) -> Result<()> {
    let mut cur = dest.to_path_buf();
    for comp in parent_rel.components() {
        match comp {
            Component::Normal(c) => cur.push(c),
            Component::CurDir => continue,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("refusing unsafe relative path {}", parent_rel.display());
            }
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(md) if md.file_type().is_dir() => {}
            Ok(_) => {
                remove_existing(&cur)?;
                std::fs::create_dir(&cur).with_context(|| format!("creating {}", cur.display()))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur).with_context(|| format!("creating {}", cur.display()))?;
            }
            Err(e) => return Err(e).with_context(|| format!("inspecting {}", cur.display())),
        }
    }
    Ok(())
}

/// If `target` is a symlink or directory, remove it without following.
fn ensure_replaceable_file(target: &Path) -> Result<()> {
    match std::fs::symlink_metadata(target) {
        Ok(md) if md.file_type().is_symlink() || md.file_type().is_dir() => remove_existing(target),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", target.display())),
    }
}

fn remove_existing(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_dir() && !md.file_type().is_symlink() => {
            std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
        }
        Ok(_) => std::fs::remove_file(path).with_context(|| format!("removing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", path.display())),
    }
}

/// CoW/reflink-clone a file when supported, else plain copy.
pub(crate) fn clone_or_copy(src: &Path, dst: &Path) -> Result<()> {
    if try_clone(src, dst) {
        return Ok(());
    }
    std::fs::copy(src, dst)
        .with_context(|| format!("copying {} -> {}", src.display(), dst.display()))?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn try_clone(src: &Path, dst: &Path) -> bool {
    if std::fs::symlink_metadata(dst).is_ok() {
        // clonefile requires a non-existent destination; let std::fs::copy
        // overwrite when a stale file is present.
        return false;
    }
    let Ok(csrc) = std::ffi::CString::new(src.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let Ok(cdst) = std::ffi::CString::new(dst.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    unsafe { libc::clonefile(csrc.as_ptr(), cdst.as_ptr(), 0) == 0 }
}

#[cfg(target_os = "linux")]
fn try_clone(src: &Path, dst: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    // _IOW(0x94, 9, int) — FICLONE from linux/fs.h.
    const FICLONE: libc::c_ulong = 0x4004_9409;
    let Ok(src_file) = std::fs::File::open(src) else {
        return false;
    };
    let Ok(md) = std::fs::metadata(src) else {
        return false;
    };
    let Ok(dst_file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
    else {
        return false;
    };
    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE as _, src_file.as_raw_fd()) };
    drop(dst_file);
    if rc == 0 {
        let _ = std::fs::set_permissions(dst, md.permissions());
        true
    } else {
        let _ = std::fs::remove_file(dst);
        false
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn try_clone(_src: &Path, _dst: &Path) -> bool {
    false
}

/// Make `dst` contain exactly the files of `src` (same relative layout and
/// content), deleting files that exist in `dst` but not in `src`, while
/// leaving `preserved` relative paths untouched.
pub(crate) fn sync_dir(src: &Path, dst: &Path, preserved: &[&str]) -> Result<()> {
    copy_tree(src, dst, &[], false)?;
    let src_files: std::collections::HashSet<String> = tx_core::fsutil::collect_entries(src, &[])?
        .into_iter()
        .map(|e| e.rel)
        .collect();
    for (rel, abs) in tx_core::fsutil::collect_entries(dst, &[])?
        .into_iter()
        .map(|e| (e.rel, e.abs))
    {
        if preserved.iter().any(|p| *p == rel) {
            continue;
        }
        if !src_files.contains(&rel) {
            std::fs::remove_file(&abs)
                .with_context(|| format!("removing stale {}", abs.display()))?;
        }
    }
    Ok(())
}

/// Remove every entry under `dir`, leaving `dir` itself in place.
pub(crate) fn clear_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => {
                std::fs::remove_dir_all(&path)
                    .with_context(|| format!("removing {}", path.display()))?;
            }
            _ => {
                std::fs::remove_file(&path)
                    .with_context(|| format!("removing {}", path.display()))?;
            }
        }
    }
    Ok(())
}

/// Remove a directory tree, tolerating a missing target and never following a
/// symlink at `path`.
pub(crate) fn remove_tree(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_dir() && !md.file_type().is_symlink() => {
            std::fs::remove_dir_all(path)
                .with_context(|| format!("removing {}", path.display()))?;
        }
        Ok(_) => {
            std::fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("inspecting {}", path.display())),
    }
    Ok(())
}
