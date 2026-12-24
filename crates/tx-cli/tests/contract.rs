//! Golden contract tests for `tx`: receipt schema, exit codes, JSON shapes,
//! exclusion/symlink boundaries, SQLite WAL contention and transaction locks.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_tx");

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run_in(dir: &Path, args: &[&str]) -> Out {
    run_in_env(dir, args, &[])
}

fn run_in_env(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Out {
    let mut cmd = Command::new(BIN);
    cmd.args(args).current_dir(dir);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("failed to run tx");
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    }
}

fn begin(dir: &Path, backend: &str) -> String {
    let o = run_in(dir, &["begin", ".", "--backend", backend, "--json"]);
    assert_eq!(o.code, 0, "begin failed: {}\n{}", o.stderr, o.stdout);
    let v: Value = serde_json::from_str(&o.stdout).expect("begin emitted invalid json");
    v["tx_id"].as_str().unwrap().to_string()
}

fn begin_with_policy(dir: &Path, backend: &str, policy: &str) -> String {
    write(&dir.join("policy.yaml"), policy);
    let o = run_in(
        dir,
        &[
            "begin",
            ".",
            "--backend",
            backend,
            "--policy",
            "policy.yaml",
            "--json",
        ],
    );
    assert_eq!(o.code, 0, "begin failed: {}\n{}", o.stderr, o.stdout);
    let v: Value = serde_json::from_str(&o.stdout).expect("begin emitted invalid json");
    v["tx_id"].as_str().unwrap().to_string()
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

fn tx_dir(dir: &Path, tx_id: &str) -> PathBuf {
    dir.join(".agent-tx").join(tx_id)
}

fn shadow(dir: &Path, tx_id: &str) -> PathBuf {
    tx_dir(dir, tx_id).join("shadow")
}

fn temp_workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("src/a.txt"), "hello\n");
    write(&dir.path().join("src/sub/b.txt"), "world\n");
    dir
}

fn sorted_keys(v: &Value) -> Vec<String> {
    let mut keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

fn short_policy(timeout_sec: u64, max_output_bytes: u64) -> String {
    format!(
        r#"schema_version: 1
workspace:
  max_file_bytes: 10485760
  exclude_globs:
    - ".git/**"
    - ".agent-tx/**"
    - "node_modules/**"
    - "target/**"
env:
  scrub_prefixes:
    - "AWS_"
    - "GITHUB_TOKEN"
  allow_keys:
    - "PATH"
    - "HOME"
    - "TMPDIR"
rules:
  tier2_patterns:
    - "git push"
  tier1_patterns: []
limits:
  timeout_sec: {timeout_sec}
  max_output_bytes: {max_output_bytes}
"#
    )
}

// ───────────────────────── receipt schema ─────────────────────────

#[test]
fn receipt_json_schema_is_golden() {
    let dir = temp_workspace();
    let tx_id = begin(dir.path(), "copy");
    let cmd = "printf 'hi\\n' > new.txt";
    let o = run_in(dir.path(), &["exec", &tx_id, "--", "sh", "-c", cmd]);
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);

    let receipt_path = tx_dir(dir.path(), &tx_id).join("receipts/001.json");
    let r: Value = serde_json::from_str(&read(&receipt_path)).unwrap();
    assert_eq!(
        sorted_keys(&r),
        vec![
            "backend",
            "changed_files",
            "command",
            "cwd_rel",
            "decision",
            "duration_ms",
            "exit_code",
            "risk_tier",
            "schema_version",
            "seq",
            "stderr_path",
            "stdout_path",
            "timed_out",
            "truncated",
            "tx_id",
        ]
    );
    assert_eq!(r["schema_version"], 1);
    assert_eq!(r["tx_id"], tx_id.as_str());
    assert_eq!(r["seq"], 1);
    assert_eq!(r["backend"], "copy");
    assert_eq!(r["command"], serde_json::json!(["sh", "-c", cmd]));
    assert_eq!(r["cwd_rel"], ".");
    assert_eq!(r["risk_tier"], "tier0");
    assert_eq!(r["decision"], "allow");
    assert_eq!(r["exit_code"], 0);
    assert_eq!(r["timed_out"], false);
    assert!(r["duration_ms"].is_u64());
    assert_eq!(r["stdout_path"], "receipts/001.stdout.log");
    assert_eq!(r["stderr_path"], "receipts/001.stderr.log");
    assert_eq!(r["truncated"], false);
    assert!(tx_dir(dir.path(), &tx_id)
        .join(r["stdout_path"].as_str().unwrap())
        .is_file());
    assert!(tx_dir(dir.path(), &tx_id)
        .join(r["stderr_path"].as_str().unwrap())
        .is_file());

    let changes = r["changed_files"].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(sorted_keys(&changes[0]), vec!["op", "path", "sha256_after"]);
    assert_eq!(changes[0]["path"], "new.txt");
    assert_eq!(changes[0]["op"], "add");
    assert_eq!(
        changes[0]["sha256_after"],
        tx_core::sha256_hex(b"hi\n").as_str()
    );

    // `tx receipt --json` re-emits the same document.
    let rr = run_in(dir.path(), &["receipt", &tx_id, "--json"]);
    assert_eq!(rr.code, 0, "receipt failed: {}", rr.stderr);
    let from_cmd: Value = serde_json::from_str(&rr.stdout).unwrap();
    assert_eq!(from_cmd, r);

    // A blocked tier-2 attempt still records a full receipt.
    let blocked = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "git", "push", "origin", "main"],
    );
    assert_eq!(blocked.code, 2);
    let r2: Value =
        serde_json::from_str(&read(&tx_dir(dir.path(), &tx_id).join("receipts/002.json"))).unwrap();
    assert_eq!(sorted_keys(&r2), sorted_keys(&r));
    assert_eq!(r2["seq"], 2);
    assert_eq!(r2["risk_tier"], "tier2");
    assert_eq!(r2["decision"], "blocked");
    assert_eq!(r2["exit_code"], 2);
    assert!(r2["changed_files"].as_array().unwrap().is_empty());
    assert!(r2["stdout_path"].is_string());
    assert!(r2["stderr_path"].is_string());
}

