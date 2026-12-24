//! `tx-backend` — the isolation boundary between the real workspace and the
//! shadow workspace. Adapters create, snapshot, restore and destroy shadow
//! workspaces without ever mutating the source.

mod apfs;
mod copy;
mod overlay;
mod util;
mod worktree;

use std::path::Path;

use anyhow::Result;

pub use apfs::ApfsBackend;
pub use copy::CopyBackend;
pub use overlay::OverlayBackend;
pub use worktree::WorktreeBackend;

/// Isolation strategy for the shadow workspace.
///
/// [`checkpoint`](WorkspaceBackend::checkpoint) and
/// [`rollback`](WorkspaceBackend::rollback) are directory snapshots for every
/// adapter; only [`prepare`](WorkspaceBackend::prepare) and
/// [`cleanup`](WorkspaceBackend::cleanup) are adapter-specific.
pub trait WorkspaceBackend {
    fn name(&self) -> &'static str;

    /// Create `shadow` from `source`, skipping `excludes`.
    fn prepare(&self, source: &Path, shadow: &Path, excludes: &[String]) -> Result<()>;

    /// Snapshot the current `shadow` state into `cp_dir`.
    fn checkpoint(&self, shadow: &Path, cp_dir: &Path) -> Result<()>;

    /// Restore `shadow` from `target_dir` (a checkpoint dir or the base
    /// snapshot dir). The shadow is made to match `target_dir`.
    fn rollback(&self, shadow: &Path, target_dir: &Path) -> Result<()>;

    /// Remove the shadow workspace and any adapter-specific registration.
    fn cleanup(&self, shadow: &Path) -> Result<()>;

    /// Restore the shadow to its original (base) state. `base_dir` is the
    /// location of the base snapshot for adapters that keep one; adapters
    /// with an intrinsic base (overlay lower layer, worktree HEAD) override
    /// this. Defaults to restoring from the snapshot directory.
    fn restore_base(&self, shadow: &Path, base_dir: &Path) -> Result<()> {
        self.rollback(shadow, base_dir)
    }
}

/// Instantiate a backend by name. Unknown names error.
pub fn backend_by_name(name: &str) -> Result<Box<dyn WorkspaceBackend>> {
    match name {
        "copy" => Ok(Box::new(CopyBackend)),
        "worktree" => Ok(Box::new(WorktreeBackend)),
        "apfs" => Ok(Box::new(ApfsBackend)),
        "overlay" => Ok(Box::new(OverlayBackend)),
        other => {
            anyhow::bail!("unknown backend {other:?} (expected copy, worktree, apfs or overlay)")
        }
    }
}

/// Candidate backend names for `--backend auto`, in priority order. The
/// caller tries each in turn and keeps the first whose `prepare` succeeds, so
/// a backend that cannot run on the host (e.g. overlayfs without mount
/// privileges) falls through cleanly.
pub fn auto_candidates(source: &Path) -> Vec<&'static str> {
    if cfg!(target_os = "macos") {
        // APFS CoW is the fast path. A clean git checkout gets the worktree
        // fallback (which carries a real `.git`) before the plain copy.
        let mut v = vec!["apfs"];
        if WorktreeBackend::is_clean_repo(source) {
            v.push("worktree");
        }
        v.push("copy");
        return v;
    }
    if cfg!(target_os = "linux") {
        let mut v = vec!["overlay"];
        if WorktreeBackend::is_clean_repo(source) {
            v.push("worktree");
        }
        v.push("copy");
        return v;
    }
    if WorktreeBackend::is_clean_repo(source) {
        vec!["worktree", "copy"]
    } else {
        vec!["copy"]
    }
}
