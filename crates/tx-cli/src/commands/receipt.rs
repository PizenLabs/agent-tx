//! `tx receipt` — read a recorded execution receipt.

use anyhow::{Context, Result};

use crate::commands::common::pad;
use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::ReceiptArgs;

pub fn run(args: &ReceiptArgs, json_out: bool) -> Result<i32> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(&args.tx_id, &cwd)?;

    let receipts = ctx.paths.receipts_dir();
    let path = match args.seq {
        Some(n) => receipts.join(format!("{}.json", pad(n))),
        None => latest_receipt(&receipts)?,
    };

    if !path.exists() {
        anyhow::bail!(
            "no receipt {}",
            match args.seq {
                Some(n) => format!("seq {n}"),
                None => "recorded".to_string(),
            }
        );
    }

    let data =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;

    if json_out {
        // Re-emit as a single compact JSON document.
        let value: serde_json::Value = serde_json::from_str(&data)?;
        emit_json(&value);
    } else {
        println!("{data}");
    }
    Ok(0)
}

fn latest_receipt(dir: &std::path::Path) -> Result<std::path::PathBuf> {
    let mut best: Option<(u32, std::path::PathBuf)> = None;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if let Ok(n) = stem.parse::<u32>() {
                if best.as_ref().map(|(m, _)| n > *m).unwrap_or(true) {
                    best = Some((n, path));
                }
            }
        }
    }
    match best {
        Some((_, p)) => Ok(p),
        None => anyhow::bail!("no receipts recorded"),
    }
}