// ───────────────────────── exit code contract ─────────────────────────

#[test]
fn exit_codes_zero_through_four_and_child_propagation() {
    let dir = temp_workspace();

    // 1 = runtime error (unknown transaction).
    let e1 = run_in(dir.path(), &["status", "tx-does-not-exist"]);
    assert_eq!(e1.code, 1, "unknown tx must exit 1: {}", e1.stderr);

    let tx_id = begin(dir.path(), "copy");

    // 0 = success / child exit 0.
    let ok = run_in(dir.path(), &["exec", &tx_id, "--", "sh", "-c", "exit 0"]);
    assert_eq!(ok.code, 0, "exec failed: {}", ok.stderr);

    // A child's own non-zero code is propagated unchanged.
    let child = run_in(dir.path(), &["exec", &tx_id, "--", "sh", "-c", "exit 7"]);
    assert_eq!(child.code, 7, "child exit code must propagate");

    // 2 = tier-2 blocked by the policy gate.
    let blocked = run_in(dir.path(), &["exec", &tx_id, "--", "git", "push"]);
    assert_eq!(blocked.code, 2);

    // 3 = commit conflict, host file preserved.
    let cdir = tempdir_with_conflict();
    let ctx_id = begin(cdir.path(), "copy");
    let _ = run_in(
        cdir.path(),
        &[
            "exec",
            &ctx_id,
            "--",
            "sh",
            "-c",
            "echo shadow >> conflict.txt",
        ],
    );
    write(&cdir.path().join("conflict.txt"), "base\nhost\n");
    let conflict = run_in(cdir.path(), &["commit", &ctx_id]);
    assert_eq!(
        conflict.code, 3,
        "conflict must exit 3: {}",
        conflict.stderr
    );
    assert_eq!(read(&cdir.path().join("conflict.txt")), "base\nhost\n");

    // 4 = timeout.
    let tdir = temp_workspace();
    let ttid = begin_with_policy(tdir.path(), "copy", &short_policy(1, 1_048_576));
    let started = Instant::now();
    let to = run_in(tdir.path(), &["exec", &ttid, "--", "sleep", "10"]);
    assert_eq!(to.code, 4, "timeout must exit 4: {}", to.stderr);
    assert!(started.elapsed() < Duration::from_secs(8));
    let r: Value =
        serde_json::from_str(&read(&tx_dir(tdir.path(), &ttid).join("receipts/001.json"))).unwrap();
    assert_eq!(r["timed_out"], true);
    assert_eq!(r["exit_code"], -1);
}

fn tempdir_with_conflict() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("conflict.txt"), "base\n");
    dir
}

// ───────────────────────── status / diff JSON contract ─────────────────────────

