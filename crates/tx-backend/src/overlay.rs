//! Linux `overlayfs` adapter.
//!
//! The shadow workspace is a merged mount: `lowerdir` is the source (read-only),
//! `upperdir` holds the transaction's changes. This adapter requires mount
//! privileges; on any other platform it reports itself unavailable and
//! `prepare` fails. **The Linux mount path is not exercisable on this
//! development machine and has not been integration-tested.**

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::WorkspaceBackend;

pub struct OverlayBackend;

#[allow(dead_code)] // upper/work/lower paths are only used by the Linux impl
impl OverlayBackend {
    fn upper_dir(shadow: &Path) -> PathBuf {
        shadow
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("overlay-upper")
    }

    fn work_dir(shadow: &Path) -> PathBuf {
        shadow
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("overlay-work")
    }

    fn lower_marker(shadow: &Path) -> PathBuf {
        shadow
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("overlay-lower")
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::util::{clear_dir, copy_tree, remove_tree};
    use anyhow::Context;

    /// Make the merged view equal to `target`, given the current `lower`, by
    /// rewriting `upper` (copies for changed/added files, char-device
    /// whiteouts for deletions).
    fn overlay_sync(target: &Path, lower: &Path, upper: &Path) -> Result<()> {
        clear_dir(upper)?;
        let target_files = tx_core::fsutil::collect_files(target, &[])?;
        let lower_files: std::collections::HashSet<String> =
            tx_core::fsutil::collect_files(lower, &[])?
                .into_iter()
                .map(|(rel, _)| rel)
                .collect();

        for (rel, t_abs) in &target_files {
            let l_abs = lower.join(rel);
            let same =
                l_abs.exists() && tx_core::sha256_file(&l_abs)? == tx_core::sha256_file(t_abs)?;
            if same {
                continue; // lower already provides this content
            }
            let u_abs = upper.join(rel);
            if let Some(parent) = u_abs.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(t_abs, &u_abs)?;
        }

        for rel in &lower_files {
            if target_files.iter().any(|(r, _)| r == rel) {
                continue;
            }
            // Whiteout: hide the lower file.
            let u_abs = upper.join(rel);
            if let Some(parent) = u_abs.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let cpath = std::ffi::CString::new(u_abs.as_os_str().as_encoded_bytes())
                .map_err(|_| anyhow::anyhow!("path contains NUL"))?;
            let rc =
                unsafe { libc::mknod(cpath.as_ptr(), libc::S_IFCHR | 0o600, libc::makedev(0, 0)) };
            if rc != 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("whiteout {}", u_abs.display()));
            }
        }
        Ok(())
    }

    impl WorkspaceBackend for OverlayBackend {
        fn name(&self) -> &'static str {
            "overlay"
        }

        fn prepare(&self, source: &Path, shadow: &Path, _excludes: &[String]) -> Result<()> {
            let upper = Self::upper_dir(shadow);
            let work = Self::work_dir(shadow);
            std::fs::create_dir_all(&upper)?;
            std::fs::create_dir_all(&work)?;
            std::fs::create_dir_all(shadow)?;

            let output = std::process::Command::new("mount")
                .args(["-t", "overlay", "overlay", "-o"])
                .arg(format!(
                    "lowerdir={},upperdir={},workdir={}",
                    source.display(),
                    upper.display(),
                    work.display()
                ))
                .arg(shadow)
                .output()
                .context("running mount -t overlay")?;
            if !output.status.success() {
                let _ = remove_tree(shadow);
                let _ = remove_tree(&upper);
                let _ = remove_tree(&work);
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!("overlayfs mount failed: {}", stderr.trim());
            }
            std::fs::write(
                Self::lower_marker(shadow),
                source.as_os_str().as_encoded_bytes(),
            )?;
            Ok(())
        }

        fn checkpoint(&self, shadow: &Path, cp_dir: &Path) -> Result<()> {
            copy_tree(shadow, cp_dir, &[], false)
        }

        fn rollback(&self, shadow: &Path, target_dir: &Path) -> Result<()> {
            let lower_bytes = std::fs::read(Self::lower_marker(shadow))
                .context("overlay lowerdir marker missing")?;
            let lower = PathBuf::from(std::ffi::OsStr::new(
                std::str::from_utf8(&lower_bytes).context("non-utf8 lowerdir marker")?,
            ));
            overlay_sync(target_dir, &lower, &Self::upper_dir(shadow))
        }

        fn cleanup(&self, shadow: &Path) -> Result<()> {
            let _ = std::process::Command::new("umount").arg(shadow).output();
            remove_tree(&Self::upper_dir(shadow))?;
            remove_tree(&Self::work_dir(shadow))?;
            let _ = std::fs::remove_file(Self::lower_marker(shadow));
            remove_tree(shadow)
        }

        fn restore_base(&self, shadow: &Path, _base_dir: &Path) -> Result<()> {
            // Discarding the upper layer returns the merged view to the
            // mounted lower (the source at mount time).
            clear_dir(&Self::upper_dir(shadow))
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl WorkspaceBackend for OverlayBackend {
    fn name(&self) -> &'static str {
        "overlay"
    }

    fn prepare(&self, _source: &Path, _shadow: &Path, _excludes: &[String]) -> Result<()> {
        anyhow::bail!("the overlayfs backend requires Linux")
    }

    fn checkpoint(&self, _shadow: &Path, _cp_dir: &Path) -> Result<()> {
        anyhow::bail!("the overlayfs backend requires Linux")
    }

    fn rollback(&self, _shadow: &Path, _target_dir: &Path) -> Result<()> {
        anyhow::bail!("the overlayfs backend requires Linux")
    }

    fn cleanup(&self, _shadow: &Path) -> Result<()> {
        anyhow::bail!("the overlayfs backend requires Linux")
    }
}
