//! `tx commit` — apply shadow changes to the host workspace, refusing on
//! conflicting concurrent host edits.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::json;
use tx_core::lock::TxLock;
use tx_core::manifest::{diff_manifests, FileChange, FileEntry, FileOp, Manifest};
use tx_core::store::TxStatus;

use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::CommitArgs;

pub fn run(args: &CommitArgs, json_out: bool) -> Result<i32> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(&args.tx_id, &cwd)?;
    if !ctx.is_active() {
        anyhow::bail!("transaction {} is not active", ctx.id());
    }
    let _lock = TxLock::acquire_exclusive(&ctx.paths.lock_path())?;

    let shadow = ctx.shadow_manifest()?;
    let host = ctx.host_manifest()?;
    let shadow_changes = diff_manifests(&ctx.base_manifest, &shadow);
    let conflicts = conflicting_paths(&ctx.base_manifest, &shadow, &host);

    if args.dry_run {
        if json_out {
            emit_json(&json!({
                "tx_id": ctx.id(),
                "dry_run": true,
                "would_apply": shadow_changes,
                "conflicts": conflicts,
            }));
        } else {
            println!("would apply {} file(s):", shadow_changes.len());
            for change in &shadow_changes {
                println!("  {:?} {}", change.op, change.path);
            }
            if !conflicts.is_empty() {
                println!("conflicts ({}):", conflicts.len());
                for p in &conflicts {
                    println!("  {p}");
                }
            }
        }
        return Ok(0);
    }

    if !conflicts.is_empty() && !args.force {
        if json_out {
            emit_json(&json!({
                "tx_id": ctx.id(),
                "status": "conflict",
                "conflicts": conflicts,
            }));
        } else {
            println!(
                "commit blocked: {} conflicting file(s) changed on the host:",
                conflicts.len()
            );
            for p in &conflicts {
                println!("  {p}");
            }
            println!("re-run with --force to overwrite host changes, or resolve them first");
        }
        return Ok(3);
    }

    let shadow_dir = ctx.paths.shadow();
    for change in &shadow_changes {
        apply_change(change, &shadow_dir, &ctx.paths.source)?;
    }

    ctx.store()?.set_status(ctx.id(), TxStatus::Committed)?;
    ctx.backend.cleanup(&shadow_dir)?;

    if json_out {
        emit_json(&json!({
            "tx_id": ctx.id(),
            "status": "committed",
            "applied": shadow_changes.len(),
            "forced": !conflicts.is_empty() && args.force,
        }));
    } else {
        println!("committed {} file(s)", shadow_changes.len());
    }
    Ok(0)
}

/// Paths changed in *both* shadow and host (relative to base) whose results
/// differ. Identical concurrent edits (same content, or both deleted) are not
/// conflicts.
fn conflicting_paths(base: &Manifest, shadow: &Manifest, host: &Manifest) -> Vec<String> {
    let paths: BTreeSet<String> = base
        .files
        .keys()
        .chain(shadow.files.keys())
        .chain(host.files.keys())
        .cloned()
        .collect();

    let mut out = Vec::new();
    for path in paths {
        let b = base.files.get(&path);
        let s = shadow.files.get(&path);
        let h = host.files.get(&path);
        let s_changed = entry_differs(b, s);
        let h_changed = entry_differs(b, h);
        let s_eq_h = match (s, h) {
            (Some(a), Some(b)) => a.sha256 == b.sha256,
            (None, None) => true,
            _ => false,
        };
        if s_changed && h_changed && !s_eq_h {
            out.push(path);
        }
    }
    out
}

fn entry_differs(a: Option<&FileEntry>, b: Option<&FileEntry>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.sha256 != y.sha256,
        (None, Some(_)) | (Some(_), None) => true,
        (None, None) => false,
    }
}

/// Apply one change to the host workspace. Writes are staged to a temp file
/// and renamed into place, so a single file is updated atomically.
fn apply_change(change: &FileChange, shadow: &Path, source: &Path) -> Result<()> {
    let rel = Path::new(&change.path);
    let target = source.join(rel);
    match change.op {
        FileOp::Add | FileOp::Modify => {
            let src = shadow.join(rel);
            let parent = target
                .parent()
                .context("changed path has no parent directory")?;
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
            let file_name = target
                .file_name()
                .context("changed path has no file name")?
                .to_string_lossy();
            let tmp = parent.join(format!(".{file_name}.tx-{}.tmp", std::process::id()));
            std::fs::copy(&src, &tmp)
                .with_context(|| format!("staging {} -> {}", src.display(), tmp.display()))?;
            std::fs::rename(&tmp, &target)
                .with_context(|| format!("committing {}", target.display()))?;
        }
        FileOp::Delete => {
            if target.exists() {
                std::fs::remove_file(&target)
                    .with_context(|| format!("removing {}", target.display()))?;
            }
        }
    }
    Ok(())
}
