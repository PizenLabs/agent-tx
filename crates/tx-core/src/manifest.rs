//! The workspace manifest: canonical hashes of a directory tree.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::fsutil::collect_files;
use crate::sha256_file;

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Metadata for a single tracked file. Paths are keys of [`Manifest::files`],
/// kept as workspace-relative `/`-separated strings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub sha256: String,
    pub size: u64,
}

/// A snapshot of a workspace: the SHA-256 of every tracked file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub schema_version: u32,
    pub files: BTreeMap<String, FileEntry>,
}

impl Manifest {
    /// Build a manifest of `root`, skipping excluded paths and any file
    /// larger than `max_file_bytes` (when `Some`).
    pub fn from_dir(root: &Path, excludes: &[String], max_file_bytes: Option<u64>) -> Result<Self> {
        let mut files = BTreeMap::new();
        for (rel, abs) in collect_files(root, excludes)? {
            let size = std::fs::metadata(&abs)
                .with_context(|| format!("stat {}", abs.display()))?
                .len();
            if let Some(max) = max_file_bytes {
                if size > max {
                    continue;
                }
            }
            let sha256 = sha256_file(&abs).with_context(|| format!("hash {}", abs.display()))?;
            files.insert(rel, FileEntry { sha256, size });
        }
        Ok(Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            files,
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
}

/// The kind of change detected between two manifests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileOp {
    Add,
    Modify,
    Delete,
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
/// into `now`. Sorted by path.
pub fn diff_manifests(base: &Manifest, now: &Manifest) -> Vec<FileChange> {
    let mut changes = Vec::new();
    for (path, before) in &base.files {
        match now.files.get(path) {
            None => changes.push(FileChange {
                path: path.clone(),
                op: FileOp::Delete,
                sha256_before: Some(before.sha256.clone()),
                sha256_after: None,
            }),
            Some(after) if after.sha256 != before.sha256 => changes.push(FileChange {
                path: path.clone(),
                op: FileOp::Modify,
                sha256_before: Some(before.sha256.clone()),
                sha256_after: Some(after.sha256.clone()),
            }),
            Some(_) => {}
        }
    }
    for (path, after) in &now.files {
        if !base.files.contains_key(path) {
            changes.push(FileChange {
                path: path.clone(),
                op: FileOp::Add,
                sha256_before: None,
                sha256_after: Some(after.sha256.clone()),
            });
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
}

impl DiffStats {
    pub fn from_changes(changes: &[FileChange]) -> Self {
        let mut s = DiffStats::default();
        for c in changes {
            match c.op {
                FileOp::Add => s.added += 1,
                FileOp::Modify => s.modified += 1,
                FileOp::Delete => s.deleted += 1,
            }
        }
        s
    }

    pub fn total(&self) -> usize {
        self.added + self.modified + self.deleted
    }
}
