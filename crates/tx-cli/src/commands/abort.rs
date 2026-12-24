//! `tx abort` — discard the shadow workspace, keeping receipts for audit.

use anyhow::{Context, Result};
use serde_json::json;
use tx_core::lock::TxLock;
use tx_core::store::TxStatus;

use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::AbortArgs;

pub fn run(args: &AbortArgs, json_out: bool) -> Result<i32> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(&args.tx_id, &cwd)?;

    match ctx.record.status {
        TxStatus::Committed => anyhow::bail!("transaction {} is already committed", ctx.id()),
        TxStatus::Aborted => {
            if json_out {
                emit_json(&json!({ "tx_id": ctx.id(), "status": "aborted" }));
            } else {
                println!("already aborted");
            }
            return Ok(0);
        }
        TxStatus::Active => {}
    }

    let _lock = TxLock::acquire_exclusive(&ctx.paths.lock_path())?;

    ctx.backend.cleanup(&ctx.paths.shadow())?;

    // Discard snapshots; keep base_manifest.json, policy.yaml, source marker
    // and receipts for auditing.
    let _ = std::fs::remove_dir_all(ctx.paths.base_snapshot());
    let _ = std::fs::remove_dir_all(ctx.paths.checkpoints_dir());

    ctx.store()?.set_status(ctx.id(), TxStatus::Aborted)?;

    if json_out {
        emit_json(&json!({ "tx_id": ctx.id(), "status": "aborted" }));
    } else {
        println!("aborted {}", ctx.id());
    }
    Ok(0)
}
