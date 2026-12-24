//! A loaded transaction: resolved paths plus parsed policy, index record and
//! manifest. Commands operate on this context.

use std::path::Path;

use anyhow::{Context, Result};
use tx_backend::{backend_by_name, WorkspaceBackend};
use tx_core::manifest::{diff_manifests, FileChange, Manifest};
use tx_core::store::{TxRecord, TxStatus, TxStore};

use crate::txpaths::TxPaths;

pub struct TxContext {
    pub paths: TxPaths,
    pub record: TxRecord,
    pub policy: tx_policy::Policy,
    pub backend: Box<dyn WorkspaceBackend>,
    pub base_manifest: Manifest,
}

impl TxContext {
    /// Load a transaction from its id. Fails if the transaction does not
    /// exist or its metadata is unreadable.
    pub fn load(tx_id: &str, cwd: &Path) -> Result<Self> {
        let paths = TxPaths::resolve(tx_id, cwd)?;
        let store = TxStore::open(&paths.state_db())?;
        let record = store
            .get(tx_id)
            .with_context(|| format!("loading transaction {tx_id}"))?
            .with_context(|| format!("transaction {tx_id} is not registered"))?;

        let policy = tx_policy::Policy::load(&paths.policy_file())
            .with_context(|| format!("loading policy {}", paths.policy_file().display()))?;

        let backend = backend_by_name(&record.backend)?;

        let base_manifest = Manifest::load(&paths.base_manifest())?;

        Ok(TxContext {
            paths,
            record,
            policy,
            backend,
            base_manifest,
        })
    }

    pub fn id(&self) -> &str {
        &self.record.id
    }

    pub fn is_active(&self) -> bool {
        self.record.status == TxStatus::Active
    }

    pub fn store(&self) -> Result<TxStore> {
        TxStore::open(&self.paths.state_db())
    }

    pub fn excludes(&self) -> &[String] {
        &self.policy.workspace.exclude_globs
    }

    /// Build a manifest of the shadow workspace in its current state.
    pub fn shadow_manifest(&self) -> Result<Manifest> {
        let shadow = self.paths.shadow();
        if !shadow.is_dir() {
            return Ok(Manifest::default());
        }
        Manifest::from_dir(
            &shadow,
            self.excludes(),
            Some(self.policy.workspace.max_file_bytes),
        )
    }

    /// Build a manifest of the host workspace in its current state.
    pub fn host_manifest(&self) -> Result<Manifest> {
        Manifest::from_dir(
            &self.paths.source,
            self.excludes(),
            Some(self.policy.workspace.max_file_bytes),
        )
    }

    /// Changed files: shadow state relative to the base manifest.
    pub fn changed_files(&self) -> Result<Vec<FileChange>> {
        Ok(diff_manifests(
            &self.base_manifest,
            &self.shadow_manifest()?,
        ))
    }
}
