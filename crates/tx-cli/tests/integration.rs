//! End-to-end integration tests driving the built `tx` binary.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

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

fn shadow(dir: &Path, tx_id: &str) -> PathBuf {
    dir.join(".agent-tx").join(tx_id).join("shadow")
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

fn temp_workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("src/a.txt"), "hello\n");
    write(&dir.path().join("src/sub/b.txt"), "world\n");
    dir
}

// ───────────────────────── Phase 1 gate ─────────────────────────

#[test]
fn copy_backend_isolates_writes_and_deletes() {
    let dir = temp_workspace();
    let tx_id = begin(dir.path(), "copy");
    let sh = shadow(dir.path(), &tx_id);

    // Mutate the shadow: modify a file, delete another.
    write(&sh.join("src/a.txt"), "modified-in-shadow\n");
    std::fs::remove_file(sh.join("src/sub/b.txt")).unwrap();

    // The original workspace must be untouched.
    assert_eq!(read(&dir.path().join("src/a.txt")), "hello\n");
    assert_eq!(read(&dir.path().join("src/sub/b.txt")), "world\n");
}

#[test]
fn auto_backend_begins_and_isolates() {
    let dir = temp_workspace();
    let o = run_in(dir.path(), &["begin", ".", "--backend", "auto", "--json"]);
    assert_eq!(o.code, 0, "auto begin failed: {}", o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    let tx_id = v["tx_id"].as_str().unwrap();
    assert!(v["backend"].as_str().unwrap() != "");

    let sh = shadow(dir.path(), tx_id);
    write(&sh.join("src/a.txt"), "changed\n");
    assert_eq!(read(&dir.path().join("src/a.txt")), "hello\n");
}

// ───────────────────────── Phase 2 gate ─────────────────────────

#[test]
fn timeout_kills_child_and_exits_4() {
    let dir = temp_workspace();
    let policy = dir.path().join("policy.yaml");
    write(
        &policy,
        "schema_version: 1\nworkspace:\n  max_file_bytes: 10485760\n  exclude_globs: [\".git/**\", \".agent-tx/**\"]\nenv:\n  scrub_prefixes: []\n  allow_keys: [\"PATH\", \"HOME\"]\nrules:\n  tier2_patterns: [\"git push\"]\n  tier1_patterns: []\nlimits:\n  timeout_sec: 1\n  max_output_bytes: 1048576\n",
    );
    let o0 = run_in(
        dir.path(),
        &[
            "begin",
            ".",
            "--backend",
            "copy",
            "--policy",
            "policy.yaml",
            "--json",
        ],
    );
    assert_eq!(o0.code, 0, "begin failed: {}", o0.stderr);
    let tx_id: Value = serde_json::from_str(&o0.stdout).unwrap();

    let started = Instant::now();
    let o = run_in(
        dir.path(),
        &[
            "exec",
            tx_id["tx_id"].as_str().unwrap(),
            "--",
            "sh",
            "-c",
            "echo started; sleep 30",
        ],
    );
    let elapsed = started.elapsed();

    assert_eq!(
        o.code, 4,
        "expected exit 4 on timeout, got {} ({})",
        o.code, o.stderr
    );
    assert!(
        elapsed.as_secs() < 15,
        "timeout did not kill the child quickly ({elapsed:?})"
    );

    // The receipt must record the timeout.
    let receipt_path = dir
        .path()
        .join(".agent-tx")
        .join(tx_id["tx_id"].as_str().unwrap())
        .join("receipts/001.json");
    let r: Value = serde_json::from_str(&read(&receipt_path)).unwrap();
    assert_eq!(r["timed_out"], Value::Bool(true));
    assert_eq!(r["exit_code"], -1);
}

#[test]
fn secrets_are_scrubbed_and_allow_keys_survive() {
    let dir = temp_workspace();
    let tx_id = begin(dir.path(), "copy");

    // A scrubbed prefix must not reach the child.
    let o = run_in_env(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--",
            "sh",
            "-c",
            "printf '%s' \"$AWS_SECRET_ACCESS_KEY\"",
        ],
        &[("AWS_SECRET_ACCESS_KEY", "supersecret")],
    );
    assert_eq!(o.code, 0, "exec failed: {}", o.stderr);
    let stdout_log = dir
        .path()
        .join(".agent-tx")
        .join(&tx_id)
        .join("receipts/001.stdout.log");
    assert!(
        !read(&stdout_log).contains("supersecret"),
        "secret leaked into child stdout"
    );

    // An allow-listed key (PATH) must survive.
    let o2 = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "sh", "-c", "echo \"$PATH\""],
    );
    assert_eq!(o2.code, 0, "exec failed: {}", o2.stderr);
    let stdout_log2 = dir
        .path()
        .join(".agent-tx")
        .join(&tx_id)
        .join("receipts/002.stdout.log");
    assert!(read(&stdout_log2).trim().contains('/'), "PATH was scrubbed");
}

