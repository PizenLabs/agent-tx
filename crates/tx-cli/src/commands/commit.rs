//! `tx commit` — apply shadow changes to the host workspace, refusing on
//! conflicting concurrent host edits and rolling back partial failures.
//!
//! The apply is staged: every target path and its parent directory are
//! validated first (no `..`, no symlink components, writable parent), new
//! contents and original host files are copied into a private work directory
//! under the transaction, and only then are host files replaced one by one via
//! a temp file + `rename` in the destination directory. Each file is
//! re-checked against the host snapshot taken before staging (CAS), so a
//! host edit racing the commit is reported as a conflict (exit `3`). Any
//! failure after the first mutation restores every applied file from backup
//! and removes directories created for additions; if restoration itself
//! fails, the backup location is reported.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::json;
use tx_core::lock::TxLock;
use tx_core::manifest::{diff_manifests, FileChange, FileEntry, FileOp, Manifest};
use tx_core::sha256_file;
use tx_core::store::TxStatus;

use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::CommitArgs;

/// Result of a commit attempt, before output formatting.
pub struct CommitOutcome {
    pub tx_id: String,
    pub exit_code: i32,
    pub dry_run: bool,
    pub would_apply: Vec<FileChange>,
    pub conflicts: Vec<String>,
    pub applied: usize,
    pub forced: bool,
}

pub fn run(args: &CommitArgs, json_out: bool) -> Result<i32> {
    let outcome = commit_transaction(&args.tx_id, args.dry_run, args.force)?;
    if json_out {
        if outcome.dry_run {
            emit_json(&json!({
                "tx_id": &outcome.tx_id,
                "dry_run": true,
                "would_apply": &outcome.would_apply,
                "conflicts": &outcome.conflicts,
            }));
        } else if outcome.exit_code == 3 {
            emit_json(&json!({
                "tx_id": &outcome.tx_id,
                "status": "conflict",
                "conflicts": &outcome.conflicts,
            }));
        } else {
            emit_json(&json!({
                "tx_id": &outcome.tx_id,
                "status": "committed",
                "applied": outcome.applied,
                "forced": outcome.forced,
            }));
        }
    } else if outcome.dry_run {
        println!("would apply {} file(s):", outcome.would_apply.len());
        for change in &outcome.would_apply {
            println!("  {:?} {}", change.op, change.path);
        }
        if !outcome.conflicts.is_empty() {
            println!("conflicts ({}):", outcome.conflicts.len());
            for p in &outcome.conflicts {
                println!("  {p}");
            }
        }
    } else if outcome.exit_code == 3 {
        print_conflict(&outcome.conflicts);
    } else {
        println!("committed {} file(s)", outcome.applied);
    }
    Ok(outcome.exit_code)
}

