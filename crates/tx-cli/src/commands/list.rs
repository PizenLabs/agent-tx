//! `tx list` — deterministic transaction inventory for humans and machines.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tx_core::fsutil::dir_size_bytes;
use tx_core::manifest::{diff_manifests, DiffStats, Manifest};
use tx_core::store::{TxRecord, TxStatus, TxStore};
use tx_policy::Policy;

use crate::commands::common::{iso_utc, read_meta, unix_now};
use crate::output::emit_json;
use crate::{ListArgs, ListState};

struct Listed {
    id: String,
    state: TxStatus,
    backend: String,
    created_at: i64,
    files_changed: usize,
    typechanges: usize,
    disk_bytes: u64,
    task: Option<String>,
    owner: Option<String>,
    error: Option<String>,
}

pub fn run(args: &ListArgs, json_out: bool) -> Result<i32> {
    let dir = args
        .dir
        .canonicalize()
        .with_context(|| format!("resolving workspace {}", args.dir.display()))?;
    let agent = dir.join(".agent-tx");
    let db = agent.join("state.db");

    let records: Vec<TxRecord> = if db.exists() {
        let store = TxStore::open(&db).with_context(|| {
            format!(
                "opening transaction index {} (corrupt state.db?)",
                db.display()
            )
        })?;
        store
            .list()
            .with_context(|| format!("reading transaction index {}", db.display()))?
    } else {
        Vec::new()
    };

    let mut by_id: BTreeMap<String, Listed> = BTreeMap::new();
    for record in &records {
        let tx_dir = PathBuf::from(&record.dir);
        let listed = build_listed(
            &record.id,
            record.status,
            &record.backend,
            record.created_at,
            &tx_dir,
            record.task.clone(),
            record.owner.clone(),
        );
        by_id.insert(record.id.clone(), listed);
    }

    // Include transaction directories not registered in the index (for
    // example a crash between directory creation and DB insertion), using
    // meta.json when readable. Registered records stay authoritative.
    if agent.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&agent) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("tx-") || by_id.contains_key(&name) {
                    continue;
                }
                let tx_dir = entry.path();
                if !tx_dir.is_dir() {
                    continue;
                }
                let (meta, meta_err) = match read_meta(&tx_dir) {
                    Ok(m) => (m, None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
                let meta = meta.unwrap_or_default();
                let state = TxStatus::parse(&meta.state).unwrap_or(TxStatus::Active);
                let created_at = meta.created_at.or_else(|| dir_mtime(&tx_dir)).unwrap_or(0);
                let mut listed = build_listed(
                    &name,
                    state,
                    if meta.backend.is_empty() {
                        "unknown"
                    } else {
                        &meta.backend
                    },
                    created_at,
                    &tx_dir,
                    meta.task.clone(),
                    meta.owner.clone(),
                );
                if listed.error.is_none() {
                    listed.error = meta_err;
                }
                by_id.insert(name, listed);
            }
        }
    }

    let mut listed: Vec<Listed> = by_id
        .into_values()
        .filter(|t| match args.state {
            ListState::All => true,
            ListState::Pending => t.state == TxStatus::Active,
            ListState::Committed => t.state == TxStatus::Committed,
            ListState::Aborted => t.state == TxStatus::Aborted,
        })
        .collect();
    listed.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    let now = unix_now();
    if json_out {
        let transactions: Vec<Value> = listed.iter().map(|t| entry_json(t, now)).collect();
        emit_json(&json!({
            "schema_version": 1,
            "transactions": transactions,
        }));
    } else if listed.is_empty() {
        println!("no transactions");
    } else {
        println!(
            "{:<22} {:<9} {:<8} {:>6} {:>10} {:>10} {:<16} TASK/OWNER",
            "ID", "STATE", "BACKEND", "FILES", "TYPECHANGES", "DISK", "AGE"
        );
        for t in &listed {
            let age = (now - t.created_at).max(0);
            let assoc = match (&t.task, &t.owner) {
                (Some(task), Some(owner)) => format!("{task}/{owner}"),
                (Some(task), None) => task.clone(),
                (None, Some(owner)) => format!("/{owner}"),
                (None, None) => "-".to_string(),
            };
            println!(
                "{:<22} {:<9} {:<8} {:>6} {:>10} {:>10} {:<16} {}",
                t.id,
                t.state.state_name(),
                t.backend,
                t.files_changed,
                t.typechanges,
                t.disk_bytes,
                format_age(age),
                assoc,
            );
            if let Some(err) = &t.error {
                println!("  warning: {err}");
            }
        }
    }
    Ok(0)
}

