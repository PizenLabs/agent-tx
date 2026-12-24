//! The universal fallback: a plain recursive copy.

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
        copy_tree(source, shadow, excludes, false)
    }

    fn checkpoint(&self, shadow: &Path, cp_dir: &Path) -> Result<()> {
        copy_tree(shadow, cp_dir, &[], false)
    }

    fn rollback(&self, shadow: &Path, target_dir: &Path) -> Result<()> {
        clear_dir(shadow)?;
        copy_tree(target_dir, shadow, &[], false)
    }

    fn cleanup(&self, shadow: &Path) -> Result<()> {
        remove_tree(shadow)
    }
}