pub fn commit_transaction(tx_id: &str, dry_run: bool, force: bool) -> Result<CommitOutcome> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(tx_id, &cwd)?;
    if !ctx.is_active() {
        anyhow::bail!("transaction {} is not active", ctx.id());
    }
    let _lock = TxLock::acquire_exclusive(&ctx.paths.lock_path())?;

    let shadow = ctx.shadow_manifest()?;
    let host = ctx.host_manifest()?;
    let shadow_changes = diff_manifests(&ctx.base_manifest, &shadow);
    let conflicts = conflicting_paths(&ctx.base_manifest, &shadow, &host);

    if dry_run {
        return Ok(CommitOutcome {
            tx_id: ctx.id().to_string(),
            exit_code: 0,
            dry_run: true,
            would_apply: shadow_changes,
            conflicts,
            applied: 0,
            forced: false,
        });
    }

    if !conflicts.is_empty() && !force {
        return Ok(CommitOutcome {
            tx_id: ctx.id().to_string(),
            exit_code: 3,
            dry_run: false,
            would_apply: shadow_changes,
            conflicts,
            applied: 0,
            forced: false,
        });
    }

    let shadow_dir = ctx.paths.shadow();
    let source = ctx.paths.source.clone();

    // Validate and resolve every target before touching the host.
    let mut targets: Vec<(FileChange, PathBuf)> = Vec::with_capacity(shadow_changes.len());
    for change in &shadow_changes {
        let rel = safe_rel_path(&change.path)?;
        let target = validate_target(&source, &rel)?;
        check_parent_writable(&target)?;
        if matches!(change.op, FileOp::Add | FileOp::Modify) {
            let src = shadow_dir.join(&rel);
            let md = std::fs::symlink_metadata(&src)
                .with_context(|| format!("reading shadow file {}", src.display()))?;
            if !md.file_type().is_file() {
                bail!("shadow path {} is not a regular file", src.display());
            }
        }
        targets.push((change.clone(), target));
    }

    // Stage new contents and backups into a private dir under the transaction
    // (same filesystem as the workspace). A failure here leaves the host
    // untouched.
    let work = ctx
        .paths
        .tx_dir
        .join(format!("commit-work-{}", std::process::id()));
    let stage_dir = work.join("stage");
    let backup_dir = work.join("backup");
    if let Err(e) = (|| -> Result<()> {
        std::fs::create_dir_all(&stage_dir)?;
        std::fs::create_dir_all(&backup_dir)?;
        prepare_stage_and_backup(&targets, &shadow_dir, &stage_dir, &backup_dir)
    })() {
        let _ = std::fs::remove_dir_all(&work);
        return Err(e.context("staging commit; host workspace untouched"));
    }

    // Narrow the race window: re-walk the host after staging and refuse on
    // any changed path before applying anything.
    if !force {
        let host_now = ctx.host_manifest()?;
        let mut raced = Vec::new();
        for (change, _) in &targets {
            let path = &change.path;
            let same = match (host_now.files.get(path), host.files.get(path)) {
                (Some(a), Some(b)) => a.sha256 == b.sha256,
                (None, None) => true,
                _ => false,
            };
            if !same {
                raced.push(path.clone());
            }
        }
        if !raced.is_empty() {
            let _ = std::fs::remove_dir_all(&work);
            return Ok(CommitOutcome {
                tx_id: ctx.id().to_string(),
                exit_code: 3,
                dry_run: false,
                would_apply: shadow_changes,
                conflicts: raced,
                applied: 0,
                forced: false,
            });
        }
    }

    // Apply with per-file CAS recheck against the host snapshot; roll back on
    // any failure or newly detected conflict.
    let mut applied: Vec<Applied> = Vec::new();
    let mut conflict_path: Option<String> = None;
    let apply_result: Result<()> = (|| {
        for (change, target) in &targets {
            let rel = safe_rel_path(&change.path)?;
            if !force && !host_matches_snapshot(target, &change.path, &host) {
                conflict_path = Some(change.path.clone());
                return Ok(());
            }
            let staged = stage_dir.join(&rel);
            let backup = backup_dir.join(&rel);
            let existed = std::fs::symlink_metadata(target).is_ok();
            let backup_opt = if existed { Some(backup.clone()) } else { None };
            let created_dirs = match change.op {
                FileOp::Add | FileOp::Modify => {
                    let created = create_parent_dirs(target, &source)?;
                    if let Err(e) = replace_with_staged(target, &staged) {
                        cleanup_created_dirs(&created);
                        return Err(e);
                    }
                    created
                }
                FileOp::Delete => {
                    if existed {
                        std::fs::remove_file(target)
                            .with_context(|| format!("removing {}", target.display()))?;
                    }
                    Vec::new()
                }
            };
            applied.push(Applied {
                target: target.clone(),
                backup: backup_opt,
                created_dirs,
            });
        }
        Ok(())
    })();

    if let Some(path) = conflict_path {
        let rb = rollback_applied(&applied);
        let _ = std::fs::remove_dir_all(&work);
        if let Err(e) = rb {
            return Err(anyhow::anyhow!(
                "commit conflict on {path}; rollback of earlier files failed: {e:#}; backups kept at {}",
                backup_dir.display()
            ));
        }
        return Ok(CommitOutcome {
            tx_id: ctx.id().to_string(),
            exit_code: 3,
            dry_run: false,
            would_apply: shadow_changes,
            conflicts: vec![path],
            applied: 0,
            forced: false,
        });
    }

    if let Err(e) = apply_result {
        let rb = rollback_applied(&applied);
        let _ = std::fs::remove_dir_all(&work);
        return match rb {
            Ok(()) => Err(e.context("commit failed; host workspace rolled back")),
            Err(re) => Err(anyhow::anyhow!(
                "commit failed: {e:#}; rollback also failed: {re:#}; backups kept at {}",
                backup_dir.display()
            )),
        };
    }

    if let Err(e) = ctx
        .store()
        .and_then(|s| s.set_status(ctx.id(), TxStatus::Committed))
    {
        let rb = rollback_applied(&applied);
        let _ = std::fs::remove_dir_all(&work);
        return match rb {
            Ok(()) => Err(e.context("recording commit status failed; host rolled back")),
            Err(re) => Err(anyhow::anyhow!(
                "recording commit status failed: {e:#}; rollback also failed: {re:#}; backups kept at {}",
                backup_dir.display()
            )),
        };
    }

    let _ = std::fs::remove_dir_all(&work);
    let _ = ctx.backend.cleanup(&shadow_dir);

    let applied_count = shadow_changes.len();
    let forced = !conflicts.is_empty() && force;
    Ok(CommitOutcome {
        tx_id: ctx.id().to_string(),
        exit_code: 0,
        dry_run: false,
        would_apply: shadow_changes,
        conflicts,
        applied: applied_count,
        forced,
    })
}