// ───────────────────────── Phase 3 gate ─────────────────────────

#[test]
fn tier2_blocked_without_token_and_escalates_with_token() {
    let dir = temp_workspace();
    let tx_id = begin(dir.path(), "copy");

    // Without approval: blocked, exit 2, nothing executed.
    let o = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "git", "push", "origin", "main"],
    );
    assert_eq!(o.code, 2, "expected exit 2 (policy block), got {}", o.code);
    let receipt = dir
        .path()
        .join(".agent-tx")
        .join(&tx_id)
        .join("receipts/001.json");
    let r: Value = serde_json::from_str(&read(&receipt)).unwrap();
    assert_eq!(r["decision"], "blocked");
    assert_eq!(r["risk_tier"], "tier2");

    // With a valid token: escalated (attempted execution, so not exit 2).
    let cmd: Vec<String> = ["git", "push", "origin", "main"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let token = tx_policy::approve_token(&tx_id, ".", &cmd);
    let o2 = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--approve",
            &token,
            "--",
            "git",
            "push",
            "origin",
            "main",
        ],
    );
    assert_ne!(o2.code, 2, "valid approve token must not be blocked");
    let receipt2 = dir
        .path()
        .join(".agent-tx")
        .join(&tx_id)
        .join("receipts/002.json");
    let r2: Value = serde_json::from_str(&read(&receipt2)).unwrap();
    assert_eq!(r2["decision"], "escalate");

    // A wrong token is still blocked.
    let o3 = run_in(
        dir.path(),
        &["exec", &tx_id, "--approve", "deadbeef", "--", "git", "push"],
    );
    assert_eq!(o3.code, 2);
}

#[test]
fn tier1_deferred_commands_run_and_are_flagged() {
    let dir = temp_workspace();
    let policy = dir.path().join("policy.yaml");
    write(
        &policy,
        "schema_version: 1\nworkspace:\n  max_file_bytes: 10485760\n  exclude_globs: [\".git/**\", \".agent-tx/**\"]\nenv:\n  scrub_prefixes: []\n  allow_keys: [\"PATH\"]\nrules:\n  tier2_patterns: [\"git push\"]\n  tier1_patterns: [\"echo\"]\nlimits:\n  timeout_sec: 60\n  max_output_bytes: 1048576\n",
    );
    let o = run_in(
        dir.path(),
        &[
            "begin",
            ".",
            "--backend",
            "copy",
            "--policy",
            "policy.yaml",
            "--json",
        ],
    );
    assert_eq!(o.code, 0, "begin failed: {}", o.stderr);
    let tx_id: Value = serde_json::from_str(&o.stdout).unwrap();

    let o2 = run_in(
        dir.path(),
        &[
            "exec",
            tx_id["tx_id"].as_str().unwrap(),
            "--",
            "sh",
            "-c",
            "echo deferred-ok",
        ],
    );
    assert_eq!(o2.code, 0, "tier1 should still execute: {}", o2.stderr);
    let receipt = dir
        .path()
        .join(".agent-tx")
        .join(tx_id["tx_id"].as_str().unwrap())
        .join("receipts/001.json");
    let r: Value = serde_json::from_str(&read(&receipt)).unwrap();
    assert_eq!(r["risk_tier"], "tier1");
    assert_eq!(r["decision"], "defer");
}

