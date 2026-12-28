//! `tx diff` — diff the shadow workspace against the base manifest.

use anyhow::{Context, Result};
use serde_json::json;
use tx_core::manifest::{DiffStats, FileOp};

use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::DiffArgs;

pub fn run(args: &DiffArgs, json_out: bool) -> Result<i32> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(&args.tx_id, &cwd)?;

    let changes = ctx.changed_files()?;
    let stats = DiffStats::from_changes(&changes);

    if json_out {
        emit_json(&json!({
            "tx_id": ctx.id(),
            "added": stats.added,
            "modified": stats.modified,
            "deleted": stats.deleted,
            "changed_files": changes,
        }));
    } else if args.stat {
        if stats.typechanges() > 0 {
            println!(
                "{} files changed ({} added, {} modified, {} deleted, {} typechanged)",
                stats.total(),
                stats.added,
                stats.modified,
                stats.deleted,
                stats.typechanges()
            );
        } else {
            println!(
                "{} files changed ({} added, {} modified, {} deleted)",
                stats.total(),
                stats.added,
                stats.modified,
                stats.deleted
            );
        }
    } else {
        for change in &changes {
            let op = match change.op {
                FileOp::Add => "A",
                FileOp::Modify => "M",
                FileOp::Delete => "D",
                FileOp::TypeChange => "T",
            };
            println!("{op} {}", change.path);
        }
        if changes.is_empty() {
            println!("no changes");
        }
    }
    Ok(0)
}
