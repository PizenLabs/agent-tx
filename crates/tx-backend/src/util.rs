//! Shared helpers for the directory-based adapters.

use std::path::Path;

use anyhow::{Context, Result};

/// Copy every non-excluded file from `source` into `dest`, preserving the
/// relative layout. When `clone` is set, CoW clone (`clonefile` on macOS) is
/// attempted first, falling back to a plain copy.
pub(crate) fn copy_tree(
    source: &Path,
    dest: &Path,
    excludes: &[String],
    clone: bool,
) -> Result<()> {
    std::fs::create_dir_all(dest).with_context(|| format!("creating shadow {}", dest.display()))?;
    let files = tx_core::fsutil::collect_files(source, excludes)?;
    for (rel, abs) in files {
        let target = dest.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        if clone {
            clone_or_copy(&abs, &target)?;
        } else {
            std::fs::copy(&abs, &target)
                .with_context(|| format!("copying {} -> {}", abs.display(), target.display()))?;
        }
    }
    Ok(())
}

/// CoW-clone a file when possible (macOS `clonefile`), else plain copy.
pub(crate) fn clone_or_copy(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let csrc = std::ffi::CString::new(src.as_os_str().as_encoded_bytes())
            .map_err(|_| anyhow::anyhow!("path contains NUL: {}", src.display()))?;
        let cdst = std::ffi::CString::new(dst.as_os_str().as_encoded_bytes())
            .map_err(|_| anyhow::anyhow!("path contains NUL: {}", dst.display()))?;
        let rc = unsafe { libc::clonefile(csrc.as_ptr(), cdst.as_ptr(), 0) };
        if rc == 0 {
            return Ok(());
        }
        // Fall through to a plain copy on EOPNOTSUPP / EXDEV / etc.
    }
    std::fs::copy(src, dst)
        .with_context(|| format!("copying {} -> {}", src.display(), dst.display()))?;
    Ok(())
}

/// Make `dst` contain exactly the files of `src` (same relative layout and
/// content), deleting files that exist in `dst` but not in `src`, while
/// leaving `preserved` relative paths untouched.
pub(crate) fn sync_dir(src: &Path, dst: &Path, preserved: &[&str]) -> Result<()> {
    copy_tree(src, dst, &[], false)?;
    let src_files: std::collections::HashSet<String> = tx_core::fsutil::collect_files(src, &[])?
        .into_iter()
        .map(|(rel, _)| rel)
        .collect();
    for (rel, abs) in tx_core::fsutil::collect_files(dst, &[])? {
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
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(&path)
                .with_context(|| format!("removing {}", path.display()))?;
        } else {
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
    }
    Ok(())
}

/// Remove a directory tree, tolerating a missing target.
pub(crate) fn remove_tree(path: &Path) -> Result<()> {
    if path.exists() {
        std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(())
}
