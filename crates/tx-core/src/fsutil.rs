//! Filesystem helpers: exclusion rules and workspace walking.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

/// Always-excluded entries, regardless of policy. `.agent-tx/` MUST be
/// excluded from every walk: it lives inside the workspace and would
/// otherwise recurse into its own shadow copies and receipts.
const ALWAYS_EXCLUDED: &[&str] = &[".agent-tx"];

/// Heavy build/dependency directories excluded from manifests and shadow
/// copies even when a policy omits them. Git-tracked files beneath them are
/// still kept: a tracked asset must never disappear from the manifest.
pub const DEFAULT_HEAVY_EXCLUDES: &[&str] = &["node_modules", "target"];

/// Additional implicit defaults for manifests: `.git` is never tracked.
const MANIFEST_DEFAULT_EXCLUDES: &[&str] = &["node_modules", "target", ".git"];

fn has_glob_meta(s: &str) -> bool {
    s.contains(['*', '?', '[', '{'])
}

fn segments(s: &str) -> Vec<String> {
    s.split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(|s| s.to_string())
        .collect()
}

/// Precompiled exclusion matcher. A glob ending in `/**` or a literal path is
/// a directory/segment prefix at any depth; remaining wildcard globs use
/// `globset` semantics. Compiled once per walk rather than per entry.
#[derive(Debug, Clone, Default)]
struct ExcludeSet {
    prefixes: Vec<Vec<String>>,
    globs: Option<globset::GlobSet>,
}

impl ExcludeSet {
    fn new(globs: &[String]) -> Self {
        let mut prefixes = Vec::new();
        let mut builder = globset::GlobSetBuilder::new();
        let mut has_glob = false;
        for glob in globs {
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
                    prefixes.push(segments(prefix));
                    continue;
                }
                if let Ok(g) = globset::Glob::new(pat) {
                    builder.add(g);
                    has_glob = true;
                }
                continue;
            }
            if !has_glob_meta(pat) {
                prefixes.push(segments(pat));
                continue;
            }
            if let Ok(g) = globset::Glob::new(pat) {
                builder.add(g);
                has_glob = true;
            }
        }
        let globs = if has_glob { builder.build().ok() } else { None };
        Self { prefixes, globs }
    }

    fn from_literals(literals: &[&str]) -> Self {
        let owned: Vec<String> = literals.iter().map(|s| (*s).to_string()).collect();
        Self::new(&owned)
    }

    fn matches(&self, rel: &str) -> bool {
        if rel.is_empty() {
            return false;
        }
        let rel_segs: Vec<&str> = rel
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        for prefix in &self.prefixes {
            if prefix.is_empty() || prefix.len() > rel_segs.len() {
                continue;
            }
            if rel_segs
                .windows(prefix.len())
                .any(|w| w.iter().zip(prefix).all(|(a, b)| *a == b.as_str()))
            {
                return true;
            }
        }
        if let Some(globs) = &self.globs {
            if globs.is_match(rel) {
                return true;
            }
        }
        false
    }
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
    if ExcludeSet::from_literals(ALWAYS_EXCLUDED).matches(rel_str) {
        return true;
    }
    ExcludeSet::new(excludes).matches(rel_str)
}

/// Whether a policy glob is just one of the default heavy directory
/// patterns. Those are handled by the implicit defaults (which exempt
/// git-tracked assets); every other policy glob is an explicit exclude that
/// wins even over tracked files.
fn is_heavy_policy_glob(glob: &str) -> bool {
    let pat = glob.trim_start_matches("./");
    let base = pat.strip_suffix("/**").unwrap_or(pat).trim_end_matches('/');
    matches!(base, "target" | "node_modules")
}

/// Git index paths plus all their ancestor directory prefixes. Used to keep
/// tracked assets out of implicit default excludes while pruning untracked
/// heavy trees early.
#[derive(Debug, Clone, Default)]
struct TrackedSet {
    files: BTreeSet<String>,
    prefixes: BTreeSet<String>,
}

impl TrackedSet {
    fn from_paths(paths: Vec<String>) -> Self {
        let mut set = TrackedSet::default();
        for path in paths {
            if path.is_empty() {
                continue;
            }
            set.files.insert(path.clone());
            let mut cur = path.as_str();
            while let Some(idx) = cur.rfind('/') {
                cur = &cur[..idx];
                if cur.is_empty() || !set.prefixes.insert(cur.to_string()) {
                    break;
                }
            }
        }
        set
    }

    /// True when `rel` is tracked or has a tracked descendant.
    fn contains_path_or_descendant(&self, rel: &str) -> bool {
        self.files.contains(rel) || self.prefixes.contains(rel)
    }
}

/// A single filesystem entry discovered by [`collect_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkEntry {
    pub rel: String,
    pub abs: PathBuf,
    pub kind: WalkKind,
}

/// Entry kind tracked by manifests. Symlinks are stored as their raw target
/// (never followed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalkKind {
    File,
    Symlink(String),
}