#[test]
fn status_and_diff_json_contract() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("mod.txt"), "old\n");
    write(&dir.path().join("del.txt"), "gone\n");
    write(&dir.path().join("keep.txt"), "keep\n");
    let tx_id = begin(dir.path(), "copy");

    let s0 = run_in(dir.path(), &["status", &tx_id, "--json"]);
    assert_eq!(s0.code, 0, "status failed: {}", s0.stderr);
    let s0: Value = serde_json::from_str(&s0.stdout).unwrap();
    assert_eq!(
        sorted_keys(&s0),
        vec![
            "backend",
            "changed_files",
            "commands_executed",
            "status",
            "tx_id"
        ]
    );
    assert_eq!(s0["status"], "active");
    assert_eq!(s0["backend"], "copy");
    assert_eq!(s0["commands_executed"], 0);
    assert_eq!(s0["changed_files"], 0);

    let d0 = run_in(dir.path(), &["diff", &tx_id, "--json"]);
    assert_eq!(d0.code, 0, "diff failed: {}", d0.stderr);
    let d0: Value = serde_json::from_str(&d0.stdout).unwrap();
    assert_eq!(
        sorted_keys(&d0),
        vec!["added", "changed_files", "deleted", "modified", "tx_id"]
    );
    assert_eq!(d0["changed_files"].as_array().unwrap().len(), 0);

    let o = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--",
            "sh",
            "-c",
            "printf new > added.txt; printf changed > mod.txt; rm del.txt",
        ],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);

    let s1 = run_in(dir.path(), &["status", &tx_id, "--json"]);
    let s1: Value = serde_json::from_str(&s1.stdout).unwrap();
    assert_eq!(s1["commands_executed"], 1);
    assert_eq!(s1["changed_files"], 3);

    let d1 = run_in(dir.path(), &["diff", &tx_id, "--json"]);
    let d1: Value = serde_json::from_str(&d1.stdout).unwrap();
    assert_eq!(d1["added"], 1);
    assert_eq!(d1["modified"], 1);
    assert_eq!(d1["deleted"], 1);
    let changes = d1["changed_files"].as_array().unwrap();
    assert_eq!(changes.len(), 3);
    let by_path: std::collections::HashMap<String, &Value> = changes
        .iter()
        .map(|c| (c["path"].as_str().unwrap().to_string(), c))
        .collect();
    assert_eq!(by_path["added.txt"]["op"], "add");
    assert_eq!(
        sorted_keys(by_path["added.txt"]),
        vec!["op", "path", "sha256_after"]
    );
    assert_eq!(by_path["mod.txt"]["op"], "modify");
    assert_eq!(
        sorted_keys(by_path["mod.txt"]),
        vec!["op", "path", "sha256_after", "sha256_before"]
    );
    assert_eq!(by_path["del.txt"]["op"], "delete");
    assert_eq!(
        sorted_keys(by_path["del.txt"]),
        vec!["op", "path", "sha256_before"]
    );

    let stat = run_in(dir.path(), &["diff", &tx_id, "--stat"]);
    assert_eq!(stat.code, 0);
    assert!(stat.stdout.contains("3 files changed"), "{}", stat.stdout);
}

// ───────────────────────── exclusions / symlinks / max size ─────────────────────────

const BOUNDARY_POLICY: &str = r#"schema_version: 1
workspace:
  max_file_bytes: 32
  exclude_globs:
    - ".git/**"
    - ".agent-tx/**"
    - "node_modules/**"
    - "target/**"
env:
  scrub_prefixes:
    - "AWS_"
  allow_keys:
    - "PATH"
    - "HOME"
rules:
  tier2_patterns:
    - "git push"
  tier1_patterns: []
limits:
  timeout_sec: 30
  max_output_bytes: 1048576
"#;

