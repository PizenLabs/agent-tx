//! `tx checkpoint` — save a restore point of the shadow workspace.

use anyhow::{Context, Result};
use serde_json::json;
use tx_core::lock::TxLock;

use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::CheckpointArgs;

pub fn run(args: &CheckpointArgs, json_out: bool) -> Result<i32> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(&args.tx_id, &cwd)?;
    if !ctx.is_active() {
        anyhow::bail!("transaction {} is not active", ctx.id());
    }
    let _lock = TxLock::acquire_exclusive(&ctx.paths.lock_path())?;

    let checkpoints = ctx.paths.checkpoints_dir();
    std::fs::create_dir_all(&checkpoints)?;

    let cp_id = match &args.name {
        Some(name) => sanitize(name),
        None => next_checkpoint_id(&checkpoints),
    };

    let cp_dir = checkpoints.join(&cp_id);
    if cp_dir.exists() {
        anyhow::bail!("checkpoint {cp_id:?} already exists");
    }

    let manifest = ctx.shadow_manifest()?;
    ctx.backend.checkpoint(&ctx.paths.shadow(), &cp_dir)?;

    let meta = json!({
        "schema_version": 1,
        "tx_id": ctx.id(),
        "id": cp_id,
        "name": args.name,
        "created_at": unix_now(),
        "manifest": manifest,
    });
    std::fs::write(
        checkpoints.join(format!("{cp_id}.json")),
        serde_json::to_string_pretty(&meta)?,
    )?;

    if json_out {
        emit_json(&json!({
            "tx_id": ctx.id(),
            "checkpoint_id": cp_id,
            "name": args.name,
            "file_count": manifest.files.len(),
        }));
    } else {
        println!("checkpoint {}  ({} files)", cp_id, manifest.files.len());
    }
    Ok(0)
}

fn next_checkpoint_id(dir: &std::path::Path) -> String {
    let mut max: u32 = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(n) = name.strip_prefix("cp-").and_then(|s| s.parse::<u32>().ok()) {
                max = max.max(n);
            }
        }
    }
    format!("cp-{:03}", max + 1)
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
