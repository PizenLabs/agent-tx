#![cfg(unix)]

//! Integration coverage for `tx list`, `tx gc`, symlink/typechange
//! preservation, default excludes, and manifest-cache conflict safety.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_tx");

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run_in(dir: &Path, args: &[&str]) -> Out {
    let out = Command::new(BIN)
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to run tx");
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    }
}

fn begin(dir: &Path, backend: &str, extra: &[&str]) -> String {
    let mut args = vec!["begin", ".", "--backend", backend, "--json"];
    args.extend_from_slice(extra);
    let o = run_in(dir, &args);
    assert_eq!(o.code, 0, "begin failed: {}\n{}", o.stderr, o.stdout);
    let v: Value = serde_json::from_str(&o.stdout).expect("begin json");
    v["tx_id"].as_str().unwrap().to_string()
}

fn tx_dir(dir: &Path, tx_id: &str) -> PathBuf {
    dir.join(".agent-tx").join(tx_id)
}

fn shadow(dir: &Path, tx_id: &str) -> PathBuf {
    tx_dir(dir, tx_id).join("shadow")
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn json(out: &Out) -> Value {
    serde_json::from_str(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid json ({e}): {}\nstderr: {}", out.stdout, out.stderr))
}

fn list(dir: &Path, state: &str) -> Vec<Value> {
    let o = run_in(dir, &["list", "--state", state, "--json"]);
    assert_eq!(o.code, 0, "list failed: {}\n{}", o.stderr, o.stdout);
    let v = json(&o);
    assert_eq!(v["schema_version"], 1);
    v["transactions"].as_array().unwrap().clone()
}

fn by_id(txs: &[Value], id: &str) -> Value {
    txs.iter()
        .find(|t| t["id"] == id)
        .unwrap_or_else(|| panic!("tx {id} missing from {txs:?}"))
        .clone()
}

// ───────────────────────── tx list ─────────────────────────

#[test]
fn list_reports_states_metadata_and_is_stable() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("src/a.txt"), "hello\n");

    let pending1 = begin(
        dir.path(),
        "copy",
        &["--task", "task-a", "--owner", "alice"],
    );
    let o = run_in(
        dir.path(),
        &["exec", &pending1, "--", "sh", "-c", "printf one > new.txt"],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);

    let pending2 = begin(dir.path(), "copy", &["--task", "task-b"]);
    let aborted = begin(dir.path(), "copy", &[]);
    let o = run_in(dir.path(), &["abort", &aborted]);
    assert_eq!(o.code, 0, "abort failed: {}", o.stderr);

    let committed = begin(dir.path(), "copy", &["--owner", "bob"]);
    let o = run_in(
        dir.path(),
        &["exec", &committed, "--", "sh", "-c", "printf c > c.txt"],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);
    let o = run_in(dir.path(), &["commit", &committed]);
    assert_eq!(o.code, 0, "commit failed: {}", o.stderr);

    let all = list(dir.path(), "all");
    assert_eq!(all.len(), 4);
    let ids: Vec<&str> = all.iter().map(|t| t["id"].as_str().unwrap()).collect();
    let mut expected = vec![
        pending1.as_str(),
        pending2.as_str(),
        aborted.as_str(),
        committed.as_str(),
    ];
    expected.sort_by_key(|id| {
        let t = by_id(&all, id);
        (t["created_at"].as_i64().unwrap(), id.to_string())
    });
    assert_eq!(ids, expected);
    // Deterministic ordering across invocations.
    let all2 = list(dir.path(), "all");
    let ids2: Vec<&str> = all2.iter().map(|t| t["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ids2);

    let p1 = by_id(&all, &pending1);
    let keys: Vec<&str> = p1.as_object().unwrap().keys().map(|s| s.as_str()).collect();
    for k in [
        "id",
        "state",
        "backend",
        "created_at",
        "created_at_iso",
        "age_seconds",
        "files_changed",
        "typechanges",
        "disk_bytes",
        "task",
        "owner",
    ] {
        assert!(keys.contains(&k), "missing key {k} in {p1}");
    }
    assert_eq!(p1["state"], "pending");
    assert_eq!(p1["task"], "task-a");
    assert_eq!(p1["owner"], "alice");
    assert_eq!(p1["files_changed"], 1);
    assert_eq!(p1["typechanges"], 0);
    assert!(p1["disk_bytes"].as_u64().unwrap() > 0);
    assert!(p1["created_at_iso"].as_str().unwrap().ends_with('Z'));

    assert_eq!(by_id(&all, &pending2)["state"], "pending");
    assert_eq!(by_id(&all, &pending2)["files_changed"], 0);
    assert_eq!(by_id(&all, &aborted)["state"], "aborted");
    assert_eq!(by_id(&all, &committed)["state"], "committed");
    assert_eq!(by_id(&all, &committed)["files_changed"], 1);
    assert_eq!(by_id(&all, &committed)["owner"], "bob");

    let pending_only = list(dir.path(), "pending");
    assert_eq!(pending_only.len(), 2);
    assert!(pending_only.iter().all(|t| t["state"] == "pending"));
    let committed_only = list(dir.path(), "committed");
    assert_eq!(committed_only.len(), 1);
    assert_eq!(committed_only[0]["id"], committed.as_str());
    let aborted_only = list(dir.path(), "aborted");
    assert_eq!(aborted_only.len(), 1);
    assert_eq!(aborted_only[0]["id"], aborted.as_str());

    // Human output is deterministic and grouped by the same order.
    let h = run_in(dir.path(), &["list"]);
    assert_eq!(h.code, 0);
    for id in [&pending1, &pending2, &aborted, &committed] {
        assert!(h.stdout.contains(id.as_str()), "human output missing {id}");
    }
}

#[test]
fn list_handles_missing_and_corrupt_records_gracefully() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("a.txt"), "a\n");
    let gone = begin(dir.path(), "copy", &[]);
    let corrupt = begin(dir.path(), "copy", &[]);

    // Corrupt a transaction's metadata file.
    write(&tx_dir(dir.path(), &corrupt).join("meta.json"), "{not json");
    // Delete another transaction's directory entirely.
    std::fs::remove_dir_all(tx_dir(dir.path(), &gone)).unwrap();

    let o = run_in(dir.path(), &["list", "--json"]);
    assert_eq!(o.code, 0, "list must not crash: {}", o.stderr);
    let txs = json(&o)["transactions"].as_array().unwrap().clone();
    let gone_entry = by_id(&txs, &gone);
    assert_eq!(gone_entry["disk_bytes"], 0);
    assert!(
        gone_entry["error"]
            .as_str()
            .unwrap_or("")
            .contains("missing"),
        "{gone_entry}"
    );
    let corrupt_entry = by_id(&txs, &corrupt);
    assert!(
        corrupt_entry["error"]
            .as_str()
            .unwrap_or("")
            .contains("parsing transaction metadata"),
        "{corrupt_entry}"
    );

    // Direct commands on a missing record fail with an actionable error.
    let s = run_in(dir.path(), &["status", &gone]);
    assert_eq!(s.code, 1);
    assert!(
        s.stderr.to_lowercase().contains("does not exist"),
        "{}",
        s.stderr
    );
}