fn build_listed(
    id: &str,
    state: TxStatus,
    backend: &str,
    created_at: i64,
    tx_dir: &Path,
    db_task: Option<String>,
    db_owner: Option<String>,
) -> Listed {
    let mut error: Option<String> = None;
    let meta = if tx_dir.is_dir() {
        match read_meta(tx_dir) {
            Ok(m) => m,
            Err(e) => {
                error = Some(format!("{e:#}"));
                None
            }
        }
    } else {
        error = Some(format!(
            "transaction directory {} is missing",
            tx_dir.display()
        ));
        None
    };

    let mut files_changed = meta.as_ref().map(|m| m.files_changed).unwrap_or(0);
    let mut typechanges = meta.as_ref().map(|m| m.typechanges).unwrap_or(0);

    if state == TxStatus::Active && tx_dir.join("shadow").is_dir() {
        match summarize_pending(tx_dir) {
            Ok((files, types)) => {
                files_changed = files;
                typechanges = types;
            }
            Err(e) => {
                if error.is_none() {
                    error = Some(format!("computing shadow diff: {e:#}"));
                }
            }
        }
    }

    let task = meta.as_ref().and_then(|m| m.task.clone()).or(db_task);
    let owner = meta.as_ref().and_then(|m| m.owner.clone()).or(db_owner);
    let disk_bytes = if tx_dir.is_dir() {
        dir_size_bytes(tx_dir)
    } else {
        0
    };

    Listed {
        id: id.to_string(),
        state,
        backend: backend.to_string(),
        created_at,
        files_changed,
        typechanges,
        disk_bytes,
        task,
        owner,
        error,
    }
}

pub(crate) fn summarize_pending(tx_dir: &Path) -> Result<(usize, usize)> {
    let base = Manifest::load(&tx_dir.join("base_manifest.json"))?;
    let policy = Policy::load(&tx_dir.join("policy.yaml"))?;
    let shadow = tx_dir.join("shadow");
    let manifest = Manifest::from_dir_cached(
        &shadow,
        &policy.workspace.exclude_globs,
        Some(policy.workspace.max_file_bytes),
        &tx_dir.join("cache").join("shadow-manifest.json"),
    )?;
    let changes = diff_manifests(&base, &manifest);
    let stats = DiffStats::from_changes(&changes);
    Ok((stats.total(), stats.typechanges()))
}

fn entry_json(t: &Listed, now: i64) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), json!(t.id));
    obj.insert("state".into(), json!(t.state.state_name()));
    obj.insert("backend".into(), json!(t.backend));
    obj.insert("created_at".into(), json!(t.created_at));
    obj.insert("created_at_iso".into(), json!(iso_utc(t.created_at)));
    obj.insert("age_seconds".into(), json!((now - t.created_at).max(0)));
    obj.insert("files_changed".into(), json!(t.files_changed));
    obj.insert("typechanges".into(), json!(t.typechanges));
    obj.insert("disk_bytes".into(), json!(t.disk_bytes));
    obj.insert(
        "task".into(),
        t.task.as_ref().map(|v| json!(v)).unwrap_or(Value::Null),
    );
    obj.insert(
        "owner".into(),
        t.owner.as_ref().map(|v| json!(v)).unwrap_or(Value::Null),
    );
    if let Some(err) = &t.error {
        obj.insert("error".into(), json!(err));
    }
    Value::Object(obj)
}

fn dir_mtime(path: &Path) -> Option<i64> {
    let md = std::fs::metadata(path).ok()?;
    let modified = md.modified().ok()?;
    modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

fn format_age(secs: i64) -> String {
    let secs = secs.max(0) as u64;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}