fn print_conflict(conflicts: &[String]) {
    println!(
        "commit blocked: {} conflicting file(s) changed on the host:",
        conflicts.len()
    );
    for p in conflicts {
        println!("  {p}");
    }
    println!("re-run with --force to overwrite host changes, or resolve them first");
}

/// One host file already mutated by the apply loop.
struct Applied {
    target: PathBuf,
    backup: Option<PathBuf>,
    created_dirs: Vec<PathBuf>,
}

/// Reject absolute paths, `..`, and empty paths from a manifest.
fn safe_rel_path(path: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    if p.is_absolute() {
        bail!("refusing absolute manifest path {path:?}");
    }
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("refusing unsafe manifest path {path:?}")
            }
        }
    }
    if out.as_os_str().is_empty() {
        bail!("refusing empty manifest path");
    }
    Ok(out)
}

/// Verify that `rel` resolves inside `source` without traversing any symlink
/// and, if it exists, that the leaf is a regular file. Returns the target
/// host path.
fn validate_target(source: &Path, rel: &Path) -> Result<PathBuf> {
    let target = source.join(rel);
    let comps: Vec<_> = rel.components().collect();
    let mut cur = source.to_path_buf();
    for (i, comp) in comps.iter().enumerate() {
        cur.push(comp.as_os_str());
        let is_leaf = i + 1 == comps.len();
        match std::fs::symlink_metadata(&cur) {
            Ok(md) => {
                if md.file_type().is_symlink() {
                    bail!("refusing to traverse symlink {}", cur.display());
                }
                if is_leaf {
                    if !md.file_type().is_file() {
                        bail!("refusing non-regular target {}", cur.display());
                    }
                } else if !md.file_type().is_dir() {
                    bail!("path component {} is not a directory", cur.display());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e).with_context(|| format!("inspecting {}", cur.display())),
        }
    }
    Ok(target)
}

/// Refuse commits whose destination directory is not writable, before any
/// host mutation. Walks up to the nearest existing ancestor for additions
/// whose parent directories do not exist yet.
fn check_parent_writable(target: &Path) -> Result<()> {
    let mut cur = target
        .parent()
        .context("target has no parent directory")?
        .to_path_buf();
    loop {
        match std::fs::symlink_metadata(&cur) {
            Ok(md) => {
                if md.file_type().is_symlink() || !md.file_type().is_dir() {
                    bail!("refusing non-directory parent {}", cur.display());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStrExt;
                    let c = std::ffi::CString::new(cur.as_os_str().as_bytes())
                        .map_err(|_| anyhow::anyhow!("path contains NUL: {}", cur.display()))?;
                    let ok = unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) } == 0;
                    if !ok {
                        let err = std::io::Error::last_os_error();
                        bail!("parent directory {} is not writable: {err}", cur.display());
                    }
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match cur.parent() {
                Some(p) => cur = p.to_path_buf(),
                None => bail!("path {} has no existing parent directory", target.display()),
            },
            Err(e) => return Err(e).with_context(|| format!("inspecting {}", cur.display())),
        }
    }
}

/// Copy shadow contents and existing host files into the private work dir
/// before any host mutation.
fn prepare_stage_and_backup(
    targets: &[(FileChange, PathBuf)],
    shadow_dir: &Path,
    stage_dir: &Path,
    backup_dir: &Path,
) -> Result<()> {
    for (change, target) in targets {
        let rel = safe_rel_path(&change.path)?;
        if matches!(change.op, FileOp::Add | FileOp::Modify) {
            let src = shadow_dir.join(&rel);
            let staged = stage_dir.join(&rel);
            if let Some(parent) = staged.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&src, &staged)
                .with_context(|| format!("staging {} from {}", change.path, src.display()))?;
        }
        match std::fs::symlink_metadata(target) {
            Ok(md) if md.file_type().is_file() => {
                let backup = backup_dir.join(&rel);
                if let Some(parent) = backup.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(target, &backup)
                    .with_context(|| format!("backing up {}", target.display()))?;
            }
            Ok(_) => bail!("refusing to touch non-regular file {}", target.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("inspecting {}", target.display())),
        }
    }
    Ok(())
}

