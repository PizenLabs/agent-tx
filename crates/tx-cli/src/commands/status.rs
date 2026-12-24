//! `tx status` — report transaction state.

use anyhow::{Context, Result};
use serde_json::json;

use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::StatusArgs;

pub fn run(args: &StatusArgs, json_out: bool) -> Result<i32> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(&args.tx_id, &cwd)?;

    let commands = ctx.store()?.receipt_count(ctx.id())?;
    let changed = if ctx.paths.shadow().is_dir() {
        ctx.changed_files()?.len()
    } else {
        0
    };

    if json_out {
        emit_json(&json!({
            "tx_id": ctx.id(),
            "status": ctx.record.status.as_str(),
            "backend": ctx.backend.name(),
            "commands_executed": commands,
            "changed_files": changed,
        }));
    } else {
        println!("tx-id:    {}", ctx.id());
        println!("status:   {}", ctx.record.status.as_str());
        println!("backend:  {}", ctx.backend.name());
        println!("commands: {commands}");
        println!("changed:  {changed}");
    }
    Ok(0)
}
