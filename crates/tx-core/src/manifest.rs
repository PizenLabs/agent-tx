//! The workspace manifest: canonical hashes of a directory tree.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::fsutil::{collect_manifest_entries, WalkKind};
use crate::{sha256_file, sha256_hex};

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
const CACHE_SCHEMA_VERSION: u32 = 1;

/// Metadata for a single tracked regular file. Paths are keys of
/// [`Manifest::files`], kept as workspace-relative `/`-separated strings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub sha256: String,
    pub size: u64,
}

/// Metadata for a tracked workspace-internal symlink. The target is stored
/// raw (never resolved); absolute or escaping links are excluded during the
/// walk and never appear here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymlinkEntry {
    pub target: String,
}

/// The kind of manifest entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Symlink,
}

/// A snapshot of a workspace: the SHA-256 of every tracked file plus the raw
/// target of every tracked internal symlink.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub schema_version: u32,
    pub files: BTreeMap<String, FileEntry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub symlinks: BTreeMap<String, SymlinkEntry>,
}

impl Manifest {
    /// Build a manifest of `root`, skipping excluded paths and any file
    /// larger than `max_file_bytes` (when `Some`). Every hash is recomputed.
    pub fn from_dir(root: &Path, excludes: &[String], max_file_bytes: Option<u64>) -> Result<Self> {
        Self::build(root, excludes, max_file_bytes, None)
    }

    /// Like [`Manifest::from_dir`], but reuse SHA-256 digests from a
    /// persistent cache at `cache_path` when the file's size, mtime, ctime,
    /// inode and device all match. Cache failures are never fatal.
    ///
    /// Callers that make safety decisions (notably `tx commit`) MUST use the
    /// uncached [`Manifest::from_dir`] path or an explicitly fresh method.
    pub fn from_dir_cached(
        root: &Path,
        excludes: &[String],
        max_file_bytes: Option<u64>,
        cache_path: &Path,
    ) -> Result<Self> {
        Self::build(root, excludes, max_file_bytes, Some(cache_path))
    }

    fn build(
        root: &Path,
        excludes: &[String],
        max_file_bytes: Option<u64>,
        cache_path: Option<&Path>,
    ) -> Result<Self> {
        let root = root
            .canonicalize()
            .with_context(|| format!("canonicalizing workspace {}", root.display()))?;
        let cache = cache_path
            .and_then(|p| load_cache(p, &root))
            .unwrap_or_default();

        let mut files = BTreeMap::new();
        let mut symlinks = BTreeMap::new();
        let mut fresh_cache: BTreeMap<String, CacheEntry> = BTreeMap::new();

        for entry in collect_manifest_entries(&root, excludes)? {
            match entry.kind {
                WalkKind::File => {
                    let md = std::fs::symlink_metadata(&entry.abs)
                        .with_context(|| format!("stat {}", entry.abs.display()))?;
                    let size = md.len();
                    if let Some(max) = max_file_bytes {
                        if size > max {
                            continue;
                        }
                    }
                    let stamp = file_stamp(&md);
                    let cached_sha = stamp.as_ref().and_then(|st| {
                        cache
                            .entries
                            .get(&entry.rel)
                            .filter(|ce| ce.matches(size, st))
                            .map(|ce| ce.sha256.clone())
                    });
                    let sha256 = match cached_sha {
                        Some(sha) => sha,
                        None => sha256_file(&entry.abs)
                            .with_context(|| format!("hash {}", entry.abs.display()))?,
                    };
                    if let Some(st) = stamp {
                        fresh_cache.insert(entry.rel.clone(), CacheEntry::new(size, st, &sha256));
                    }
                    files.insert(entry.rel, FileEntry { sha256, size });
                }
                WalkKind::Symlink(target) => {
                    symlinks.insert(entry.rel, SymlinkEntry { target });
                }
            }
        }

        if let Some(path) = cache_path {
            let file = CacheFile {
                schema_version: CACHE_SCHEMA_VERSION,
                root: root.to_string_lossy().into_owned(),
                entries: fresh_cache,
            };
            save_cache(path, &file);
        }

        Ok(Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            files,
            symlinks,
        })
    }

    /// Load a manifest from JSON.
    pub fn load(path: &Path) -> Result<Self> {
        let data =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let m: Manifest =
            serde_json::from_str(&data).with_context(|| format!("parsing {}", path.display()))?;
        if m.schema_version != MANIFEST_SCHEMA_VERSION {
            anyhow::bail!(
                "unsupported manifest schema_version {} (expected {})",
                m.schema_version,
                MANIFEST_SCHEMA_VERSION
            );
        }
        Ok(m)
    }

    /// Persist as JSON.
    pub fn save(&self, path: &Path) -> Result<()> {
        let data = serde_json::to_string_pretty(self)?;
        std::fs::write(path, data).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    pub fn entry_kind(&self, path: &str) -> Option<EntryKind> {
        if self.files.contains_key(path) {
            Some(EntryKind::File)
        } else if self.symlinks.contains_key(path) {
            Some(EntryKind::Symlink)
        } else {
            None
        }
    }

    /// Canonical content digest for a tracked entry: file SHA-256, or the
    /// SHA-256 of the raw symlink target bytes.
    pub fn entry_sha256(&self, path: &str) -> Option<String> {
        if let Some(f) = self.files.get(path) {
            Some(f.sha256.clone())
        } else {
            self.symlinks
                .get(path)
                .map(|s| sha256_hex(s.target.as_bytes()))
        }
    }

    pub fn link_target(&self, path: &str) -> Option<&str> {
        self.symlinks.get(path).map(|s| s.target.as_str())
    }

    /// Number of tracked entries (regular files + internal symlinks).
    pub fn entry_count(&self) -> usize {
        self.files.len() + self.symlinks.len()
    }
}

