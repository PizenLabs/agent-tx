//! `tx gc` — reclaim shadow/base payloads while preserving receipts and
//! lightweight transaction metadata.
//!
//! Terminal (`committed` / `aborted`) transactions are always eligible.
//! Pending transactions are never touched unless the caller explicitly opts
//! in with `--pending` (plus `--older-than`) or `--force`; a reclaimed
//! pending transaction is transitioned to `aborted` so a later commit cannot
//! misinterpret the removed shadow as "everything deleted".

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tx_core::fsutil::dir_size_bytes;
use tx_core::lock::TxLock;
use tx_core::store::{TxRecord, TxStatus, TxStore};

use crate::commands::common::{
    parse_duration_secs, read_meta, unix_now, update_meta_state, write_meta, TxMeta,
};
use crate::commands::list::summarize_pending;
use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::GcArgs;

struct Candidate {
    id: String,
    status: TxStatus,
    backend: String,
    created_at: i64,
    tx_dir: PathBuf,
    registered: bool,
}

struct Outcome {
    id: String,
    state: TxStatus,
    action: &'static str,
    bytes: u64,
    purged: Vec<String>,
    reason: Option<String>,
}

pub fn run(args: &GcArgs, json_out: bool) -> Result<i32> {
    let ttl = match &args.older_than {
        Some(spec) => Some(parse_duration_secs(spec)?),
        None => None,
    };
    if args.pending && !args.force && ttl.is_none() {
        anyhow::bail!(
            "--pending requires --older-than <duration> (or pass --force to reclaim all pending transactions)"
        );
    }
    // `--pending` or `--force` opts in to pending reclamation; an explicit
    // `--older-than` TTL is also an explicit opt-in, gated by age.
    let allow_pending = args.pending || args.force || ttl.is_some();

    let dir = args
        .dir
        .canonicalize()
        .with_context(|| format!("resolving workspace {}", args.dir.display()))?;
    let agent = dir.join(".agent-tx");
    let db = agent.join("state.db");

    // Opening a corrupt index is fatal here: never guess which transactions
    // are safe to delete from an unreadable record.
    let store = if db.exists() {
        Some(TxStore::open(&db).with_context(|| {
            format!(
                "opening transaction index {} (corrupt state.db?)",
                db.display()
            )
        })?)
    } else {
        None
    };

    let candidates = collect_candidates(&agent, store.as_ref())?;
    let now = unix_now();
    let mut outcomes: Vec<Outcome> = Vec::new();
    let mut total_bytes: u64 = 0;

    for cand in candidates {
        let eligible = match cand.status {
            TxStatus::Committed | TxStatus::Aborted => true,
            TxStatus::Active => {
                if !allow_pending {
                    false
                } else {
                    match ttl {
                        Some(secs) => (now - cand.created_at).max(0) as u64 >= secs,
                        None => args.force,
                    }
                }
            }
        };
        if !eligible {
            continue;
        }
        if !cand.tx_dir.is_dir() {
            // Missing directory: nothing to reclaim. Keep an error entry only
            // when the index explicitly references it.
            if cand.registered {
                outcomes.push(Outcome {
                    id: cand.id,
                    state: cand.status,
                    action: "skipped",
                    bytes: 0,
                    purged: Vec::new(),
                    reason: Some(format!(
                        "transaction directory {} is missing",
                        cand.tx_dir.display()
                    )),
                });
            }
            continue;
        }

        let payloads = payload_paths(&cand.tx_dir);
        let payload_existing: Vec<(String, PathBuf)> = payloads
            .into_iter()
            .filter(|(_, p)| std::fs::symlink_metadata(p).is_ok())
            .collect();
        if payload_existing.is_empty() {
            continue;
        }
        let bytes: u64 = payload_existing
            .iter()
            .map(|(_, p)| dir_size_bytes(p))
            .sum();

        if args.dry_run {
            total_bytes = total_bytes.saturating_add(bytes);
            outcomes.push(Outcome {
                id: cand.id,
                state: cand.status,
                action: "would_reclaim",
                bytes,
                purged: payload_existing.into_iter().map(|(n, _)| n).collect(),
                reason: None,
            });
            continue;
        }

        // Serialize against exec/commit/abort/checkpoint on this transaction.
        let lock = match TxLock::try_acquire_exclusive(&cand.tx_dir.join("lock")) {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                outcomes.push(Outcome {
                    id: cand.id,
                    state: cand.status,
                    action: "skipped",
                    bytes: 0,
                    purged: Vec::new(),
                    reason: Some("locked by another process".to_string()),
                });
                continue;
            }
            Err(e) => {
                outcomes.push(Outcome {
                    id: cand.id,
                    state: cand.status,
                    action: "skipped",
                    bytes: 0,
                    purged: Vec::new(),
                    reason: Some(format!("{e:#}")),
                });
                continue;
            }
        };

        // Capture the discarded summary before the shadow disappears.
        let (mut files_changed, mut typechanges) = match read_meta(&cand.tx_dir) {
            Ok(Some(m)) => (m.files_changed, m.typechanges),
            _ => (0, 0),
        };
        if cand.status == TxStatus::Active && cand.tx_dir.join("shadow").is_dir() {
            if let Ok((files, types)) = summarize_pending(&cand.tx_dir) {
                files_changed = files;
                typechanges = types;
            }
        }

        // Let the backend clean up its own shadow registration (worktree,
        // overlay mount) before removing payload directories.
        if let Ok(cwd) = std::env::current_dir() {
            if let Ok(ctx) = TxContext::load(cand.tx_dir.to_string_lossy().as_ref(), &cwd) {
                let _ = ctx.backend.cleanup(&ctx.paths.shadow());
            }
        }

        let mut purged = Vec::new();
        let mut errors = Vec::new();
        for (name, path) in &payload_existing {
            match remove_payload(path) {
                Ok(()) => purged.push(name.clone()),
                Err(e) => errors.push(format!("{name}: {e:#}")),
            }
        }

        if !errors.is_empty() {
            outcomes.push(Outcome {
                id: cand.id,
                state: cand.status,
                action: "error",
                bytes: 0,
                purged,
                reason: Some(errors.join("; ")),
            });
            continue;
        }

        let new_state = if cand.status == TxStatus::Active {
            if cand.registered {
                if let Some(store) = store.as_ref() {
                    if let Err(e) = store.set_status(&cand.id, TxStatus::Aborted) {
                        outcomes.push(Outcome {
                            id: cand.id,
                            state: cand.status,
                            action: "error",
                            bytes: 0,
                            purged,
                            reason: Some(format!("recording abort status: {e:#}")),
                        });
                        continue;
                    }
                }
            }
            TxStatus::Aborted
        } else {
            cand.status
        };

        let _ = update_meta_state(
            &cand.tx_dir,
            &cand.id,
            new_state.state_name(),
            &cand.backend,
            files_changed,
            typechanges,
        );
        if let Ok(Some(mut meta)) = read_meta(&cand.tx_dir) {
            meta.reclaimed_at = Some(now);
            meta.reclaimed_bytes = Some(bytes);
            meta.purged = purged.clone();
            let _ = write_meta(&cand.tx_dir, &meta);
        }

        total_bytes = total_bytes.saturating_add(bytes);
        outcomes.push(Outcome {
            id: cand.id,
            state: new_state,
            action: "reclaimed",
            bytes,
            purged,
            reason: None,
        });
        drop(lock);
    }

    outcomes.sort_by(|a, b| a.id.cmp(&b.id));

    if json_out {
        let transactions: Vec<Value> = outcomes
            .iter()
            .map(|o| {
                let mut obj = serde_json::Map::new();
                obj.insert("id".into(), json!(o.id));
                obj.insert("state".into(), json!(o.state.state_name()));
                obj.insert("action".into(), json!(o.action));
                obj.insert("reclaimed_bytes".into(), json!(o.bytes));
                obj.insert("purged".into(), json!(o.purged));
                if let Some(reason) = &o.reason {
                    obj.insert("reason".into(), json!(reason));
                }
                Value::Object(obj)
            })
            .collect();
        emit_json(&json!({
            "schema_version": 1,
            "dry_run": args.dry_run,
            "reclaimed_bytes": total_bytes,
            "transactions": transactions,
        }));
    } else {
        if outcomes.is_empty() {
            println!("nothing to reclaim");
        } else {
            for o in &outcomes {
                match o.action {
                    "reclaimed" => println!(
                        "reclaimed {} ({} bytes, {})",
                        o.id,
                        o.bytes,
                        o.state.state_name()
                    ),
                    "would_reclaim" => println!(
                        "would reclaim {} ({} bytes, {})",
                        o.id,
                        o.bytes,
                        o.state.state_name()
                    ),
                    other => println!(
                        "{} {} ({} bytes){}",
                        other,
                        o.id,
                        o.bytes,
                        o.reason
                            .as_ref()
                            .map(|r| format!(": {r}"))
                            .unwrap_or_default()
                    ),
                }
            }
            let verb = if args.dry_run {
                "would reclaim"
            } else {
                "reclaimed"
            };
            println!("{verb} {total_bytes} bytes");
        }
    }
    Ok(0)
}