#[cfg(unix)]
#[test]
fn nested_excludes_symlinks_and_max_file_bytes_are_safe() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("secret.txt"), "outside-secret\n");

    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("src/a.txt"), "a\n");
    write(&dir.path().join("exact.txt"), &"x".repeat(32));
    write(&dir.path().join("big.txt"), &"x".repeat(33));
    write(&dir.path().join("nested/big.bin"), &"y".repeat(64));
    write(&dir.path().join("node_modules/root.js"), "x");
    write(&dir.path().join("src/node_modules/pkg/nested.js"), "x");
    write(&dir.path().join("target/debug/out.bin"), "x");
    write(&dir.path().join(".git/config"), "[core]");
    symlink(
        outside.path().join("secret.txt"),
        dir.path().join("link_file"),
    )
    .unwrap();
    symlink(outside.path(), dir.path().join("link_dir")).unwrap();

    let tx_id = begin_with_policy(dir.path(), "copy", BOUNDARY_POLICY);
    let sh = shadow(dir.path(), &tx_id);

    // Regular files within the exclude globs and size limit were copied;
    // excluded trees and symlinks were not. `.git` is a deliberate exception:
    // the shadow carries its own copy so git commands cannot walk up into the
    // source repository, while the manifest still excludes it from tracking.
    // Files above max_file_bytes may exist in the shadow (backends do not
    // promise to prune them) but are never tracked, hashed, diffed or
    // committed.
    assert!(sh.join("src/a.txt").is_file());
    assert!(sh.join("exact.txt").is_file());
    assert!(
        sh.join(".git/config").is_file(),
        "shadow must carry its own .git"
    );
    for absent in [
        "node_modules",
        "src/node_modules",
        "target",
        "link_file",
        "link_dir",
    ] {
        assert!(
            !sh.join(absent).exists(),
            "shadow must not contain {absent}"
        );
    }
    let manifest: Value = serde_json::from_str(&read(
        &tx_dir(dir.path(), &tx_id).join("base_manifest.json"),
    ))
    .unwrap();
    let files: Vec<&String> = manifest["files"].as_object().unwrap().keys().collect();
    assert_eq!(files, vec!["exact.txt", "src/a.txt"]);

    // Mutating/excluding paths in the shadow must not leak into diff/commit.
    let o = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--",
            "sh",
            "-c",
            "echo mutated >> src/a.txt; mkdir -p node_modules/evil target/evil; \
             echo x > node_modules/evil/index.js; echo x > target/evil/out; \
             ln -s /etc/hosts escape.txt",
        ],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);
    let d = run_in(dir.path(), &["diff", &tx_id, "--json"]);
    let d: Value = serde_json::from_str(&d.stdout).unwrap();
    let paths: Vec<&str> = d["changed_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["src/a.txt"]);

    let c = run_in(dir.path(), &["commit", &tx_id]);
    assert_eq!(c.code, 0, "commit failed: {}", c.stderr);
    assert_eq!(read(&dir.path().join("src/a.txt")), "a\nmutated\n");
    // Pre-existing excluded trees are untouched; shadow-side excluded dirs are
    // not created on the host.
    assert_eq!(read(&dir.path().join("node_modules/root.js")), "x");
    assert_eq!(
        read(&dir.path().join("src/node_modules/pkg/nested.js")),
        "x"
    );
    assert_eq!(read(&dir.path().join("target/debug/out.bin")), "x");
    assert!(!dir.path().join("node_modules/evil").exists());
    assert!(!dir.path().join("target/evil").exists());
    assert!(!dir.path().join("escape.txt").exists());
    assert_eq!(read(&outside.path().join("secret.txt")), "outside-secret\n");
    assert!(std::fs::symlink_metadata(dir.path().join("link_file"))
        .unwrap()
        .file_type()
        .is_symlink());
}

#[cfg(unix)]
#[test]
fn commit_refuses_to_write_through_host_symlinks() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("victim.txt"), "outside-safe\n");
    write(&outside.path().join("dir/keep.txt"), "keep\n");

    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("a.txt"), "a\n");
    symlink(outside.path().join("victim.txt"), dir.path().join("escape")).unwrap();
    symlink(outside.path().join("dir"), dir.path().join("escape_dir")).unwrap();

    let tx_id = begin(dir.path(), "copy");
    let o = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--",
            "sh",
            "-c",
            "printf pwn > escape; mkdir -p escape_dir; printf pwn > escape_dir/pwn.txt",
        ],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);

    let c = run_in(dir.path(), &["commit", &tx_id]);
    assert_eq!(c.code, 1, "symlink escape commit must fail: {}", c.stdout);
    assert!(
        c.stderr.contains("symlink") || c.stdout.contains("symlink"),
        "error should name symlink: {} {}",
        c.stderr,
        c.stdout
    );
    assert_eq!(read(&outside.path().join("victim.txt")), "outside-safe\n");
    assert!(!outside.path().join("dir/pwn.txt").exists());
    assert_eq!(read(&dir.path().join("a.txt")), "a\n");
    assert!(std::fs::symlink_metadata(dir.path().join("escape"))
        .unwrap()
        .file_type()
        .is_symlink());
}

// ───────────────────────── SQLite WAL contention ─────────────────────────

