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
//!
//! Commit deliberately recomputes both shadow and host manifests without the
//! manifest hash cache: conflict detection must never trust stale mtime/size
//! metadata.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::json;
use tx_core::fsutil::symlink_stays_within;
use tx_core::lock::TxLock;
use tx_core::manifest::{diff_manifests, DiffStats, EntryKind, FileChange, Manifest};
use tx_core::sha256_file;
use tx_core::store::TxStatus;

use crate::commands::common::update_meta_state;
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

#[derive(Debug, Clone)]
enum After {
    File,
    Symlink(PathBuf),
    Delete,
}

struct Target {
    change: FileChange,
    rel: PathBuf,
    target: PathBuf,
    after: After,
}

enum Backup {
    File(PathBuf),
    Link(PathBuf),
}

pub fn commit_transaction(tx_id: &str, dry_run: bool, force: bool) -> Result<CommitOutcome> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(tx_id, &cwd)?;
    if !ctx.is_active() {
        anyhow::bail!("transaction {} is not active", ctx.id());
    }
    let _lock = TxLock::acquire_exclusive(&ctx.paths.lock_path())?;

    // Re-verify every hash: never consult the manifest cache for conflict
    // detection or for the commit plan.
    let shadow = ctx.shadow_manifest_fresh()?;
    let host = ctx.host_manifest_fresh()?;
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
    let mut targets: Vec<Target> = Vec::with_capacity(shadow_changes.len());
    for change in &shadow_changes {
        let rel = safe_rel_path(&change.path)?;
        let after_kind = shadow.entry_kind(&change.path);
        // Only a symlink that was already tracked as a symlink in both base
        // and host may be manipulated as a leaf. Any other host symlink is an
        // escape hazard and is refused before mutation.
        let expected_leaf_symlink = ctx.base_manifest.symlinks.contains_key(&change.path)
            && host.symlinks.contains_key(&change.path);
        let target = validate_target(&source, &rel, expected_leaf_symlink)?;
        check_parent_writable(&target)?;
        let after = match after_kind {
            Some(EntryKind::File) => {
                let src = shadow_dir.join(&rel);
                let md = std::fs::symlink_metadata(&src)
                    .with_context(|| format!("reading shadow file {}", src.display()))?;
                if !md.file_type().is_file() {
                    bail!("shadow path {} is not a regular file", src.display());
                }
                After::File
            }
            Some(EntryKind::Symlink) => {
                let src = shadow_dir.join(&rel);
                let md = std::fs::symlink_metadata(&src)
                    .with_context(|| format!("reading shadow symlink {}", src.display()))?;
                if !md.file_type().is_symlink() {
                    bail!(
                        "shadow path {} is tracked as a symlink but is not one",
                        src.display()
                    );
                }
                let link = std::fs::read_link(&src)
                    .with_context(|| format!("reading symlink {}", src.display()))?;
                if !symlink_stays_within(&change.path, &link) {
                    bail!(
                        "refusing unsafe symlink {} -> {}",
                        change.path,
                        link.display()
                    );
                }
                After::Symlink(link)
            }
            None => After::Delete,
        };
        targets.push(Target {
            change: change.clone(),
            rel,
            target,
            after,
        });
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
    let backups = match (|| -> Result<Vec<Option<Backup>>> {
        std::fs::create_dir_all(&stage_dir)?;
        std::fs::create_dir_all(&backup_dir)?;
        prepare_stage_and_backup(&targets, &shadow_dir, &stage_dir, &backup_dir)
    })() {
        Ok(backups) => backups,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&work);
            return Err(e.context("staging commit; host workspace untouched"));
        }
    };

    // Narrow the race window: re-walk the host after staging and refuse on
    // any changed path before applying anything.
    if !force {
        let host_now = ctx.host_manifest_fresh()?;
        let mut raced = Vec::new();
        for target in &targets {
            let path = &target.change.path;
            if manifest_entry(&host_now, path) != manifest_entry(&host, path) {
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
        for (target, backup) in targets.iter().zip(backups) {
            let change = &target.change;
            let rel = safe_rel_path(&change.path)?;
            if !force && !host_matches_snapshot(&target.target, &change.path, &host) {
                conflict_path = Some(change.path.clone());
                return Ok(());
            }
            let existed = std::fs::symlink_metadata(&target.target).is_ok();
            let created_dirs = match &target.after {
                After::File => {
                    let created = create_parent_dirs(&target.target, &source)?;
                    let staged = stage_dir.join(&rel);
                    if let Err(e) = replace_with_staged(&target.target, &staged) {
                        cleanup_created_dirs(&created);
                        return Err(e);
                    }
                    created
                }
                After::Symlink(link) => {
                    let created = create_parent_dirs(&target.target, &source)?;
                    if let Err(e) = replace_with_symlink(&target.target, link) {
                        cleanup_created_dirs(&created);
                        return Err(e);
                    }
                    created
                }
                After::Delete => {
                    if existed {
                        std::fs::remove_file(&target.target)
                            .with_context(|| format!("removing {}", target.target.display()))?;
                    }
                    Vec::new()
                }
            };
            applied.push(Applied {
                target: target.target.clone(),
                backup,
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

    let stats = DiffStats::from_changes(&shadow_changes);
    let _ = update_meta_state(
        &ctx.paths.tx_dir,
        ctx.id(),
        "committed",
        ctx.backend.name(),
        stats.total(),
        stats.typechanges(),
    );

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

/// One host path already mutated by the apply loop.
struct Applied {
    target: PathBuf,
    backup: Option<Backup>,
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
/// and, if it exists, that the leaf is a regular file (or, when explicitly
/// expected, a symlink being replaced/deleted). Returns the target host path.
fn validate_target(source: &Path, rel: &Path, allow_leaf_symlink: bool) -> Result<PathBuf> {
    let target = source.join(rel);
    let comps: Vec<_> = rel.components().collect();
    let mut cur = source.to_path_buf();
    for (i, comp) in comps.iter().enumerate() {
        cur.push(comp.as_os_str());
        let is_leaf = i + 1 == comps.len();
        match std::fs::symlink_metadata(&cur) {
            Ok(md) => {
                if md.file_type().is_symlink() {
                    if is_leaf && allow_leaf_symlink {
                        continue;
                    }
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
/// before any host mutation. Symlink backups retain the raw link target.
fn prepare_stage_and_backup(
    targets: &[Target],
    shadow_dir: &Path,
    stage_dir: &Path,
    backup_dir: &Path,
) -> Result<Vec<Option<Backup>>> {
    let mut backups = Vec::with_capacity(targets.len());
    for target in targets {
        let change = &target.change;
        if matches!(target.after, After::File) {
            let src = shadow_dir.join(&target.rel);
            let staged = stage_dir.join(&target.rel);
            if let Some(parent) = staged.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&src, &staged)
                .with_context(|| format!("staging {} from {}", change.path, src.display()))?;
        }
        let backup = match std::fs::symlink_metadata(&target.target) {
            Ok(md) if md.file_type().is_file() => {
                let backup = backup_dir.join(&target.rel);
                if let Some(parent) = backup.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(&target.target, &backup)
                    .with_context(|| format!("backing up {}", target.target.display()))?;
                Some(Backup::File(backup))
            }
            Ok(md) if md.file_type().is_symlink() => Some(Backup::Link(
                std::fs::read_link(&target.target)
                    .with_context(|| format!("reading {}", target.target.display()))?,
            )),
            Ok(_) => bail!(
                "refusing to touch non-regular file {}",
                target.target.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(e).with_context(|| format!("inspecting {}", target.target.display()))
            }
        };
        backups.push(backup);
    }
    Ok(backups)
}

/// Whether the current host leaf still matches the snapshot captured before
/// staging (kind and content). `None` means the path must not exist.
fn host_matches_snapshot(target: &Path, path: &str, host: &Manifest) -> bool {
    let md = std::fs::symlink_metadata(target);
    match host.entry_kind(path) {
        Some(EntryKind::File) => match (host.files.get(path), md) {
            (Some(entry), Ok(md)) if md.file_type().is_file() => {
                sha256_file(target).ok().as_deref() == Some(entry.sha256.as_str())
            }
            _ => false,
        },
        Some(EntryKind::Symlink) => match (host.symlinks.get(path), md) {
            (Some(entry), Ok(md)) if md.file_type().is_symlink() => std::fs::read_link(target)
                .ok()
                .map(|t| t.to_string_lossy() == entry.target.as_str())
                .unwrap_or(false),
            _ => false,
        },
        None => md.is_err(),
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

/// Atomically replace `target` with a symlink via a temp symlink + rename.
fn replace_with_symlink(target: &Path, link_target: &Path) -> Result<()> {
    let parent = target.parent().context("target has no parent directory")?;
    let name = target
        .file_name()
        .context("target has no file name")?
        .to_string_lossy();
    let tmp = parent.join(format!(".{name}.tx-{}.lnk.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(link_target, &tmp)
            .with_context(|| format!("creating symlink {}", tmp.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = link_target;
        bail!("committing symlinks requires Unix");
    }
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
            Some(Backup::File(backup)) => replace_with_staged(&a.target, backup),
            Some(Backup::Link(link)) => replace_with_symlink(&a.target, link),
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

/// Kind + content digest of a path in a manifest.
fn manifest_entry(m: &Manifest, path: &str) -> Option<(EntryKind, String)> {
    let kind = m.entry_kind(path)?;
    let sha = m.entry_sha256(path)?;
    Some((kind, sha))
}

/// Paths changed in *both* shadow and host (relative to base) whose results
/// differ. Identical concurrent edits (same kind and content, or both deleted)
/// are not conflicts.
fn conflicting_paths(base: &Manifest, shadow: &Manifest, host: &Manifest) -> Vec<String> {
    let paths: BTreeSet<String> = base
        .files
        .keys()
        .chain(base.symlinks.keys())
        .chain(shadow.files.keys())
        .chain(shadow.symlinks.keys())
        .chain(host.files.keys())
        .chain(host.symlinks.keys())
        .cloned()
        .collect();

    let mut out = Vec::new();
    for path in paths {
        let b = manifest_entry(base, &path);
        let s = manifest_entry(shadow, &path);
        let h = manifest_entry(host, &path);
        let s_changed = s != b;
        let h_changed = h != b;
        let s_eq_h = s == h;
        if s_changed && h_changed && !s_eq_h {
            out.push(path);
        }
    }
    out
}
