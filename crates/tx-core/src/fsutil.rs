//! Filesystem helpers: exclusion rules and workspace walking.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Always-excluded entries, regardless of policy. `.agent-tx/` MUST be
/// excluded from every walk: it lives inside the workspace and would
/// otherwise recurse into its own shadow copies and receipts.
const ALWAYS_EXCLUDED: &[&str] = &[".agent-tx"];

/// Whether `rel` (a `/`-separated, workspace-relative path) contains the
/// literal path `prefix` as a contiguous run of path segments. This matches
/// both the workspace root (`prefix/...`) and nested occurrences
/// (`a/prefix/...`), which is what directory globs such as `node_modules/**`
/// or `target/**` mean in a workspace (Go/Rust/JS projects nest them).
fn has_segment_prefix(rel: &str, prefix: &str) -> bool {
    let p: Vec<&str> = prefix
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if p.is_empty() {
        return true;
    }
    let r: Vec<&str> = rel
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if p.len() > r.len() {
        return false;
    }
    r.windows(p.len()).any(|w| w == p.as_slice())
}

fn has_glob_meta(s: &str) -> bool {
    s.contains(['*', '?', '[', '{'])
}

/// Decide whether `rel` (a `/`-separated, workspace-relative path) is
/// excluded by the given globs.
///
/// A glob ending in `/**` is treated as a directory exclusion: the prefix
/// (e.g. `.git`, `node_modules`, `target`) matches at any depth on a path
/// component boundary, excluding the directory itself and everything under
/// it. Literal globs without wildcards are handled the same way. Remaining
/// wildcard globs are compiled with `globset`.
pub fn is_excluded(rel: &Path, excludes: &[String]) -> bool {
    let rel_str = rel.to_string_lossy();
    let rel_str = rel_str.trim_start_matches("./");
    if rel_str.is_empty() {
        return false;
    }

    for name in ALWAYS_EXCLUDED {
        if has_segment_prefix(rel_str, name) {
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
            if prefix.is_empty() {
                continue;
            }
            if !has_glob_meta(prefix) {
                if has_segment_prefix(rel_str, prefix) {
                    return true;
                }
                continue;
            }
            if let Ok(matcher) = globset::Glob::new(pat).map(|g| g.compile_matcher()) {
                if matcher.is_match(rel_str) {
                    return true;
                }
            }
            continue;
        }
        if !has_glob_meta(pat) {
            if has_segment_prefix(rel_str, pat) {
                return true;
            }
            continue;
        }
        if let Ok(matcher) = globset::Glob::new(pat).map(|g| g.compile_matcher()) {
            if matcher.is_match(rel_str) {
                return true;
            }
        }
    }
    false
}

