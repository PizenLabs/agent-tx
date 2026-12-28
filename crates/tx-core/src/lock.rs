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
        match Self::try_acquire_exclusive(path)? {
            Some(lock) => Ok(lock),
            None => anyhow::bail!(
                "transaction {} is locked by another process",
                path.display()
            ),
        }
    }

    /// Try to acquire an exclusive lock, returning `Ok(None)` when another
    /// process holds it (never blocking).
    pub fn try_acquire_exclusive(path: &Path) -> Result<Option<Self>> {
        let file =
            File::create(path).with_context(|| format!("creating lock file {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(TxLock { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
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