// ───────────────────────── tx gc ─────────────────────────

#[test]
fn gc_dry_run_and_reclamation_protect_pending() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("src/a.txt"), "hello\n");

    // Committed transaction: commit removes shadow but leaves the base snapshot.
    let committed = begin(dir.path(), "copy", &[]);
    assert_eq!(
        run_in(
            dir.path(),
            &["exec", &committed, "--", "sh", "-c", "printf c > c.txt"]
        )
        .code,
        0
    );
    let c = run_in(dir.path(), &["commit", &committed]);
    assert_eq!(c.code, 0, "commit failed: {}", c.stderr);
    assert!(tx_dir(dir.path(), &committed).join("base").is_dir());

    // Aborted transaction with a leftover payload dir (simulating interrupted cleanup).
    let aborted = begin(dir.path(), "copy", &[]);
    let a = run_in(dir.path(), &["abort", &aborted]);
    assert_eq!(a.code, 0, "abort failed: {}", a.stderr);
    write(
        &tx_dir(dir.path(), &aborted).join("cache/leftover.bin"),
        &"x".repeat(512),
    );

    // Pending transaction with uncommitted shadow work and a receipt.
    let pending = begin(dir.path(), "copy", &["--task", "keep-me"]);
    let o = run_in(
        dir.path(),
        &["exec", &pending, "--", "sh", "-c", "printf p > p.txt"],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);
    assert!(shadow(dir.path(), &pending).join("p.txt").is_file());

    // Dry-run reports planned bytes without mutating anything.
    let dry = run_in(dir.path(), &["gc", "--dry-run", "--json"]);
    assert_eq!(dry.code, 0, "gc dry-run failed: {}", dry.stderr);
    let dv = json(&dry);
    assert_eq!(dv["dry_run"], true);
    assert!(dv["reclaimed_bytes"].as_u64().unwrap() > 0);
    let dtx = dv["transactions"].as_array().unwrap();
    let dc = dtx.iter().find(|t| t["id"] == committed.as_str()).unwrap();
    assert_eq!(dc["action"], "would_reclaim");
    let da = dtx.iter().find(|t| t["id"] == aborted.as_str()).unwrap();
    assert_eq!(da["action"], "would_reclaim");
    assert!(
        !dtx.iter().any(|t| t["id"] == pending.as_str()),
        "pending transaction must not be selected: {dtx:?}"
    );
    assert!(shadow(dir.path(), &pending).is_dir());
    assert!(tx_dir(dir.path(), &committed).join("base").is_dir());

    // TTL-gated pending still requires explicit opt-in.
    let ttl_dry = run_in(
        dir.path(),
        &["gc", "--dry-run", "--force", "--older-than", "1h", "--json"],
    );
    assert_eq!(ttl_dry.code, 0, "{}", ttl_dry.stderr);
    let ttl_tx = json(&ttl_dry);
    assert!(
        !ttl_tx["transactions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == pending.as_str()),
        "fresh pending must not pass a 1h TTL"
    );
    let needs_ttl = run_in(dir.path(), &["gc", "--pending", "--json"]);
    assert_eq!(needs_ttl.code, 1);
    assert!(
        needs_ttl.stderr.contains("--older-than") || needs_ttl.stderr.contains("--force"),
        "{}",
        needs_ttl.stderr
    );

    // Actual GC reclaims terminal payloads, keeps lightweight audit files,
    // and leaves the pending transaction untouched.
    let before_disk = by_id(&list(dir.path(), "committed"), &committed)["disk_bytes"]
        .as_u64()
        .unwrap();
    let g = run_in(dir.path(), &["gc", "--json"]);
    assert_eq!(g.code, 0, "gc failed: {}", g.stderr);
    let gv = json(&g);
    assert_eq!(gv["dry_run"], false);
    assert!(gv["reclaimed_bytes"].as_u64().unwrap() > 0);
    let gtx = gv["transactions"].as_array().unwrap();
    assert!(gtx
        .iter()
        .any(|t| t["id"] == committed.as_str() && t["action"] == "reclaimed"));
    assert!(gtx
        .iter()
        .any(|t| t["id"] == aborted.as_str() && t["action"] == "reclaimed"));

    assert!(!tx_dir(dir.path(), &committed).join("base").exists());
    assert!(!tx_dir(dir.path(), &aborted).join("cache").exists());
    // Lightweight audit data survives.
    assert!(tx_dir(dir.path(), &committed)
        .join("base_manifest.json")
        .is_file());
    assert!(tx_dir(dir.path(), &committed).join("meta.json").is_file());
    assert!(tx_dir(dir.path(), &committed)
        .join("receipts/001.json")
        .is_file());
    let meta: Value =
        serde_json::from_str(&read(&tx_dir(dir.path(), &committed).join("meta.json"))).unwrap();
    assert!(meta["reclaimed_at"].as_i64().is_some());
    assert_eq!(meta["state"], "committed");

    // Pending untouched and still actionable.
    assert!(shadow(dir.path(), &pending).is_dir());
    assert_eq!(
        by_id(&list(dir.path(), "pending"), &pending)["state"],
        "pending"
    );

    // Committed metadata survives GC.
    let after = by_id(&list(dir.path(), "committed"), &committed);
    assert_eq!(after["state"], "committed");
    assert_eq!(after["files_changed"], 1);
    assert!(after["disk_bytes"].as_u64().unwrap() < before_disk);
    assert!(after["disk_bytes"].as_u64().unwrap() > 0);

    // Force+TTL=0 explicitly reclaims the pending transaction and aborts it.
    let force = run_in(
        dir.path(),
        &["gc", "--force", "--older-than", "0", "--json"],
    );
    assert_eq!(force.code, 0, "forced gc failed: {}", force.stderr);
    let fv = json(&force);
    let ftx = fv["transactions"].as_array().unwrap();
    let fp = ftx.iter().find(|t| t["id"] == pending.as_str()).unwrap();
    assert_eq!(fp["action"], "reclaimed");
    assert_eq!(fp["state"], "aborted");
    assert!(!shadow(dir.path(), &pending).exists());
    assert!(tx_dir(dir.path(), &pending)
        .join("receipts/001.json")
        .is_file());
    let p_after = by_id(&list(dir.path(), "aborted"), &pending);
    assert_eq!(p_after["state"], "aborted");
    assert_eq!(p_after["task"], "keep-me");
    assert_eq!(p_after["files_changed"], 1);
    // A reclaimed pending transaction cannot be committed later.
    let commit = run_in(dir.path(), &["commit", &pending]);
    assert_eq!(commit.code, 1);
    assert!(commit.stderr.contains("not active"), "{}", commit.stderr);
}