/// Walk `root`, respecting git ignore rules (`.gitignore`, `.git/info/exclude`,
/// and the host's global git excludes — the same set `git status` uses),
/// plus `excludes`, returning a sorted list of `(relative_path, absolute_path)`
/// for every included **regular** file. Symlinks (to files or directories) are
/// never followed and never returned, so a shadow copy cannot escape the
/// workspace or duplicate an external target.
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
        // Match `git status`: a globally ignored file would otherwise appear
        // in the base manifest but be absent from a `git worktree` shadow,
        // turning into a spurious delete at commit time.
        .git_global(true)
        .git_exclude(true)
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

    // Git never ignores tracked files, even when a `.gitignore` or the user's
    // global excludes file matches them. The ignore walker has no index, so a
    // tracked file (e.g. `CHANGELOG.md` matched by a global ignore) would be
    // silently dropped from the manifest and shadow. Merge index-tracked
    // regular files back in, still honoring explicit policy excludes.
    if has_git_dir(&root) {
        let mut seen: std::collections::BTreeMap<String, PathBuf> = out.into_iter().collect();
        for rel in tracked_files(&root) {
            if rel.is_empty() || seen.contains_key(&rel) {
                continue;
            }
            if is_excluded(Path::new(&rel), excludes) {
                continue;
            }
            let abs = root.join(&rel);
            match std::fs::symlink_metadata(&abs) {
                Ok(md) if md.file_type().is_file() => {
                    seen.insert(rel, abs);
                }
                _ => {}
            }
        }
        out = seen.into_iter().collect();
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn has_git_dir(root: &Path) -> bool {
    let dot_git = root.join(".git");
    dot_git.is_dir() || dot_git.is_file()
}

/// Paths tracked in the repository index at `root`, NUL-separated so spaces
/// and newlines survive. Returns empty when git is unavailable or root is not
/// a repository.
fn tracked_files(root: &Path) -> Vec<String> {
    let out = match std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => return Vec::new(),
    };
    out.stdout
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn globs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn directory_globs_match_root_and_nested_segments() {
        let ex = globs(&[".git/**", ".agent-tx/**", "node_modules/**", "target/**"]);
        for path in [
            ".git/config",
            "sub/.git/config",
            "node_modules/pkg/index.js",
            "web/node_modules/pkg/index.js",
            "target/debug/bin",
            "crates/foo/target/debug/bin",
            ".agent-tx/state.db",
            "nested/.agent-tx/tx-1/lock",
        ] {
            assert!(is_excluded(Path::new(path), &ex), "{path} should exclude");
        }
        for path in [
            "src/a.txt",
            "src/target.rs",   // segment prefix, not substring
            "targets/out.bin", // segment boundary
            "my_node_modules/a.js",
            "docs/.github/workflows.yml",
        ] {
            assert!(
                !is_excluded(Path::new(path), &ex),
                "{path} should not exclude"
            );
        }
    }

    #[test]
    fn literal_globs_exclude_directory_and_contents() {
        let ex = globs(&[".git", "node_modules"]);
        assert!(is_excluded(Path::new(".git/HEAD"), &ex));
        assert!(is_excluded(Path::new("a/.git/HEAD"), &ex));
        assert!(is_excluded(Path::new("a/node_modules/x/y.js"), &ex));
        assert!(!is_excluded(Path::new("src/node_modules_helper.rs"), &ex));
    }

    #[test]
    fn wildcard_globs_still_use_globset() {
        let ex = globs(&["*.log", "build/**/generated.txt"]);
        assert!(is_excluded(Path::new("a.log"), &ex));
        assert!(is_excluded(Path::new("build/x/generated.txt"), &ex));
        assert!(!is_excluded(Path::new("src/main.rs"), &ex));
    }

    #[cfg(unix)]
    #[test]
    fn tracked_files_are_not_excluded_by_gitignore() {
        use std::process::Command;

        let ws = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(ws.path())
                .args(args)
                .output()
        };
        let init = match git(&["init", "-q"]) {
            Ok(out) => out,
            Err(_) => return,
        };
        assert!(init.status.success(), "git init failed");

        std::fs::write(ws.path().join(".gitignore"), "tracked.txt\nignored.txt\n").unwrap();
        std::fs::write(ws.path().join("tracked.txt"), "tracked\n").unwrap();
        std::fs::write(ws.path().join("ignored.txt"), "ignored\n").unwrap();
        std::fs::write(ws.path().join("normal.txt"), "normal\n").unwrap();
        let add = git(&["add", "-f", ".gitignore", "tracked.txt", "normal.txt"]);
        assert!(
            add.map(|o| o.status.success()).unwrap_or(false),
            "git add failed"
        );

        let files: Vec<String> = collect_files(ws.path(), &[])
            .unwrap()
            .into_iter()
            .map(|(rel, _)| rel)
            .collect();
        assert!(files.contains(&"tracked.txt".to_string()), "{files:?}");
        assert!(files.contains(&"normal.txt".to_string()), "{files:?}");
        assert!(!files.contains(&"ignored.txt".to_string()), "{files:?}");
    }

    #[cfg(unix)]
    #[test]
    fn collect_files_skips_symlinks_and_nested_excluded_dirs() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "outside\n").unwrap();

        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("src/node_modules/pkg")).unwrap();
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();
        std::fs::write(ws.path().join("src/a.txt"), "a").unwrap();
        std::fs::write(ws.path().join("src/node_modules/pkg/x.js"), "x").unwrap();
        std::fs::write(ws.path().join(".git/config"), "cfg").unwrap();
        symlink(
            outside.path().join("secret.txt"),
            ws.path().join("src/link.txt"),
        )
        .unwrap();
        symlink(outside.path(), ws.path().join("src/linkdir")).unwrap();

        let ex = globs(&[".git/**", "node_modules/**"]);
        let files: Vec<String> = collect_files(ws.path(), &ex)
            .unwrap()
            .into_iter()
            .map(|(rel, _)| rel)
            .collect();
        assert_eq!(files, vec!["src/a.txt".to_string()]);
    }
}
