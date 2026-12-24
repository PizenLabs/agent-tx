//! `git worktree` adapter: efficient isolation for clean git repositories.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};

use crate::util::{copy_tree, remove_tree, sync_dir};
use crate::WorkspaceBackend;

pub struct WorktreeBackend;

/// Run `git -C <dir> <args>`, discarding output on success and surfacing
/// stderr in the error on failure. Keeps `tx`'s own `--json` stream clean.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("running git {args:?}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl WorktreeBackend {
    /// Whether `dir` is a git repository with a HEAD commit and no local
    /// modifications (the precondition for a consistent `git worktree add`).
    pub fn is_clean_repo(dir: &Path) -> bool {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "--git-dir"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return false;
        }
        let has_head = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "--verify", "HEAD"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !has_head {
            return false;
        }
        git(dir, &["status", "--porcelain"])
            .map(|s| s.is_empty())
            .unwrap_or(false)
    }
}

impl WorkspaceBackend for WorktreeBackend {
    fn name(&self) -> &'static str {
        "worktree"
    }

    fn prepare(&self, source: &Path, shadow: &Path, _excludes: &[String]) -> Result<()> {
        if !Self::is_clean_repo(source) {
            anyhow::bail!(
                "worktree backend requires a clean git repository at {}",
                source.display()
            );
        }
        remove_tree(shadow)?;
        git(
            source,
            &[
                "worktree",
                "add",
                "--detach",
                shadow.to_str().expect("utf8 shadow path"),
                "HEAD",
            ],
        )?;
        Ok(())
    }

    fn checkpoint(&self, shadow: &Path, cp_dir: &Path) -> Result<()> {
        // Snapshot the working tree, excluding the `.git` pointer file.
        copy_tree(shadow, cp_dir, &[".git".to_string()], false)
    }

    fn rollback(&self, shadow: &Path, target_dir: &Path) -> Result<()> {
        // Make the working tree match `target_dir` while preserving the
        // `.git` pointer file that keeps the worktree registered.
        sync_dir(target_dir, shadow, &[".git"])
    }

    fn cleanup(&self, shadow: &Path) -> Result<()> {
        // Prefer `git worktree remove` to unregister cleanly; fall back to a
        // plain removal if the registration is already gone. Run without
        // `-C`: git locates the main repo from the worktree path itself.
        if shadow.exists() {
            let out = Command::new("git")
                .args(["worktree", "remove", "--force"])
                .arg(shadow)
                .output();
            match out {
                Ok(o) if o.status.success() => {}
                _ => remove_tree(shadow)?,
            }
        }
        Ok(())
    }

    fn restore_base(&self, shadow: &Path, _base_dir: &Path) -> Result<()> {
        // The worktree's base is HEAD, which is immutable, so restoring is a
        // reset of the working tree.
        git(shadow, &["reset", "--hard", "HEAD"])?;
        let _ = git(shadow, &["clean", "-fd"]);
        Ok(())
    }
}