// ───────────────────────── symlinks & typechanges ─────────────────────────

#[test]
fn symlinks_and_typechanges_survive_shadow_create_diff_and_commit() {
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("secret.txt"), "outside-secret\n");

    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("src/a.txt"), "hello\n");
    symlink("src/a.txt", dir.path().join("inner")).unwrap();
    symlink(
        outside.path().join("secret.txt"),
        dir.path().join("outside"),
    )
    .unwrap();

    let tx_id = begin(dir.path(), "copy", &[]);
    let sh = shadow(dir.path(), &tx_id);

    // Safe internal symlink is preserved as a link (not dereferenced);
    // escaping/absolute symlink is ignored.
    let inner = std::fs::symlink_metadata(sh.join("inner")).unwrap();
    assert!(
        inner.file_type().is_symlink(),
        "shadow must preserve inner link"
    );
    assert_eq!(
        std::fs::read_link(sh.join("inner")).unwrap(),
        PathBuf::from("src/a.txt")
    );
    assert!(std::fs::symlink_metadata(sh.join("outside")).is_err());
    assert_eq!(read(&sh.join("src/a.txt")), "hello\n");

    let manifest: Value = serde_json::from_str(&read(
        &tx_dir(dir.path(), &tx_id).join("base_manifest.json"),
    ))
    .unwrap();
    assert_eq!(manifest["symlinks"]["inner"]["target"], "src/a.txt");
    assert!(manifest["symlinks"].get("outside").is_none());

    // Replace a regular file with an internal symlink in the shadow.
    let o = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--",
            "sh",
            "-c",
            "rm -f src/a.txt && ln -s other.txt src/a.txt && printf other > src/other.txt",
        ],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);

    let d = run_in(dir.path(), &["diff", &tx_id, "--json"]);
    assert_eq!(d.code, 0, "diff failed: {}", d.stderr);
    let dv = json(&d);
    assert_eq!(dv["added"], 1);
    assert_eq!(dv["modified"], 0);
    assert_eq!(dv["deleted"], 0);
    let changes = dv["changed_files"].as_array().unwrap();
    let tc = changes
        .iter()
        .find(|c| c["path"] == "src/a.txt")
        .expect("typechange missing");
    assert_eq!(tc["op"], "typechange");
    let add = changes
        .iter()
        .find(|c| c["path"] == "src/other.txt")
        .expect("add missing");
    assert_eq!(add["op"], "add");

    let pending = list(dir.path(), "pending");
    let entry = by_id(&pending, &tx_id);
    assert_eq!(
        entry["typechanges"], 1,
        "one file->symlink typechange: {entry}"
    );
    // src/a.txt typechange + src/other.txt add; the pre-existing inner link is unchanged.
    assert_eq!(entry["files_changed"], 2);

    // Checkpoint and rollback preserve symlinks exactly.
    let cp = run_in(dir.path(), &["checkpoint", &tx_id, "--json"]);
    assert_eq!(cp.code, 0, "checkpoint failed: {}", cp.stderr);
    let cp_id = json(&cp)["checkpoint_id"].as_str().unwrap().to_string();
    let rb = run_in(dir.path(), &["rollback", &tx_id, "--to", "base"]);
    assert_eq!(rb.code, 0, "rollback base failed: {}", rb.stderr);
    assert!(std::fs::symlink_metadata(sh.join("src/a.txt"))
        .unwrap()
        .file_type()
        .is_file());
    assert_eq!(read(&sh.join("src/a.txt")), "hello\n");
    assert!(std::fs::symlink_metadata(sh.join("inner"))
        .unwrap()
        .file_type()
        .is_symlink());
    let rbc = run_in(dir.path(), &["rollback", &tx_id, "--to", &cp_id]);
    assert_eq!(rbc.code, 0, "rollback checkpoint failed: {}", rbc.stderr);
    assert!(std::fs::symlink_metadata(sh.join("src/a.txt"))
        .unwrap()
        .file_type()
        .is_symlink());

    // Commit applies the safe typechange to the host.
    let c = run_in(dir.path(), &["commit", &tx_id]);
    assert_eq!(c.code, 0, "commit failed: {}", c.stderr);
    let host_a = std::fs::symlink_metadata(dir.path().join("src/a.txt")).unwrap();
    assert!(host_a.file_type().is_symlink());
    assert_eq!(
        std::fs::read_link(dir.path().join("src/a.txt")).unwrap(),
        PathBuf::from("other.txt")
    );
    assert_eq!(read(&dir.path().join("src/other.txt")), "other");
    assert!(std::fs::symlink_metadata(dir.path().join("inner"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(read(&outside.path().join("secret.txt")), "outside-secret\n");

    let committed = by_id(&list(dir.path(), "committed"), &tx_id);
    assert_eq!(committed["typechanges"], 1);
    assert_eq!(committed["files_changed"], 2);
}

// ───────────────────────── manifest cache safety ─────────────────────────

#[test]
fn commit_conflict_detection_is_safe_with_warm_and_cold_cache() {
    let dir = tempfile::tempdir().unwrap();
    let host_file = dir.path().join("f.txt");
    write(&host_file, "abc1");
    let orig_mtime = std::fs::metadata(&host_file).unwrap().modified().unwrap();

    let tx_id = begin(dir.path(), "copy", &[]);
    let sh = shadow(dir.path(), &tx_id);
    let o = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "sh", "-c", "printf xyz2 > f.txt"],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);

    // Warm the shadow manifest cache (diff + status use it).
    assert_eq!(run_in(dir.path(), &["diff", &tx_id, "--json"]).code, 0);
    assert_eq!(run_in(dir.path(), &["status", &tx_id, "--json"]).code, 0);
    assert!(tx_dir(dir.path(), &tx_id)
        .join("cache/shadow-manifest.json")
        .is_file());

    // Cache invalidation: same size, mtime restored, content changed.
    let sh_mtime = std::fs::metadata(sh.join("f.txt"))
        .unwrap()
        .modified()
        .unwrap();
    std::fs::write(sh.join("f.txt"), "qrs4").unwrap();
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(sh.join("f.txt"))
        .unwrap();
    f.set_times(std::fs::FileTimes::new().set_modified(sh_mtime))
        .unwrap();
    let d = run_in(dir.path(), &["diff", &tx_id, "--json"]);
    assert_eq!(d.code, 0, "diff failed: {}", d.stderr);
    let dv = json(&d);
    assert_eq!(
        dv["modified"], 1,
        "warm cache must rehash changed shadow file: {dv}"
    );
    let sha_after = dv["changed_files"][0]["sha256_after"].as_str().unwrap();
    assert_eq!(sha_after, tx_core::sha256_hex(b"qrs4"));

    // Warm cache + host edit with identical size and restored mtime.
    std::fs::write(&host_file, "def3").unwrap();
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&host_file)
        .unwrap();
    f.set_times(std::fs::FileTimes::new().set_modified(orig_mtime))
        .unwrap();
    assert_eq!(std::fs::metadata(&host_file).unwrap().len(), 4);

    let warm = run_in(dir.path(), &["commit", &tx_id]);
    assert_eq!(
        warm.code, 3,
        "warm cache commit must detect conflict: {}",
        warm.stderr
    );
    assert_eq!(read(&host_file), "def3");

    // Cold cache (removed) must also refuse.
    std::fs::remove_dir_all(tx_dir(dir.path(), &tx_id).join("cache")).unwrap();
    let cold = run_in(dir.path(), &["commit", &tx_id]);
    assert_eq!(
        cold.code, 3,
        "cold cache commit must detect conflict: {}",
        cold.stderr
    );
    assert_eq!(read(&host_file), "def3");

    // Dry-run exposes the conflict deterministically too.
    let dry = run_in(dir.path(), &["commit", &tx_id, "--dry-run", "--json"]);
    assert_eq!(dry.code, 0, "{}", dry.stderr);
    let dryv = json(&dry);
    assert_eq!(dryv["conflicts"][0], "f.txt");
}