/// The kind of change detected between two manifests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileOp {
    Add,
    Modify,
    Delete,
    TypeChange,
}

/// One changed file between two manifests.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub op: FileOp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256_after: Option<String>,
}

/// Diff `base` against `now`, producing the list of changes that turn `base`
/// into `now`. Sorted by path. A path that changes kind (regular file <->
/// symlink) is reported as [`FileOp::TypeChange`].
pub fn diff_manifests(base: &Manifest, now: &Manifest) -> Vec<FileChange> {
    let mut paths: BTreeSet<&String> = BTreeSet::new();
    paths.extend(base.files.keys());
    paths.extend(base.symlinks.keys());
    paths.extend(now.files.keys());
    paths.extend(now.symlinks.keys());

    let mut changes = Vec::new();
    for path in paths {
        let before_kind = base.entry_kind(path);
        let after_kind = now.entry_kind(path);
        let before_sha = base.entry_sha256(path);
        let after_sha = now.entry_sha256(path);
        match (before_kind, after_kind) {
            (None, Some(_)) => changes.push(FileChange {
                path: path.clone(),
                op: FileOp::Add,
                sha256_before: None,
                sha256_after: after_sha,
            }),
            (Some(_), None) => changes.push(FileChange {
                path: path.clone(),
                op: FileOp::Delete,
                sha256_before: before_sha,
                sha256_after: None,
            }),
            (Some(bk), Some(ak)) if bk != ak => changes.push(FileChange {
                path: path.clone(),
                op: FileOp::TypeChange,
                sha256_before: before_sha,
                sha256_after: after_sha,
            }),
            (Some(_), Some(_)) if before_sha != after_sha => changes.push(FileChange {
                path: path.clone(),
                op: FileOp::Modify,
                sha256_before: before_sha,
                sha256_after: after_sha,
            }),
            _ => {}
        }
    }
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    changes
}

/// Counts per operation for `--stat` style output.
#[derive(Debug, Default, Serialize)]
pub struct DiffStats {
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
    pub typechanged: usize,
}

impl DiffStats {
    pub fn from_changes(changes: &[FileChange]) -> Self {
        let mut s = DiffStats::default();
        for c in changes {
            match c.op {
                FileOp::Add => s.added += 1,
                FileOp::Modify => s.modified += 1,
                FileOp::Delete => s.deleted += 1,
                FileOp::TypeChange => s.typechanged += 1,
            }
        }
        s
    }

    pub fn total(&self) -> usize {
        self.added + self.modified + self.deleted + self.typechanged
    }

    pub fn typechanges(&self) -> usize {
        self.typechanged
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    inode: u64,
    dev: u64,
}

#[cfg(unix)]
fn file_stamp(md: &std::fs::Metadata) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    let mtime_ns = md
        .mtime()
        .checked_mul(1_000_000_000)?
        .checked_add(md.mtime_nsec())?;
    let ctime_ns = md
        .ctime()
        .checked_mul(1_000_000_000)?
        .checked_add(md.ctime_nsec())?;
    Some(FileStamp {
        size: md.len(),
        mtime_ns,
        ctime_ns,
        inode: md.ino(),
        dev: md.dev(),
    })
}