#[test]
fn concurrent_begin_and_exec_do_not_hit_sqlite_busy() {
    let dir = temp_workspace();
    let root = dir.path().to_path_buf();
    let n = 8;

    let tx_ids: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..n)
            .map(|_| {
                let root = root.clone();
                scope.spawn(move || {
                    let o = run_in(&root, &["begin", ".", "--backend", "copy", "--json"]);
                    assert_eq!(o.code, 0, "concurrent begin failed: {}", o.stderr);
                    let v: Value = serde_json::from_str(&o.stdout).unwrap();
                    v["tx_id"].as_str().unwrap().to_string()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let mut unique = tx_ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), n, "tx ids must be unique");

    // Concurrent execs on distinct transactions contend on the shared SQLite
    // index while each holds its own transaction lock.
    std::thread::scope(|scope| {
        for tx in &tx_ids {
            let root = root.clone();
            let tx = tx.clone();
            scope.spawn(move || {
                let o = run_in(
                    &root,
                    &["exec", &tx, "--", "sh", "-c", "echo x >> src/a.txt"],
                );
                assert_eq!(o.code, 0, "concurrent exec failed: {}", o.stderr);
            });
        }
    });

    for tx in &tx_ids {
        let s = run_in(dir.path(), &["status", tx, "--json"]);
        assert_eq!(s.code, 0, "status failed: {}", s.stderr);
        let v: Value = serde_json::from_str(&s.stdout).unwrap();
        assert_eq!(v["commands_executed"], 1, "receipt index lost an entry");
    }
}

// ───────────────────────── transaction lock ─────────────────────────

#[test]
fn active_transaction_lock_blocks_concurrent_mutators() {
    let dir = temp_workspace();
    let tx_id = begin(dir.path(), "copy");

    let mut child = Command::new(BIN)
        .args(["exec", &tx_id, "--", "sh", "-c", "touch started; sleep 2"])
        .current_dir(dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let flag = shadow(dir.path(), &tx_id).join("started");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !flag.exists() {
        assert!(
            Instant::now() < deadline,
            "exec never started (child exited?)"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // While the exec holds the lock, a second mutating command must fail.
    let blocked = run_in(dir.path(), &["checkpoint", &tx_id, "--json"]);
    assert_eq!(blocked.code, 1, "locked tx must fail: {}", blocked.stdout);
    assert!(
        blocked.stderr.contains("locked"),
        "expected lock error, got: {}",
        blocked.stderr
    );

    let status = child.wait().unwrap();
    assert!(status.success(), "first exec failed");

    // Lock released: the same command now succeeds.
    let ok = run_in(dir.path(), &["checkpoint", &tx_id, "--json"]);
    assert_eq!(ok.code, 0, "checkpoint after unlock failed: {}", ok.stderr);
}

// ───────────────────────── approval token contract ─────────────────────────

#[test]
fn approve_token_is_canonical_and_legacy_token_is_rejected() {
    let dir = temp_workspace();
    let tx_id = begin(dir.path(), "copy");
    let cmd: Vec<String> = ["git", "push", "origin", "main"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    // The old naive token must be rejected.
    let legacy = tx_core::sha256_hex(format!("{tx_id}git push origin main").as_bytes());
    let o_legacy = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--approve",
            &legacy,
            "--",
            "git",
            "push",
            "origin",
            "main",
        ],
    );
    assert_eq!(o_legacy.code, 2, "legacy token must be blocked");

    // A canonical token for a different cwd_rel must be rejected.
    let wrong_cwd = tx_policy::approve_token(&tx_id, "src", &cmd);
    let o_cwd = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--approve",
            &wrong_cwd,
            "--",
            "git",
            "push",
            "origin",
            "main",
        ],
    );
    assert_eq!(o_cwd.code, 2, "wrong cwd_rel token must be blocked");

    // Blocked output advertises the canonical token.
    let canonical = tx_policy::approve_token(&tx_id, ".", &cmd);
    let o_block = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "git", "push", "origin", "main"],
    );
    assert_eq!(o_block.code, 2);
    assert!(
        o_block.stderr.contains(&canonical),
        "blocked hint missing canonical token: {}",
        o_block.stderr
    );

    // The canonical token escalates instead of blocking.
    let o_ok = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--approve",
            &canonical,
            "--",
            "git",
            "push",
            "origin",
            "main",
        ],
    );
    assert_ne!(o_ok.code, 2, "canonical token must not be blocked");
    let latest = dir
        .path()
        .join(".agent-tx")
        .join(&tx_id)
        .join("receipts/004.json");
    let r: Value = serde_json::from_str(&read(&latest)).unwrap();
    assert_eq!(r["decision"], "escalate");
    assert_eq!(r["risk_tier"], "tier2");
}

