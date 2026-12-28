//! `tx abort` — discard the shadow workspace, keeping receipts for audit.

use anyhow::{Context, Result};
use serde_json::json;
use tx_core::lock::TxLock;
use tx_core::manifest::DiffStats;
use tx_core::store::TxStatus;

use crate::commands::common::update_meta_state;
use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::AbortArgs;

pub struct AbortOutcome {
    pub tx_id: String,
    pub already_aborted: bool,
}

pub fn run(args: &AbortArgs, json_out: bool) -> Result<i32> {
    let outcome = abort_transaction(&args.tx_id)?;
    if json_out {
        emit_json(&json!({ "tx_id": outcome.tx_id, "status": "aborted" }));
    } else if outcome.already_aborted {
        println!("already aborted");
    } else {
        println!("aborted {}", outcome.tx_id);
    }
    Ok(0)
}

pub fn abort_transaction(tx_id: &str) -> Result<AbortOutcome> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(tx_id, &cwd)?;
    let id = ctx.id().to_string();

    match ctx.record.status {
        TxStatus::Committed => anyhow::bail!("transaction {} is already committed", ctx.id()),
        TxStatus::Aborted => {
            return Ok(AbortOutcome {
                tx_id: id,
                already_aborted: true,
            })
        }
        TxStatus::Active => {}
    }

    let _lock = TxLock::acquire_exclusive(&ctx.paths.lock_path())?;

    // Snapshot the discarded change summary for `tx list` before removing
    // the shadow. Best-effort: a corrupt shadow must not block abort.
    let summary = if ctx.paths.shadow().is_dir() {
        ctx.changed_files().ok().map(|changes| {
            let stats = DiffStats::from_changes(&changes);
            (stats.total(), stats.typechanges())
        })
    } else {
        None
    };

    ctx.backend.cleanup(&ctx.paths.shadow())?;

    // Discard snapshots; keep base_manifest.json, policy.yaml, source marker
    // and receipts for auditing.
    let _ = std::fs::remove_dir_all(ctx.paths.base_snapshot());
    let _ = std::fs::remove_dir_all(ctx.paths.checkpoints_dir());

    ctx.store()?.set_status(ctx.id(), TxStatus::Aborted)?;
    let (files_changed, typechanges) = summary.unwrap_or((0, 0));
    let _ = update_meta_state(
        &ctx.paths.tx_dir,
        ctx.id(),
        "aborted",
        ctx.backend.name(),
        files_changed,
        typechanges,
    );

    Ok(AbortOutcome {
        tx_id: id,
        already_aborted: false,
    })
}
