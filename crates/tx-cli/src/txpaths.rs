//! Resolution of transaction ids to their on-disk directories.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Well-known locations inside a transaction directory.
#[derive(Debug, Clone)]
pub struct TxPaths {
    /// The `.agent-tx/` directory holding `state.db` and all transactions.
    pub agent_dir: PathBuf,
    /// The `tx-<id>/` directory for this transaction.
    pub tx_dir: PathBuf,
    /// The source workspace this transaction was created from.
    pub source: PathBuf,
}

impl TxPaths {
    /// Resolve `tx_id` (a bare id or a path) against the current directory.
    pub fn resolve(tx_id: &str, cwd: &Path) -> Result<Self> {
        let id_path = Path::new(tx_id);
        let tx_dir = if id_path.is_absolute() || tx_id.contains('/') {
            id_path.to_path_buf()
        } else {
            let agent = cwd.join(".agent-tx");
            let candidate = agent.join(tx_id);
            if candidate.is_dir() {
                candidate
            } else if agent.join("state.db").exists() {
                lookup_in_db(&agent.join("state.db"), tx_id)?
            } else {
                anyhow::bail!(
                    "unknown transaction {tx_id:?} (no .agent-tx in {})",
                    cwd.display()
                )
            }
        };

        if !tx_dir.is_dir() {
            anyhow::bail!("transaction directory {} does not exist", tx_dir.display());
        }

        let agent_dir = tx_dir
            .parent()
            .context("transaction directory has no parent")?
            .to_path_buf();

        let source = read_source(&tx_dir)?;

        Ok(TxPaths {
            agent_dir,
            tx_dir,
            source,
        })
    }

    pub fn state_db(&self) -> PathBuf {
        self.agent_dir.join("state.db")
    }

    pub fn lock_path(&self) -> PathBuf {
        self.tx_dir.join("lock")
    }

    pub fn base_manifest(&self) -> PathBuf {
        self.tx_dir.join("base_manifest.json")
    }

    pub fn policy_file(&self) -> PathBuf {
        self.tx_dir.join("policy.yaml")
    }

    pub fn shadow(&self) -> PathBuf {
        self.tx_dir.join("shadow")
    }

    pub fn base_snapshot(&self) -> PathBuf {
        self.tx_dir.join("base")
    }

    pub fn checkpoints_dir(&self) -> PathBuf {
        self.tx_dir.join("checkpoints")
    }

    pub fn receipts_dir(&self) -> PathBuf {
        self.tx_dir.join("receipts")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.tx_dir.join("cache")
    }

    pub fn shadow_manifest_cache(&self) -> PathBuf {
        self.cache_dir().join("shadow-manifest.json")
    }
}

fn lookup_in_db(state_db: &Path, id: &str) -> Result<PathBuf> {
    use tx_core::store::TxStore;
    let store = TxStore::open(state_db)?;
    match store.get(id)? {
        Some(rec) => Ok(PathBuf::from(rec.dir)),
        None => anyhow::bail!("unknown transaction {id:?}"),
    }
}

fn read_source(tx_dir: &Path) -> Result<PathBuf> {
    let marker = tx_dir.join("source");
    let text = std::fs::read_to_string(&marker).with_context(|| {
        format!(
            "reading source marker {} (transaction record is incomplete or corrupt)",
            marker.display()
        )
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        anyhow::bail!("source marker {} is empty", marker.display());
    }
    Ok(PathBuf::from(trimmed))
}
