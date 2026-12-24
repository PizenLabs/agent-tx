//! Filesystem helpers: exclusion rules and workspace walking.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Always-excluded entries, regardless of policy. `.agent-tx/` MUST be
/// excluded from every walk: it lives inside the workspace and would
/// otherwise recurse into its own shadow copies and receipts.
const ALWAYS_EXCLUDED: &[&str] = &[".agent-tx"];

/// Decide whether `rel` (a `/`-separated, workspace-relative path) is
/// excluded by the given globs.
///
/// A glob ending in `/**` is treated as a directory prefix match (excluding
/// the directory itself and everything under it). Other globs are compiled
/// as `globset`-style patterns via the `ignore` crate's matcher.
pub fn is_excluded(rel: &Path, excludes: &[String]) -> bool {
    let rel_str = rel.to_string_lossy();
    let rel_str = rel_str.trim_start_matches("./");
    if rel_str.is_empty() {
        return false;
    }

    for name in ALWAYS_EXCLUDED {
        if rel_str == *name || rel_str.starts_with(&format!("{}/", name)) {
            return true;
        }
    }

    for glob in excludes {
        let pat = glob.trim_start_matches("./");
        if pat.is_empty() {
            continue;
        }
        if let Some(prefix) = pat.strip_suffix("/**") {
            let prefix = prefix.trim_end_matches('/');
            if !prefix.is_empty()
                && (rel_str == prefix || rel_str.starts_with(&format!("{}/", prefix)))
            {
                return true;
            }
            continue;
        }
        // Fall back to a literal substring/prefix check for simple patterns.
        if !pat.contains(['*', '?', '[', '{']) {
            if rel_str == pat || rel_str.starts_with(&format!("{}/", pat)) {
                return true;
            }
            continue;
        }
        // Use the glob matcher from the `ignore` crate for wildcard patterns.
        if let Ok(matcher) = globset::Glob::new(pat).map(|g| g.compile_matcher()) {
            if matcher.is_match(rel_str) {
                return true;
            }
        }
    }
    false
}

/// Walk `root`, respecting `.gitignore` and `excludes`, returning a sorted
/// list of `(relative_path, absolute_path)` for every included regular file.
pub fn collect_files(root: &Path, excludes: &[String]) -> Result<Vec<(String, PathBuf)>> {
    let root = root
        .canonicalize()
        .with_context(|| format!("canonicalizing workspace {}", root.display()))?;
    let excludes_owned: Vec<String> = excludes.to_vec();

    let mut builder = ignore::WalkBuilder::new(&root);
    let root_for_filter = root.clone();
    builder
        .hidden(false) // include dotfiles (subject to .gitignore / excludes)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .ignore(false)
        .follow_links(false)
        .require_git(false)
        .filter_entry(move |entry| {
            let rel = entry
                .path()
                .strip_prefix(&root_for_filter)
                .unwrap_or(entry.path());
            !is_excluded(rel, &excludes_owned)
        });

    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for entry in builder.build() {
        let entry = entry?;
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        if !is_file {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(&root)
            .context("path escaped workspace root")?
            .to_string_lossy()
            .into_owned();
        out.push((rel, entry.path().to_path_buf()));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}
