//! `tx begin` — initialize a transaction.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::json;
use tx_backend::{auto_candidates, backend_by_name};
use tx_core::lock::TxLock;
use tx_core::manifest::Manifest;
use tx_core::store::{TxStatus, TxStore};

use crate::commands::common::{create_tx_id, ignore_agent_tx, unix_now, write_meta, TxMeta};
use crate::output::emit_json;
use crate::BeginArgs;

/// Result of initializing a transaction, before any output formatting.
pub struct BeginOutcome {
    pub tx_id: String,
    pub backend: String,
    pub workspace: PathBuf,
    pub file_count: usize,
}

pub fn run(args: &BeginArgs, json_out: bool) -> Result<i32> {
    let task = args
        .task
        .clone()
        .or_else(|| std::env::var("TX_TASK_ID").ok().filter(|s| !s.is_empty()));
    let owner = args
        .owner
        .clone()
        .or_else(|| std::env::var("TX_OWNER").ok().filter(|s| !s.is_empty()));
    let outcome = begin_transaction(
        &args.dir,
        args.policy.as_deref(),
        &args.backend,
        None,
        task.as_deref(),
        owner.as_deref(),
    )?;
    print_outcome(&outcome, json_out);
    Ok(0)
}

fn print_outcome(outcome: &BeginOutcome, json_out: bool) {
    if json_out {
        emit_json(&json!({
            "tx_id": outcome.tx_id,
            "backend": outcome.backend,
            "workspace": outcome.workspace,
            "file_count": outcome.file_count,
        }));
    } else {
        println!("tx-id:     {}", outcome.tx_id);
        println!("backend:   {}", outcome.backend);
        println!("workspace: {}", outcome.workspace.display());
        println!("files:     {}", outcome.file_count);
    }
}

pub fn begin_transaction(
    dir: &Path,
    policy_path: Option<&Path>,
    backend_name: &str,
    timeout_sec: Option<u64>,
    task: Option<&str>,
    owner: Option<&str>,
) -> Result<BeginOutcome> {
    let source = dir
        .canonicalize()
        .with_context(|| format!("resolving workspace {}", dir.display()))?;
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
    let mut policy = match policy_path {
        Some(path) => tx_policy::Policy::load(path)?,
        None => tx_policy::Policy::parse(tx_policy::default_policy_yaml())?,
    };
    if let Some(sec) = timeout_sec {
        policy.limits.timeout_sec = sec.max(1);
    }
    let policy_yaml = if timeout_sec.is_some() {
        policy.to_yaml()?
    } else {
        match policy_path {
            Some(path) => std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?,
            None => tx_policy::default_policy_yaml().to_string(),
        }
    };
    std::fs::write(tx_dir.join("policy.yaml"), &policy_yaml)?;

    let excludes = policy.workspace.exclude_globs.clone();
    // The manifest must not track `.git`, but the shadow must carry its own
    // `.git` copy: without one, a git command run inside the shadow would
    // walk up into the source repository's `.git` and could mutate it.
    let tree_excludes: Vec<String> = excludes
        .iter()
        .filter(|glob| {
            let pat = glob.trim_start_matches("./");
            !(pat == ".git" || pat.starts_with(".git/"))
        })
        .cloned()
        .collect();
    let max_bytes = Some(policy.workspace.max_file_bytes);

    // Capture the original workspace's manifest before any shadow exists.
    let base_manifest = Manifest::from_dir(&source, &excludes, max_bytes)?;
    base_manifest.save(&tx_dir.join("base_manifest.json"))?;

    // Record the source path so later commands can diff/commit against it.
    std::fs::write(tx_dir.join("source"), source.to_string_lossy().as_ref())?;

    // Create the shadow workspace. With `auto`, try each candidate backend in
    // priority order and keep the first whose `prepare` succeeds.
    let shadow = tx_dir.join("shadow");
    let backend: Box<dyn tx_backend::WorkspaceBackend> = if backend_name == "auto" {
        let mut chosen = None;
        let mut failures = Vec::new();
        for name in auto_candidates(&source) {
            let candidate = backend_by_name(name)?;
            let _ = candidate.cleanup(&shadow);
            match candidate.prepare(&source, &shadow, &tree_excludes) {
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
        let candidate = backend_by_name(backend_name)?;
        let _ = candidate.cleanup(&shadow);
        candidate.prepare(&source, &shadow, &tree_excludes)?;
        candidate
    };

    // Keep a base snapshot where the backend restores from a directory
    // snapshot. Overlay restores by clearing its upper layer; worktree
    // restores from HEAD.
    if matches!(backend.name(), "copy" | "apfs") {
        backend.prepare(&source, &tx_dir.join("base"), &tree_excludes)?;
    }

    store.insert_transaction(
        &tx_id,
        tx_dir.to_string_lossy().as_ref(),
        TxStatus::Active,
        backend.name(),
    )?;
    if task.is_some() || owner.is_some() {
        store.set_association(&tx_id, task, owner)?;
    }
    let created_at = store
        .get(&tx_id)?
        .map(|r| r.created_at)
        .unwrap_or_else(unix_now);
    let meta = TxMeta {
        tx_id: tx_id.clone(),
        state: "pending".to_string(),
        backend: backend.name().to_string(),
        created_at: Some(created_at),
        updated_at: Some(created_at),
        task: task.map(str::to_string),
        owner: owner.map(str::to_string),
        ..TxMeta::default()
    };
    // Metadata is best-effort lightweight audit state; the DB remains the
    // authoritative index.
    let _ = write_meta(&tx_dir, &meta);

    Ok(BeginOutcome {
        tx_id,
        backend: backend.name().to_string(),
        workspace: source,
        file_count: base_manifest.entry_count(),
    })
}