#[test]
fn rollback_restores_checkpoint_and_base() {
    let dir = temp_workspace();
    let tx_id = begin(dir.path(), "copy");
    let sh = shadow(dir.path(), &tx_id);

    // v1 -> append v2 (checkpoint cp-001) -> append v3.
    let _ = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "sh", "-c", "echo v2 >> src/a.txt"],
    );
    assert_eq!(read(&sh.join("src/a.txt")), "hello\nv2\n");

    let cp = run_in(dir.path(), &["checkpoint", &tx_id, "--json"]);
    assert_eq!(cp.code, 0, "checkpoint failed: {}", cp.stderr);
    let cp_id: Value = serde_json::from_str(&cp.stdout).unwrap();
    let cp_id = cp_id["checkpoint_id"].as_str().unwrap().to_string();

    let _ = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "sh", "-c", "echo v3 >> src/a.txt"],
    );
    assert_eq!(read(&sh.join("src/a.txt")), "hello\nv2\nv3\n");

    // Rollback to the checkpoint.
    let o = run_in(dir.path(), &["rollback", &tx_id, "--to", &cp_id]);
    assert_eq!(o.code, 0, "rollback to checkpoint failed: {}", o.stderr);
    assert_eq!(read(&sh.join("src/a.txt")), "hello\nv2\n");

    // Rollback to base.
    let o2 = run_in(dir.path(), &["rollback", &tx_id, "--to", "base"]);
    assert_eq!(o2.code, 0, "rollback to base failed: {}", o2.stderr);
    assert_eq!(read(&sh.join("src/a.txt")), "hello\n");
}

// ───────────────────────── Phase 4 gate ─────────────────────────

#[test]
fn commit_refuses_conflict_and_force_overwrites() {
    let dir = temp_workspace();
    let tx_id = begin(dir.path(), "copy");

    // Shadow edits a.txt.
    let _ = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "sh", "-c", "echo shadow >> src/a.txt"],
    );
    // Host edits the same file concurrently.
    write(&dir.path().join("src/a.txt"), "hello\nhost\n");

    let o = run_in(dir.path(), &["commit", &tx_id]);
    assert_eq!(
        o.code, 3,
        "expected conflict exit 3, got {} ({})",
        o.code, o.stderr
    );
    // No data loss: the host change is preserved.
    assert_eq!(read(&dir.path().join("src/a.txt")), "hello\nhost\n");

    // Force overwrites host with shadow.
    let o2 = run_in(dir.path(), &["commit", &tx_id, "--force"]);
    assert_eq!(o2.code, 0, "force commit failed: {}", o2.stderr);
    assert_eq!(read(&dir.path().join("src/a.txt")), "hello\nshadow\n");
}

#[test]
fn commit_applies_clean_changes_and_updates_status() {
    let dir = temp_workspace();
    let tx_id = begin(dir.path(), "copy");

    let _ = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "sh", "-c", "echo extra >> src/a.txt"],
    );

    let o = run_in(dir.path(), &["commit", &tx_id]);
    assert_eq!(o.code, 0, "commit failed: {}", o.stderr);
    assert_eq!(read(&dir.path().join("src/a.txt")), "hello\nextra\n");

    // Status reflects committed.
    let s = run_in(dir.path(), &["status", &tx_id, "--json"]);
    let v: Value = serde_json::from_str(&s.stdout).unwrap();
    assert_eq!(v["status"], "committed");
}

#[test]
fn worktree_backend_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .output()
            .unwrap();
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
    write(&dir.path().join("a.txt"), "v1\n");
    git(&["add", "a.txt"]);
    git(&["commit", "-qm", "init"]);

    let tx_id = begin(dir.path(), "worktree");
    let sh = shadow(dir.path(), &tx_id);

    let _ = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "sh", "-c", "echo v2 >> a.txt"],
    );
    assert_eq!(read(&sh.join("a.txt")), "v1\nv2\n");
    assert_eq!(read(&dir.path().join("a.txt")), "v1\n");

    // Rollback to base restores the HEAD content (not the host tree).
    let o = run_in(dir.path(), &["rollback", &tx_id, "--to", "base"]);
    assert_eq!(o.code, 0, "worktree rollback failed: {}", o.stderr);
    assert_eq!(read(&sh.join("a.txt")), "v1\n");

    // Re-apply and commit back to the host.
    let _ = run_in(
        dir.path(),
        &["exec", &tx_id, "--", "sh", "-c", "echo v2 >> a.txt"],
    );
    let c = run_in(dir.path(), &["commit", &tx_id]);
    assert_eq!(c.code, 0, "worktree commit failed: {}", c.stderr);
    assert_eq!(read(&dir.path().join("a.txt")), "v1\nv2\n");
}