/// Whether the current host file still matches the snapshot taken before
/// staging. `expected == None` means the file must not exist.
fn host_matches_snapshot(target: &Path, path: &str, host: &Manifest) -> bool {
    match host.files.get(path) {
        Some(entry) => match std::fs::symlink_metadata(target) {
            Ok(md) if md.file_type().is_file() => {
                sha256_file(target).ok().as_deref() == Some(entry.sha256.as_str())
            }
            _ => false,
        },
        None => std::fs::symlink_metadata(target).is_err(),
    }
}

/// Create `target`'s missing parent directories, returning the ones actually
/// created (in creation order) so they can be removed on rollback.
fn create_parent_dirs(target: &Path, source: &Path) -> Result<Vec<PathBuf>> {
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cur = target
        .parent()
        .context("target has no parent directory")?
        .to_path_buf();
    loop {
        if cur == source {
            break;
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(md) => {
                if md.file_type().is_symlink() || !md.file_type().is_dir() {
                    bail!("refusing non-directory parent {}", cur.display());
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur.clone());
                match cur.parent() {
                    Some(p) => cur = p.to_path_buf(),
                    None => bail!("path {} has no existing ancestor", target.display()),
                }
            }
            Err(e) => return Err(e).with_context(|| format!("inspecting {}", cur.display())),
        }
    }
    let mut created = Vec::new();
    for dir in missing.iter().rev() {
        match std::fs::create_dir(dir) {
            Ok(()) => created.push(dir.clone()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                cleanup_created_dirs(&created);
                return Err(e).with_context(|| format!("creating {}", dir.display()));
            }
        }
    }
    Ok(created)
}

fn cleanup_created_dirs(created: &[PathBuf]) {
    for dir in created.iter().rev() {
        let _ = std::fs::remove_dir(dir);
    }
}

/// Atomically replace `target` with `staged` bytes via a temp file in the
/// destination directory.
fn replace_with_staged(target: &Path, staged: &Path) -> Result<()> {
    let parent = target.parent().context("target has no parent directory")?;
    let name = target
        .file_name()
        .context("target has no file name")?
        .to_string_lossy();
    let tmp = parent.join(format!(".{name}.tx-{}.tmp", std::process::id()));
    std::fs::copy(staged, &tmp).with_context(|| format!("writing temp file {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("committing {}", target.display()));
    }
    Ok(())
}

/// Restore every applied change in reverse order. Attempts all entries and
/// reports collected errors instead of stopping at the first failure.
fn rollback_applied(applied: &[Applied]) -> Result<()> {
    let mut errors = Vec::new();
    for a in applied.iter().rev() {
        let res: Result<()> = match &a.backup {
            Some(backup) => replace_with_staged(&a.target, backup),
            None => match std::fs::remove_file(&a.target) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e).with_context(|| format!("removing {}", a.target.display())),
            },
        };
        if let Err(e) = res {
            errors.push(format!("{e:#}"));
        }
        cleanup_created_dirs(&a.created_dirs);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("; "))
    }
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
