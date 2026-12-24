//! `tx begin` — initialize a transaction.

use anyhow::{Context, Result};
use serde_json::json;
use tx_backend::{auto_candidates, backend_by_name};
use tx_core::lock::TxLock;
use tx_core::manifest::Manifest;
use tx_core::store::{TxStatus, TxStore};

use crate::commands::common::{create_tx_id, ignore_agent_tx};
use crate::output::emit_json;
use crate::BeginArgs;

pub fn run(args: &BeginArgs, json_out: bool) -> Result<i32> {
    let source = args
        .dir
        .canonicalize()
        .with_context(|| format!("resolving workspace {}", args.dir.display()))?;
    if !source.is_dir() {
        anyhow::bail!("{} is not a directory", source.display());
    }

    // Register `.agent-tx/` as ignored *before* creating it, so backends that
    // require a clean git repo (worktree) do not see our own state as dirt.
    ignore_agent_tx(&source);

    let agent_dir = source.join(".agent-tx");
    std::fs::create_dir_all(&agent_dir)
        .with_context(|| format!("creating {}", agent_dir.display()))?;

    let store = TxStore::open(&agent_dir.join("state.db"))?;
    let tx_id = create_tx_id(&agent_dir)?;
    let tx_dir = agent_dir.join(&tx_id);

    let _lock = TxLock::acquire_exclusive(&tx_dir.join("lock"))?;

    // Snapshot the policy into the transaction so `tx exec` is deterministic.
    let policy = match &args.policy {
        Some(path) => tx_policy::Policy::load(path)?,
        None => tx_policy::Policy::parse(tx_policy::default_policy_yaml())?,
    };
    let policy_yaml = match &args.policy {
        Some(path) => {
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?
        }
        None => tx_policy::default_policy_yaml().to_string(),
    };
    std::fs::write(tx_dir.join("policy.yaml"), &policy_yaml)?;

    let excludes = policy.workspace.exclude_globs.clone();
    let max_bytes = Some(policy.workspace.max_file_bytes);

    // Capture the original workspace's manifest before any shadow exists.
    let base_manifest = Manifest::from_dir(&source, &excludes, max_bytes)?;
    base_manifest.save(&tx_dir.join("base_manifest.json"))?;

    // Record the source path so later commands can diff/commit against it.
    std::fs::write(tx_dir.join("source"), source.to_string_lossy().as_ref())?;

    // Create the shadow workspace. With `auto`, try each candidate backend in
    // priority order and keep the first whose `prepare` succeeds.
    let shadow = tx_dir.join("shadow");
    let backend: Box<dyn tx_backend::WorkspaceBackend> = if args.backend == "auto" {
        let mut chosen = None;
        let mut failures = Vec::new();
        for name in auto_candidates(&source) {
            let candidate = backend_by_name(name)?;
            let _ = candidate.cleanup(&shadow);
            match candidate.prepare(&source, &shadow, &excludes) {
                Ok(()) => {
                    chosen = Some(candidate);
                    break;
                }
                Err(e) => failures.push(format!("{name}: {e}")),
            }
        }
        chosen.ok_or_else(|| {
            anyhow::anyhow!(
                "no backend could prepare the shadow workspace: {}",
                failures.join("; ")
            )
        })?
    } else {
        let candidate = backend_by_name(&args.backend)?;
        let _ = candidate.cleanup(&shadow);
        candidate.prepare(&source, &shadow, &excludes)?;
        candidate
    };

    // Keep a base snapshot where the backend restores from a directory
    // snapshot. Overlay restores by clearing its upper layer; worktree
    // restores from HEAD.
    if matches!(backend.name(), "copy" | "apfs") {
        backend.prepare(&source, &tx_dir.join("base"), &excludes)?;
    }

    store.insert_transaction(
        &tx_id,
        tx_dir.to_string_lossy().as_ref(),
        TxStatus::Active,
        backend.name(),
    )?;

    if json_out {
        emit_json(&json!({
            "tx_id": tx_id,
            "backend": backend.name(),
            "workspace": source,
            "file_count": base_manifest.files.len(),
        }));
    } else {
        println!("tx-id:     {tx_id}");
        println!("backend:   {}", backend.name());
        println!("workspace: {}", source.display());
        println!("files:     {}", base_manifest.files.len());
    }
    Ok(0)
}