// ───────────────────────── single-shot `tx run` ─────────────────────────

#[test]
fn run_auto_commit_emits_exact_receipt_json() {
    let dir = temp_workspace();
    let o = run_in(
        dir.path(),
        &[
            "run",
            "--backend",
            "copy",
            "--auto-commit",
            "--json",
            "--",
            "sh",
            "-c",
            "printf 'new\\n' > src/a.txt",
        ],
    );
    assert_eq!(o.code, 0, "run failed: {}\n{}", o.stderr, o.stdout);

    let r: Value = serde_json::from_str(&o.stdout).expect("run --json emitted non-JSON");
    let mut keys: Vec<String> = r.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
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
    assert_eq!(r["exit_code"], 0);
    assert_eq!(r["decision"], "allow");
    assert_eq!(r["changed_files"][0]["path"], "src/a.txt");
    assert_eq!(r["changed_files"][0]["op"], "modify");

    assert_eq!(read(&dir.path().join("src/a.txt")), "new\n");
    let tx_id = r["tx_id"].as_str().unwrap();
    let s = run_in(dir.path(), &["status", tx_id, "--json"]);
    let v: Value = serde_json::from_str(&s.stdout).unwrap();
    assert_eq!(v["status"], "committed");
}

#[test]
fn run_aborts_on_failure_and_ephemeral_success() {
    let dir = temp_workspace();

    // Failure: child code propagates, shadow changes are discarded.
    let o = run_in(
        dir.path(),
        &[
            "run",
            "--backend",
            "copy",
            "--json",
            "--",
            "sh",
            "-c",
            "printf partial > stray.txt; exit 9",
        ],
    );
    assert_eq!(o.code, 9, "child exit code must propagate: {}", o.stderr);
    let r: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(r["exit_code"], 9);
    assert!(!dir.path().join("stray.txt").exists());
    let tx_id = r["tx_id"].as_str().unwrap();
    let s = run_in(dir.path(), &["status", tx_id, "--json"]);
    let v: Value = serde_json::from_str(&s.stdout).unwrap();
    assert_eq!(v["status"], "aborted");

    // Ephemeral clean success: receipt kept, host untouched, exit 0.
    let o2 = run_in(
        dir.path(),
        &[
            "run",
            "--backend",
            "copy",
            "--ephemeral",
            "--json",
            "--",
            "sh",
            "-c",
            "printf ephemeral > eph.txt",
        ],
    );
    assert_eq!(o2.code, 0, "ephemeral run failed: {}", o2.stderr);
    let r2: Value = serde_json::from_str(&o2.stdout).unwrap();
    assert_eq!(r2["exit_code"], 0);
    assert_eq!(r2["changed_files"][0]["path"], "eph.txt");
    assert!(!dir.path().join("eph.txt").exists());
    let tx_id2 = r2["tx_id"].as_str().unwrap();
    let s2 = run_in(dir.path(), &["status", tx_id2, "--json"]);
    let v2: Value = serde_json::from_str(&s2.stdout).unwrap();
    assert_eq!(v2["status"], "aborted");
}

#[test]
fn run_timeout_flag_overrides_policy_and_exits_4() {
    let dir = temp_workspace();
    let started = std::time::Instant::now();
    let o = run_in(
        dir.path(),
        &[
            "run",
            "--backend",
            "copy",
            "--timeout-sec",
            "1",
            "--json",
            "--",
            "sh",
            "-c",
            "sleep 30",
        ],
    );
    assert_eq!(o.code, 4, "timeout flag must exit 4: {}", o.stderr);
    assert!(started.elapsed() < std::time::Duration::from_secs(8));
    let r: Value = serde_json::from_str(&o.stdout).expect("timeout must still emit receipt JSON");
    assert_eq!(r["schema_version"], 1);
    assert_eq!(r["timed_out"], true);
    assert_eq!(r["exit_code"], -1);
}