fn collect_candidates(agent: &Path, store: Option<&TxStore>) -> Result<Vec<Candidate>> {
    let records: Vec<TxRecord> = match store {
        Some(store) => store.list().context("reading transaction index")?,
        None => Vec::new(),
    };
    let mut out: Vec<Candidate> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for record in records {
        seen.insert(record.id.clone());
        out.push(Candidate {
            id: record.id,
            status: record.status,
            backend: record.backend,
            created_at: record.created_at,
            tx_dir: PathBuf::from(record.dir),
            registered: true,
        });
    }
    if agent.is_dir() {
        if let Ok(entries) = std::fs::read_dir(agent) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("tx-") || seen.contains(&name) {
                    continue;
                }
                let tx_dir = entry.path();
                if !tx_dir.is_dir() {
                    continue;
                }
                let meta: TxMeta = read_meta(&tx_dir).ok().flatten().unwrap_or_default();
                let status = TxStatus::parse(&meta.state).unwrap_or(TxStatus::Active);
                let created_at = meta
                    .created_at
                    .or_else(|| {
                        std::fs::metadata(&tx_dir)
                            .ok()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                    })
                    .unwrap_or(0);
                out.push(Candidate {
                    id: name,
                    status,
                    backend: meta.backend,
                    created_at,
                    tx_dir,
                    registered: false,
                });
            }
        }
    }
    out.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(out)
}

/// Directories/files considered reclaimable payload. Lightweight audit data
/// (`receipts/`, `base_manifest.json`, `policy.yaml`, `source`, `meta.json`)
/// is deliberately preserved.
fn payload_paths(tx_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for name in [
        "shadow",
        "base",
        "checkpoints",
        "cache",
        "overlay-upper",
        "overlay-work",
    ] {
        out.push((name.to_string(), tx_dir.join(name)));
    }
    if let Ok(entries) = std::fs::read_dir(tx_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if (name.starts_with("commit-work-") || name.starts_with("overlay-"))
                && !out.iter().any(|(n, _)| *n == name)
            {
                out.push((name, entry.path()));
            }
        }
    }
    out
}

fn remove_payload(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_dir() && !md.file_type().is_symlink() => {
            std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
        }
        Ok(_) => std::fs::remove_file(path).with_context(|| format!("removing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", path.display())),
    }
}
