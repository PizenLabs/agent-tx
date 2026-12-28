//! The universal fallback: recursive copy with CoW/reflink acceleration when
//! the host filesystem supports it.

use std::path::Path;

use anyhow::Result;

use crate::util::{clear_dir, copy_tree, remove_tree};
use crate::WorkspaceBackend;

pub struct CopyBackend;

impl WorkspaceBackend for CopyBackend {
    fn name(&self) -> &'static str {
        "copy"
    }

    fn prepare(&self, source: &Path, shadow: &Path, excludes: &[String]) -> Result<()> {
        copy_tree(source, shadow, excludes, true)
    }

    fn checkpoint(&self, shadow: &Path, cp_dir: &Path) -> Result<()> {
        copy_tree(shadow, cp_dir, &[], true)
    }

    fn rollback(&self, shadow: &Path, target_dir: &Path) -> Result<()> {
        clear_dir(shadow)?;
        copy_tree(target_dir, shadow, &[], true)
    }

    fn cleanup(&self, shadow: &Path) -> Result<()> {
        remove_tree(shadow)
    }
}
