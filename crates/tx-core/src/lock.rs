//! A per-transaction advisory lock, held for the duration of a mutating
//! command. Uses `flock(2)`-style exclusive locking via `std::fs::File`.

use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result};

/// An exclusive lock on `path`, released when dropped.
pub struct TxLock {
    file: File,
}

impl TxLock {
    /// Acquire an exclusive lock on `path`, failing immediately if another
    /// process already holds it.
    pub fn acquire_exclusive(path: &Path) -> Result<Self> {
        let file =
            File::create(path).with_context(|| format!("creating lock file {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(TxLock { file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                anyhow::bail!(
                    "transaction {} is locked by another process",
                    path.display()
                )
            }
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("locking transaction {}", path.display()))
            }
        }
    }
}

impl Drop for TxLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