#[test]
fn run_reports_conflict_and_preserves_host_bytes() {
    let dir = temp_workspace();
    let readme = dir.path().join("README.md");
    write(&readme, "base\n");
    let host_path = readme.to_string_lossy().to_string();

    let o = run_in_env(
        dir.path(),
        &[
            "run",
            "--backend",
            "copy",
            "--",
            "sh",
            "-c",
            "printf 'shadow\\n' > README.md; printf 'host\\n' > \"$HOST_README\"",
        ],
        &[("HOST_README", &host_path)],
    );
    assert_eq!(
        o.code, 3,
        "conflict must exit 3: stdout={} stderr={}",
        o.stdout, o.stderr
    );
    assert_eq!(read(&readme), "host\n");
    assert!(o.stdout.contains("conflict=yes"), "{}", o.stdout);
    assert!(o.stdout.contains("status=conflict"), "{}", o.stdout);
}

#[test]
fn compound_staging_script_is_not_blocked_as_tier2() {
    let dir = temp_workspace();
    let scratch = tempfile::tempdir().unwrap();
    let scratch_s = scratch.path().to_string_lossy().to_string();
    let script = format!(
        "mkdir -p {0} && printf 'staged\\n' | tee {0}/note.txt >/dev/null && rm -rf {0}/note.txt && rm -rf {0} && printf 'done\\n'",
        scratch_s
    );
    let o = run_in(
        dir.path(),
        &[
            "run",
            "--backend",
            "copy",
            "--json",
            "--",
            "sh",
            "-c",
            &script,
        ],
    );
    assert_eq!(
        o.code, 0,
        "benign compound script must not be tier-2 blocked: stdout={} stderr={}",
        o.stdout, o.stderr
    );
    let r: Value = serde_json::from_str(&o.stdout).unwrap();
    assert!(
        r["risk_tier"] == "tier0" || r["risk_tier"] == "tier1",
        "risk_tier={}",
        r["risk_tier"]
    );
    assert_ne!(r["decision"], "blocked");
}

#[test]
fn root_rm_stays_blocked_without_token() {
    let dir = temp_workspace();
    let o = run_in(
        dir.path(),
        &[
            "run",
            "--backend",
            "copy",
            "--json",
            "--",
            "sh",
            "-c",
            "rm -rf / --no-preserve-root",
        ],
    );
    assert_eq!(o.code, 2, "root destruction must exit 2: {}", o.stderr);
    let r: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(r["risk_tier"], "tier2");
    assert_eq!(r["decision"], "blocked");
}

#[test]
fn copy_backend_carries_git_boundary_not_tracked_by_manifest() {
    let dir = temp_workspace();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir.path())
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
    git(&["add", "src/a.txt"]);
    git(&["commit", "-qm", "init"]);

    let tx_id = begin(dir.path(), "copy");
    let sh = shadow(dir.path(), &tx_id);
    assert!(sh.join(".git").is_dir(), "shadow must carry its own .git");

    // Git run inside the shadow resolves to the shadow root, never the source.
    let top = run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--json",
            "--",
            "git",
            "rev-parse",
            "--show-toplevel",
        ],
    );
    assert_eq!(top.code, 0, "shadow git failed: {}", top.stderr);
    let top_receipt: Value = serde_json::from_str(&top.stdout).unwrap();
    let top_log = shadow(dir.path(), &tx_id)
        .parent()
        .unwrap()
        .join(top_receipt["stdout_path"].as_str().unwrap());
    let top_path = read(&top_log);
    assert_eq!(
        std::fs::canonicalize(top_path.trim()).unwrap(),
        std::fs::canonicalize(&sh).unwrap(),
        "shadow git must resolve to the shadow root"
    );

    // A change to shadow .git is not tracked and cannot be committed to host.
    run_in(
        dir.path(),
        &[
            "exec",
            &tx_id,
            "--",
            "sh",
            "-c",
            "printf 'shadow-only\\n' >> .git/shadow-marker",
        ],
    );
    let host_git_before = read(&dir.path().join(".git/config"));
    let c = run_in(dir.path(), &["commit", &tx_id]);
    assert_eq!(c.code, 0, "commit failed: {}", c.stderr);
    assert!(!dir.path().join(".git/shadow-marker").exists());
    assert_eq!(read(&dir.path().join(".git/config")), host_git_before);
}