// ───────────────────────── commit atomicity ─────────────────────────

#[cfg(unix)]
#[test]
fn commit_permission_error_leaves_host_untouched() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() } == 0 {
        return; // root bypasses directory write permissions
    }

    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("a.txt"), "a\n");
    write(&dir.path().join("d.txt"), "d\n");
    write(&dir.path().join("locked/b.txt"), "b\n");
    let tx_id = begin(dir.path(), "copy");

    let o = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--",
            "sh",
            "-c",
            "printf A > a.txt; rm d.txt; printf B > locked/b.txt",
        ],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);

    let locked = dir.path().join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let c = run_in(dir.path(), &["commit", &tx_id, "--json"]);
    let code = c.code;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(
        code, 1,
        "permission error must fail: {} {}",
        c.stderr, c.stdout
    );
    // No partial state: neither the writable file nor the delete was applied.
    assert_eq!(read(&dir.path().join("a.txt")), "a\n");
    assert_eq!(read(&dir.path().join("d.txt")), "d\n");
    assert_eq!(read(&dir.path().join("locked/b.txt")), "b\n");

    // After fixing permissions the same commit applies cleanly.
    let c2 = run_in(dir.path(), &["commit", &tx_id]);
    assert_eq!(c2.code, 0, "commit failed: {}", c2.stderr);
    assert_eq!(read(&dir.path().join("a.txt")), "A");
    assert!(!dir.path().join("d.txt").exists());
    assert_eq!(read(&dir.path().join("locked/b.txt")), "B");
}

// ───────────────────────── supervisor hardening ─────────────────────────

#[test]
fn noisy_output_is_drained_capped_and_never_deadlocks() {
    let dir = temp_workspace();
    let tx_id = begin_with_policy(dir.path(), "copy", &short_policy(3, 1024));

    let started = Instant::now();
    let o = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--",
            "sh",
            "-c",
            "yes x | head -c 2000000; yes e | head -c 5000 >&2",
        ],
    );
    assert_eq!(o.code, 0, "noisy exec failed: {}", o.stderr);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "noisy output must complete before the timeout, took {:?}",
        started.elapsed()
    );

    let base = tx_dir(dir.path(), &tx_id);
    let r: Value = serde_json::from_str(&read(&base.join("receipts/001.json"))).unwrap();
    assert_eq!(r["exit_code"], 0);
    assert_eq!(r["timed_out"], false);
    assert_eq!(r["truncated"], true);
    assert_eq!(
        std::fs::metadata(base.join("receipts/001.stdout.log"))
            .unwrap()
            .len(),
        1024
    );
    assert_eq!(
        std::fs::metadata(base.join("receipts/001.stderr.log"))
            .unwrap()
            .len(),
        1024
    );

    // Continuous noise against a short timeout exits 4 promptly (drain keeps
    // the child from blocking on a full pipe).
    let tdir = temp_workspace();
    let ttid = begin_with_policy(tdir.path(), "copy", &short_policy(1, 512));
    let started = Instant::now();
    let to = run_in(tdir.path(), &["exec", &ttid, "--", "sh", "-c", "yes x"]);
    assert_eq!(to.code, 4, "noisy timeout must exit 4: {}", to.stderr);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "noisy timeout hung: {:?}",
        started.elapsed()
    );
    let tr: Value =
        serde_json::from_str(&read(&tx_dir(tdir.path(), &ttid).join("receipts/001.json"))).unwrap();
    assert_eq!(tr["timed_out"], true);
    assert_eq!(tr["truncated"], true);
}

#[cfg(unix)]
#[test]
fn timeout_kills_process_group_grandchildren() {
    let dir = temp_workspace();
    let tx_id = begin_with_policy(dir.path(), "copy", &short_policy(1, 1_048_576));

    let started = Instant::now();
    let o = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--",
            "sh",
            "-c",
            "sleep 30 & echo $! > orphan.pid; wait",
        ],
    );
    assert_eq!(o.code, 4, "timeout must exit 4: {}", o.stderr);
    assert!(started.elapsed() < Duration::from_secs(6));

    let pid_file = shadow(dir.path(), &tx_id).join("orphan.pid");
    let pid: i32 = read(&pid_file).trim().parse().expect("grandchild pid");
    assert!(pid > 1);

    // The grandchild must be gone (killed by killpg), not merely the shell.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        if !alive {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "grandchild {pid} survived timeout cleanup"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