#[cfg(not(unix))]
fn file_stamp(_md: &std::fs::Metadata) -> Option<FileStamp> {
    None
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CacheEntry {
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    inode: u64,
    dev: u64,
    sha256: String,
}

impl CacheEntry {
    fn new(size: u64, stamp: FileStamp, sha256: &str) -> Self {
        CacheEntry {
            size,
            mtime_ns: stamp.mtime_ns,
            ctime_ns: stamp.ctime_ns,
            inode: stamp.inode,
            dev: stamp.dev,
            sha256: sha256.to_string(),
        }
    }

    fn matches(&self, size: u64, stamp: &FileStamp) -> bool {
        self.size == size
            && self.mtime_ns == stamp.mtime_ns
            && self.ctime_ns == stamp.ctime_ns
            && self.inode == stamp.inode
            && self.dev == stamp.dev
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheFile {
    schema_version: u32,
    root: String,
    entries: BTreeMap<String, CacheEntry>,
}

impl Default for CacheFile {
    fn default() -> Self {
        CacheFile {
            schema_version: CACHE_SCHEMA_VERSION,
            root: String::new(),
            entries: BTreeMap::new(),
        }
    }
}

fn load_cache(path: &Path, root: &Path) -> Option<CacheFile> {
    let data = std::fs::read_to_string(path).ok()?;
    let cache: CacheFile = serde_json::from_str(&data).ok()?;
    if cache.schema_version != CACHE_SCHEMA_VERSION {
        return None;
    }
    if cache.root != root.to_string_lossy() {
        return None;
    }
    Some(cache)
}

fn save_cache(path: &Path, cache: &CacheFile) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(data) = serde_json::to_string(cache) else {
        return;
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "manifest-cache.json".to_string());
    let tmp = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, data).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typechange_is_detected_between_file_and_symlink() {
        let mut base = Manifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            ..Default::default()
        };
        base.files.insert(
            "a.txt".to_string(),
            FileEntry {
                sha256: sha256_hex(b"a\n"),
                size: 2,
            },
        );
        let mut now = Manifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            ..Default::default()
        };
        now.symlinks.insert(
            "a.txt".to_string(),
            SymlinkEntry {
                target: "b.txt".to_string(),
            },
        );
        now.files.insert(
            "b.txt".to_string(),
            FileEntry {
                sha256: sha256_hex(b"b\n"),
                size: 2,
            },
        );
        let changes = diff_manifests(&base, &now);
        let by: BTreeMap<&str, FileOp> = changes.iter().map(|c| (c.path.as_str(), c.op)).collect();
        assert_eq!(by.get("a.txt"), Some(&FileOp::TypeChange));
        assert_eq!(by.get("b.txt"), Some(&FileOp::Add));
        let stats = DiffStats::from_changes(&changes);
        assert_eq!(stats.typechanges(), 1);
        assert_eq!(stats.added, 1);
        assert_eq!(stats.total(), 2);
    }

    #[test]
    fn manifest_cache_rehashes_when_content_or_stamp_changes() {
        let ws = tempfile::tempdir().unwrap();
        let file = ws.path().join("a.txt");
        let cache = ws.path().join(".cache/manifest.json");
        std::fs::write(&file, "aaaa").unwrap();
        let first = Manifest::from_dir_cached(ws.path(), &[], None, &cache).unwrap();
        let sha1 = first.files["a.txt"].sha256.clone();
        assert_eq!(sha1, sha256_hex(b"aaaa"));
        assert!(cache.is_file());

        // Same-size rewrite changes ctime/mtime and must invalidate the cache.
        std::thread::sleep(std::time::Duration::from_millis(2));
        std::fs::write(&file, "bbbb").unwrap();
        let second = Manifest::from_dir_cached(ws.path(), &[], None, &cache).unwrap();
        assert_eq!(second.files["a.txt"].sha256, sha256_hex(b"bbbb"));
        assert_ne!(second.files["a.txt"].sha256, sha1);

        // A cache rooted at another directory is ignored.
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("a.txt"), "cccc").unwrap();
        let third = Manifest::from_dir_cached(other.path(), &[], None, &cache).unwrap();
        assert_eq!(third.files["a.txt"].sha256, sha256_hex(b"cccc"));
    }
}
