//! `tx rollback` — restore the shadow workspace to a checkpoint or base.

use anyhow::{Context, Result};
use serde_json::json;
use tx_core::lock::TxLock;

use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::RollbackArgs;

pub fn run(args: &RollbackArgs, json_out: bool) -> Result<i32> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(&args.tx_id, &cwd)?;
    if !ctx.is_active() {
        anyhow::bail!("transaction {} is not active", ctx.id());
    }
    let _lock = TxLock::acquire_exclusive(&ctx.paths.lock_path())?;

    let target = if args.to == "base" {
        ctx.backend
            .restore_base(&ctx.paths.shadow(), &ctx.paths.base_snapshot())?;
        "base".to_string()
    } else {
        let cp_dir = ctx.paths.checkpoints_dir().join(&args.to);
        if !cp_dir.is_dir() {
            anyhow::bail!("unknown checkpoint {:?}", args.to);
        }
        ctx.backend.rollback(&ctx.paths.shadow(), &cp_dir)?;
        args.to.clone()
    };

    // Verify the restore landed where expected.
    let expected = if target == "base" {
        Some(ctx.base_manifest.clone())
    } else {
        checkpoint_manifest(&ctx, &target)?
    };
    if let Some(expected) = expected {
        let actual = ctx.shadow_manifest()?;
        if actual != expected {
            anyhow::bail!("rollback verification failed: shadow does not match {target}");
        }
    }

    if json_out {
        emit_json(&json!({
            "tx_id": ctx.id(),
            "rolled_back_to": target,
        }));
    } else {
        println!("rolled back {} to {target}", ctx.id());
    }
    Ok(0)
}

fn checkpoint_manifest(
    ctx: &TxContext,
    cp_id: &str,
) -> Result<Option<tx_core::manifest::Manifest>> {
    let meta_path = ctx.paths.checkpoints_dir().join(format!("{cp_id}.json"));
    let data = std::fs::read_to_string(&meta_path)
        .with_context(|| format!("reading {}", meta_path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&data)?;
    let manifest = serde_json::from_value(value["manifest"].clone())?;
    Ok(Some(manifest))
}