// ───────────────────────── default excludes / tracked assets ─────────────────────────

const NO_HEAVY_POLICY: &str = r#"schema_version: 1
workspace:
  max_file_bytes: 10485760
  exclude_globs:
    - ".git/**"
    - ".agent-tx/**"
env:
  scrub_prefixes: []
  allow_keys: ["PATH", "HOME"]
rules:
  tier2_patterns: ["git push"]
  tier1_patterns: []
limits:
  timeout_sec: 30
  max_output_bytes: 1048576
"#;

#[test]
fn default_excludes_skip_heavy_dirs_but_preserve_tracked_assets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("git must run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@t"]);
    git(&["config", "user.name", "t"]);

    write(&root.join("src/a.txt"), "a\n");
    write(&root.join("target/debug/untracked.bin"), "junk");
    write(&root.join("node_modules/pkg/untracked.js"), "junk");
    write(&root.join("target/keep.txt"), "tracked-target\n");
    write(
        &root.join("node_modules/pkg/keep.js"),
        "tracked-node-modules\n",
    );
    git(&[
        "add",
        "-f",
        "src/a.txt",
        "target/keep.txt",
        "node_modules/pkg/keep.js",
    ]);

    let policy_dir = tempfile::tempdir().unwrap();
    let policy = policy_dir.path().join("policy.yaml");
    write(&policy, NO_HEAVY_POLICY);
    let policy_arg = policy.to_string_lossy().to_string();

    let o = run_in(
        root,
        &[
            "begin",
            ".",
            "--backend",
            "copy",
            "--policy",
            &policy_arg,
            "--json",
        ],
    );
    assert_eq!(o.code, 0, "begin failed: {}", o.stderr);
    let tx_id = json(&o)["tx_id"].as_str().unwrap().to_string();
    let sh = shadow(root, &tx_id);

    let manifest: Value =
        serde_json::from_str(&read(&tx_dir(root, &tx_id).join("base_manifest.json"))).unwrap();
    let files: Vec<&String> = manifest["files"].as_object().unwrap().keys().collect();
    assert_eq!(
        files,
        vec!["node_modules/pkg/keep.js", "src/a.txt", "target/keep.txt"],
        "tracked assets survive default excludes; untracked heavy trees do not"
    );
    assert!(sh.join("target/keep.txt").is_file());
    assert!(sh.join("node_modules/pkg/keep.js").is_file());
    assert!(!sh.join("target/debug").exists());
    assert!(!sh.join("node_modules/pkg/untracked.js").exists());
    // .git stays in the shadow boundary but never in the manifest.
    assert!(sh.join(".git").is_dir());
    assert!(manifest["files"].get(".git/config").is_none());

    // Tracked assets still participate in conflict detection.
    let o = run_in(
        root,
        &[
            "exec",
            &tx_id,
            "--",
            "sh",
            "-c",
            "printf 'shadow\\n' > target/keep.txt",
        ],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);
    write(&root.join("target/keep.txt"), "host\n");
    let c = run_in(root, &["commit", &tx_id]);
    assert_eq!(
        c.code, 3,
        "tracked asset conflict must exit 3: {}",
        c.stderr
    );
    assert_eq!(read(&root.join("target/keep.txt")), "host\n");
}