/// Whether a symlink at workspace-relative `link_rel` pointing at `target`
/// stays lexically inside the workspace. Absolute targets and targets that
/// escape above the workspace root are rejected: such symlinks are never
/// copied, tracked, or committed.
pub fn symlink_stays_within(link_rel: &str, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let mut stack: Vec<std::ffi::OsString> = Vec::new();
    if let Some(parent) = Path::new(link_rel).parent() {
        for comp in parent.components() {
            match comp {
                Component::Normal(c) => stack.push(c.to_os_string()),
                Component::CurDir => {}
                _ => return false,
            }
        }
    }
    for comp in target.components() {
        match comp {
            Component::Normal(c) => stack.push(c.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

fn walk_entries(
    root: &Path,
    excludes: &[String],
    default_excludes: &[&str],
    include_symlinks: bool,
) -> Result<Vec<WalkEntry>> {
    let root = root
        .canonicalize()
        .with_context(|| format!("canonicalizing workspace {}", root.display()))?;

    let always = ExcludeSet::from_literals(ALWAYS_EXCLUDED);
    // Heavy-directory policy globs are delegated to the implicit defaults so
    // tracked assets beneath them are preserved; other policy globs are
    // explicit and win over tracked files.
    let other_globs: Vec<String> = excludes
        .iter()
        .filter(|g| !is_heavy_policy_glob(g))
        .cloned()
        .collect();
    let policy = ExcludeSet::new(&other_globs);
    let defaults = ExcludeSet::from_literals(default_excludes);

    // Only consult git when the workspace actually is a repository boundary.
    let tracked = if has_git_dir(&root) {
        TrackedSet::from_paths(tracked_files(&root))
    } else {
        TrackedSet::default()
    };

    let mut builder = ignore::WalkBuilder::new(&root);
    let root_for_filter = root.clone();
    let always_c = always.clone();
    let policy_c = policy.clone();
    let defaults_c = defaults.clone();
    let tracked_c = tracked.clone();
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
            let rel_str = rel.to_string_lossy();
            let rel_str = rel_str.trim_start_matches("./");
            if rel_str.is_empty() {
                return true;
            }
            if always_c.matches(rel_str) {
                return false;
            }
            let tracked_here = tracked_c.contains_path_or_descendant(rel_str);
            // Explicit (non-heavy) policy excludes always win.
            if policy_c.matches(rel_str) {
                return false;
            }
            // Implicit defaults (node_modules, target, manifest .git) never
            // prune a tracked file or its ancestor directory.
            if defaults_c.matches(rel_str) && !tracked_here {
                return false;
            }
            true
        });

    let mut out: Vec<WalkEntry> = Vec::new();
    for entry in builder.build() {
        let entry = entry?;
        let rel_path = entry
            .path()
            .strip_prefix(&root)
            .context("path escaped workspace root")?;
        let rel = rel_path.to_string_lossy().into_owned();
        if rel.is_empty() {
            continue;
        }
        // Re-check the exclusion rules for the leaf: `filter_entry` may be
        // skipped for root-level entries by the walker implementation.
        let tracked_here = tracked.contains_path_or_descendant(&rel);
        if always.matches(&rel) {
            continue;
        }
        if policy.matches(&rel) {
            continue;
        }
        if defaults.matches(&rel) && !tracked_here {
            continue;
        }

        let md = match std::fs::symlink_metadata(entry.path()) {
            Ok(md) => md,
            Err(_) => continue,
        };
        let file_type = md.file_type();
        if file_type.is_symlink() {
            if !include_symlinks {
                continue;
            }
            let target = match std::fs::read_link(entry.path()) {
                Ok(t) => t,
                Err(_) => continue,
            };
            if !symlink_stays_within(&rel, &target) {
                continue;
            }
            out.push(WalkEntry {
                rel,
                abs: entry.path().to_path_buf(),
                kind: WalkKind::Symlink(target.to_string_lossy().into_owned()),
            });
        } else if file_type.is_file() {
            out.push(WalkEntry {
                rel,
                abs: entry.path().to_path_buf(),
                kind: WalkKind::File,
            });
        }
    }

    // Git never ignores tracked files, even when a `.gitignore` or the user's
    // global excludes file matches them. The ignore walker has no index, so a
    // tracked file (e.g. `CHANGELOG.md` matched by a global ignore) would be
    // silently dropped from the manifest and shadow. Merge index-tracked
    // regular files (and safe internal symlinks) back in, honoring explicit
    // policy excludes except for the implicit heavy defaults.
    if has_git_dir(&root) {
        let mut seen: BTreeMap<String, WalkEntry> =
            out.into_iter().map(|e| (e.rel.clone(), e)).collect();
        for rel in &tracked.files {
            if rel.is_empty() || seen.contains_key(rel) {
                continue;
            }
            if always.matches(rel) {
                continue;
            }
            // Explicit (non-heavy) policy excludes still win over tracked
            // files; tracked assets survive the implicit heavy defaults.
            if policy.matches(rel) {
                continue;
            }
            let abs = root.join(rel);
            match std::fs::symlink_metadata(&abs) {
                Ok(md) if md.file_type().is_file() => {
                    seen.insert(
                        rel.clone(),
                        WalkEntry {
                            rel: rel.clone(),
                            abs,
                            kind: WalkKind::File,
                        },
                    );
                }
                Ok(md) if md.file_type().is_symlink() && include_symlinks => {
                    if let Ok(target) = std::fs::read_link(&abs) {
                        if symlink_stays_within(rel, &target) {
                            seen.insert(
                                rel.clone(),
                                WalkEntry {
                                    rel: rel.clone(),
                                    abs,
                                    kind: WalkKind::Symlink(target.to_string_lossy().into_owned()),
                                },
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        out = seen.into_values().collect();
    }

    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

/// Walk `root` returning regular files and (when included) safe workspace-internal
/// symlinks, honoring git ignore rules, explicit `excludes`, and the implicit
/// heavy-directory defaults.
pub fn collect_entries(root: &Path, excludes: &[String]) -> Result<Vec<WalkEntry>> {
    walk_entries(root, excludes, DEFAULT_HEAVY_EXCLUDES, true)
}

/// Walk `root` for manifest construction. `.git` is never part of a manifest;
/// heavy directories are skipped unless a git-tracked asset lives there.
pub fn collect_manifest_entries(root: &Path, excludes: &[String]) -> Result<Vec<WalkEntry>> {
    walk_entries(root, excludes, MANIFEST_DEFAULT_EXCLUDES, true)
}

/// Walk `root`, respecting git ignore rules (`.gitignore`, `.git/info/exclude`,
/// and the host's global git excludes — the same set `git status` uses),
/// plus `excludes`, returning a sorted list of `(relative_path, absolute_path)`
/// for every included **regular** file. Symlinks (to files or directories) are
/// never followed and never returned, so a shadow copy cannot escape the
/// workspace or duplicate an external target.
pub fn collect_files(root: &Path, excludes: &[String]) -> Result<Vec<(String, PathBuf)>> {
    Ok(collect_entries(root, excludes)?
        .into_iter()
        .filter_map(|e| match e.kind {
            WalkKind::File => Some((e.rel, e.abs)),
            WalkKind::Symlink(_) => None,
        })
        .collect())
}

/// Total logical bytes of regular files and symlinks beneath `path`.
/// Symlinks are not followed. Unreadable entries are ignored.
pub fn dir_size_bytes(path: &Path) -> u64 {
    fn walk(dir: &Path, total: &mut u64) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(md) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if md.file_type().is_dir() {
                walk(&path, total);
            } else {
                *total = total.saturating_add(md.len());
            }
        }
    }
    let mut total = 0;
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_dir() => walk(path, &mut total),
        Ok(md) => total = md.len(),
        Err(_) => {}
    }
    total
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

    #[test]
    fn symlink_safety_is_lexical() {
        assert!(symlink_stays_within("a", Path::new("b.txt")));
        assert!(symlink_stays_within("dir/a", Path::new("../b.txt")));
        assert!(symlink_stays_within("dir/a", Path::new("./sub/../b")));
        assert!(!symlink_stays_within("a", Path::new("../b.txt")));
        assert!(!symlink_stays_within("dir/a", Path::new("../../b.txt")));
        assert!(!symlink_stays_within("a", Path::new("/etc/passwd")));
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

    #[cfg(unix)]
    #[test]
    fn heavy_defaults_skip_untracked_but_keep_tracked_assets() {
        use std::os::unix::fs::symlink;
        use std::process::Command;

        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(ws.path().join("target/debug")).unwrap();
        std::fs::write(ws.path().join("src.txt"), "src").unwrap();
        std::fs::write(ws.path().join("node_modules/pkg/a.js"), "a").unwrap();
        std::fs::write(ws.path().join("target/debug/out"), "out").unwrap();
        symlink("src.txt", ws.path().join("inner-link")).unwrap();
        symlink("../escape", ws.path().join("escape-link")).unwrap();

        let entries = collect_manifest_entries(ws.path(), &[]).unwrap();
        let rels: Vec<&str> = entries.iter().map(|e| e.rel.as_str()).collect();
        assert_eq!(rels, vec!["inner-link", "src.txt"]);
        assert!(matches!(&entries[0].kind, WalkKind::Symlink(t) if t == "src.txt"));

        // Tracked assets inside default-heavy dirs must survive.
        if Command::new("git").arg("--version").output().is_ok() {
            let init = Command::new("git")
                .arg("-C")
                .arg(ws.path())
                .args(["init", "-q"])
                .status();
            if init.map(|s| s.success()).unwrap_or(false) {
                let add = Command::new("git")
                    .arg("-C")
                    .arg(ws.path())
                    .args(["add", "-f", "node_modules/pkg/a.js", "src.txt"])
                    .status();
                assert!(add.map(|s| s.success()).unwrap_or(false));
                let entries = collect_manifest_entries(ws.path(), &[]).unwrap();
                let rels: Vec<&str> = entries.iter().map(|e| e.rel.as_str()).collect();
                assert!(rels.contains(&"node_modules/pkg/a.js"), "{rels:?}");
                assert!(rels.contains(&"src.txt"), "{rels:?}");
                assert!(!rels.contains(&"target/debug/out"), "{rels:?}");
            }
        }
    }
}
