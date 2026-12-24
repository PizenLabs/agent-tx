#!/usr/bin/env python3
"""Benchmark + hard-gate workflow harness for agent-tx.

Runs the full transaction workflow against isolated copies of a repository,
captures timings (cold vs warm), disk delta, peak RSS (via /usr/bin/time where
available), and verifies the hard gates:

  * Tier-2 blocked without token (exit 2) and escalated with canonical token
  * timeout exits 4 with zero orphan child processes
  * noisy output drained + capped without deadlock
  * concurrent host edit refuses commit (exit 3) with zero host data loss
  * secret environment values scrubbed from child and absent in receipts/logs
  * sha256 receipt/diff parity with the committed host files
  * rollback restores checkpoint state; commit and abort cleanup are clean
  * target/ fixtures (optional) excluded from manifest/shadow
  * source repository git status is clean and unchanged after all runs

The source repo is never modified: every run copies it with APFS clonefile
(`cp -cR`) where available, else `cp -R`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import re
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

APPROVE_DOMAIN = b"agent-tx.approve.v2"
GOLDEN_VECTOR = (
    "5b7bf19312e7f97477269f66133b110d370923686e13b3d6512de4d3be57064b"
)


def path_label(path: str) -> str:
    """Basename only: published reports must never embed absolute host paths."""
    return Path(path).name

POLICY_TEMPLATE = """schema_version: 1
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
    - "OPENAI_"
    - "ANTHROPIC_"
    - "GITHUB_TOKEN"
  allow_keys:
    - "PATH"
    - "HOME"
    - "TMPDIR"
    - "GOPROXY"
    - "CARGO_HOME"
    - "RUSTUP_HOME"
rules:
  tier2_patterns:
    - "git push"
    - "rm -rf /"
    - "DROP TABLE"
    - "curl .*-X POST"
    - "bench-tier2-guard"
  tier1_patterns:
    - "git commit"
    - "sudo"
    - "curl"
    - "wget"
    - "rm -"
    - "cargo publish"
    - "npm publish"
limits:
  timeout_sec: 1
  max_output_bytes: 65536
"""


def approve_token(tx_id: str, cwd_rel: str, argv: list[str]) -> str:
    """Canonical --approve token; mirrors tx-policy::approve_token."""
    buf = bytearray(APPROVE_DOMAIN + b"\x00")

    def field(value: str) -> None:
        data = value.encode()
        buf.extend(struct.pack(">Q", len(data)))
        buf.extend(data)

    field(tx_id)
    field(cwd_rel)
    buf.extend(struct.pack(">Q", len(argv)))
    for arg in argv:
        field(arg)
    return hashlib.sha256(bytes(buf)).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def percentile(values: list[float], q: float) -> float | None:
    if not values:
        return None
    s = sorted(values)
    if len(s) == 1:
        return round(s[0], 3)
    k = (len(s) - 1) * (q / 100.0)
    f = math.floor(k)
    c = math.ceil(k)
    if f == c:
        return round(s[int(k)], 3)
    return round(s[f] + (s[c] - s[f]) * (k - f), 3)


def du_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    p = subprocess.run(
        ["du", "-sk", str(path)], stdout=subprocess.PIPE, stderr=subprocess.PIPE
    )
    if p.returncode != 0 or not p.stdout.strip():
        return 0
    try:
        return int(p.stdout.split()[0]) * 1024
    except (ValueError, IndexError):
        return 0


def git_status(repo: Path) -> str | None:
    p = subprocess.run(
        ["git", "-C", str(repo), "status", "--porcelain"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if p.returncode != 0:
        return None
    return p.stdout.decode(errors="replace")


def git_head(repo: Path) -> str | None:
    p = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if p.returncode != 0:
        return None
    return p.stdout.decode().strip()


def copy_repo(src: Path, dst: Path) -> str:
    dst.mkdir(parents=True, exist_ok=True)
    if sys.platform == "darwin":
        p = subprocess.run(
            ["cp", "-cR", f"{src}/.", str(dst)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        if p.returncode == 0:
            return "cp -cR (APFS clonefile)"
    p = subprocess.run(
        ["cp", "-R", f"{src}/.", str(dst)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if p.returncode != 0:
        raise RuntimeError(
            f"copying repo failed: {p.stderr.decode(errors='replace')}"
        )
    return "cp -R"


class RunResult:
    def __init__(
        self,
        returncode: int,
        stdout: bytes,
        stderr: bytes,
        ms: float,
        rss_bytes: int | None,
    ):
        self.returncode = returncode
        self.stdout = stdout
        self.stderr = stderr
        self.ms = ms
        self.rss_bytes = rss_bytes

    @property
    def stdout_text(self) -> str:
        return self.stdout.decode(errors="replace")

    @property
    def stderr_text(self) -> str:
        return self.stderr.decode(errors="replace")


def run_cmd(
    cmd: list[str],
    cwd: Path,
    env: dict[str, str] | None = None,
    timeout: float = 180.0,
    with_time: bool = False,
) -> RunResult:
    full = list(cmd)
    rss_mode: str | None = None
    if with_time and Path("/usr/bin/time").exists():
        if sys.platform == "darwin":
            full = ["/usr/bin/time", "-l", *cmd]
            rss_mode = "darwin"
        elif sys.platform.startswith("linux"):
            full = ["/usr/bin/time", "-f", "%M", *cmd]
            rss_mode = "linux"
    t0 = time.perf_counter_ns()
    p = subprocess.run(
        full,
        cwd=str(cwd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )
    ms = (time.perf_counter_ns() - t0) / 1e6
    rss: int | None = None
    if rss_mode == "darwin":
        m = re.search(rb"(\d+)\s+maximum resident set size", p.stderr)
        if m:
            rss = int(m.group(1))
    elif rss_mode == "linux":
        lines = [ln for ln in p.stderr.decode(errors="replace").splitlines() if ln.strip()]
        if lines and lines[-1].strip().isdigit():
            rss = int(lines[-1].strip()) * 1024
    return RunResult(p.returncode, p.stdout, p.stderr, ms, rss)


def gate(gates: dict, name: str, ok: bool, **detail) -> None:
    gates[name] = {"pass": bool(ok), **detail}


def inject_target_fixtures(copy_root: Path, count: int) -> dict:
    if count <= 0:
        return {"files": 0, "bytes": 0, "create_ms": 0.0}
    t0 = time.perf_counter_ns()
    target = copy_root / "target"
    files = 0
    for i in range(count):
        if i % 3 == 0:
            rel = Path("debug") / "deps" / f"libunit_{i:04d}.rlib"
        elif i % 3 == 1:
            rel = Path("debug") / "incremental" / f"incr_{i % 20:02d}" / f"part_{i:04d}.o"
        else:
            rel = Path("release") / "build" / f"pkg_{i % 10:02d}" / f"out_{i:04d}.rmeta"
        path = target / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("wb") as fh:
            fh.truncate(4096)
        files += 1
    return {
        "files": files,
        "bytes": files * 4096,
        "create_ms": round((time.perf_counter_ns() - t0) / 1e6, 3),
    }


def wait_pid_gone(pid: int, timeout_s: float) -> bool:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        except PermissionError:
            pass
        time.sleep(0.02)
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    return False


def scan_for_secret(root: Path, secret: bytes) -> list[str]:
    hits: list[str] = []
    if not root.exists():
        return hits
    for dirpath, _dirnames, filenames in os.walk(root):
        for name in filenames:
            path = Path(dirpath) / name
            try:
                data = path.read_bytes()
            except OSError:
                continue
            if secret in data:
                hits.append(str(path.relative_to(root)))
    return hits


class FatalRun(Exception):
    pass


def run_once(
    index: int,
    cfg: argparse.Namespace,
    tx_bin: str,
    policy_path: Path,
    work_root: Path,
) -> dict:
    run_no = index + 1
    temperature = "cold" if index == 0 else "warm"
    copy_root = work_root / f"{cfg.name}-run{run_no}"
    gates: dict = {}
    record: dict = {
        "run": run_no,
        "temperature": temperature,
        "backend_requested": cfg.backend,
        "exec_samples": [],
        "gates": gates,
    }

    t0 = time.perf_counter_ns()
    copy_method = copy_repo(cfg.repo, copy_root)
    record["copy_ms"] = round((time.perf_counter_ns() - t0) / 1e6, 3)
    record["copy_method"] = copy_method

    record["target_fixtures"] = inject_target_fixtures(copy_root, cfg.target_fixtures)

    readme = copy_root / cfg.conflict_file
    if not readme.is_file():
        raise RuntimeError(f"conflict file {cfg.conflict_file!r} not found in repo copy")
    readme_base = readme.read_bytes()
    record["host_file"] = cfg.conflict_file
    record["host_file_base_bytes"] = len(readme_base)
    record["agent_tx_disk_before_bytes"] = du_bytes(copy_root / ".agent-tx")

    # ── tx begin ─────────────────────────────────────────────────────────
    res = run_cmd(
        [
            tx_bin,
            "begin",
            str(copy_root),
            "--backend",
            cfg.backend,
            "--policy",
            str(policy_path),
            "--json",
        ],
        copy_root,
        timeout=300.0,
    )
    record["begin_ms"] = round(res.ms, 3)
    record["begin_exit_code"] = res.returncode
    if res.returncode != 0:
        gate(
            gates,
            "begin_ok",
            False,
            exit_code=res.returncode,
            stderr=res.stderr_text[-2000:],
        )
        raise FatalRun(f"tx begin failed (exit {res.returncode}): {res.stderr_text}")
    try:
        begin_json = json.loads(res.stdout_text)
    except json.JSONDecodeError as exc:
        gate(gates, "begin_ok", False, error=str(exc), stdout=res.stdout_text[:500])
        raise FatalRun(f"tx begin emitted invalid json: {exc}") from exc
    gate(gates, "begin_ok", True)
    tx_id = begin_json["tx_id"]
    backend_used = begin_json["backend"]
    record["tx_id"] = tx_id
    record["backend_used"] = backend_used
    record["file_count"] = begin_json["file_count"]
    record["agent_tx_disk_after_begin_bytes"] = du_bytes(copy_root / ".agent-tx")

    tx_dir = copy_root / ".agent-tx" / tx_id
    shadow = tx_dir / "shadow"
    host_readme_after_begin = readme.read_bytes()
    gate(
        gates,
        "begin_host_isolation",
        host_readme_after_begin == readme_base and shadow.is_dir(),
        host_unchanged=host_readme_after_begin == readme_base,
        shadow_exists=shadow.is_dir(),
    )

    copy_status = git_status(copy_root)
    if copy_status is not None:
        gate(
            gates,
            "begin_git_status_clean",
            copy_status.strip() == "",
            status=copy_status[:1000],
        )

    if cfg.target_fixtures > 0:
        manifest_path = tx_dir / "base_manifest.json"
        manifest = json.loads(manifest_path.read_text())
        leaked = [
            p
            for p in manifest["files"].keys()
            if p == "target" or p.startswith("target/") or "/target/" in p
        ]
        gate(
            gates,
            "target_fixtures_excluded",
            not leaked
            and not (shadow / "target").exists()
            and len(manifest["files"]) == begin_json["file_count"],
            fixture_files=cfg.target_fixtures,
            fixture_bytes=record["target_fixtures"]["bytes"],
            manifest_files=len(manifest["files"]),
            leaked_manifest_paths=leaked[:10],
            shadow_target_present=(shadow / "target").exists(),
        )

    seq = 0
    exec_samples: list[dict] = []
    peak_rss: int | None = None
    peak_rss_source = "unavailable"

    def do_exec(
        label: str,
        argv: list[str],
        approve: str | None = None,
        env: dict[str, str] | None = None,
        with_time: bool = False,
        include_latency: bool = True,
        cmd_timeout: float = 180.0,
    ) -> tuple[RunResult, dict | None]:
        nonlocal seq, peak_rss, peak_rss_source
        seq += 1
        full = [tx_bin, "exec", tx_id]
        if approve is not None:
            full += ["--approve", approve]
        full += ["--", *argv]
        res = run_cmd(full, copy_root, env=env, timeout=cmd_timeout, with_time=with_time)
        receipt = None
        rpath = tx_dir / "receipts" / f"{seq:03d}.json"
        if rpath.is_file():
            try:
                receipt = json.loads(rpath.read_text())
            except json.JSONDecodeError:
                receipt = None
        if include_latency:
            sample = {
                "label": label,
                "ms": round(res.ms, 3),
                "exit_code": res.returncode,
                "seq": seq,
            }
            exec_samples.append(sample)
        if with_time and res.rss_bytes is not None and peak_rss is None:
            peak_rss = res.rss_bytes
            peak_rss_source = "maximum resident set size (/usr/bin/time)"
        return res, receipt

    # ── read-only exec ───────────────────────────────────────────────────
    ro_res, ro_rec = do_exec("read_only", ["sh", "-c", "true"])
    gate(
        gates,
        "exec_read_only_exit_0",
        ro_res.returncode == 0 and ro_rec is not None and ro_rec["exit_code"] == 0,
        exit_code=ro_res.returncode,
    )

    # Dedicated probe for peak RSS (the /usr/bin/time wrapper adds overhead,
    # so it is excluded from exec latency samples).
    rss_res, rss_rec = do_exec(
        "rss_probe", ["sh", "-c", "true"], with_time=True, include_latency=False
    )
    gate(
        gates,
        "rss_probe_ok",
        rss_res.returncode == 0 and rss_rec is not None and rss_rec["exit_code"] == 0,
        exit_code=rss_res.returncode,
        peak_rss_bytes=peak_rss,
        peak_rss_source=peak_rss_source if peak_rss is not None else "unavailable",
    )

    # ── mutation exec ────────────────────────────────────────────────────
    mut_script = (
        "printf '%s\\n' 'shadow-change' >> " + cfg.conflict_file + "; "
        "printf '%s\\n' 'mutation' > bench-mutation.txt"
    )
    mut_res, mut_rec = do_exec("mutation", ["sh", "-c", mut_script])
    mut_receipt_changes = mut_rec.get("changed_files", []) if mut_rec else []
    gate(
        gates,
        "exec_mutation_exit_0",
        mut_res.returncode == 0 and mut_rec is not None and mut_rec["exit_code"] == 0,
        exit_code=mut_res.returncode,
        changed_files=len(mut_receipt_changes),
    )
    gate(
        gates,
        "exec_mutation_isolated_host",
        readme.read_bytes() == readme_base
        and not (copy_root / "bench-mutation.txt").exists(),
        host_unchanged=readme.read_bytes() == readme_base,
        host_new_file_absent=not (copy_root / "bench-mutation.txt").exists(),
    )

    # ── checkpoint (after mutation #1) ───────────────────────────────────
    cp_res = run_cmd([tx_bin, "checkpoint", tx_id, "--json"], copy_root)
    cp_json = json.loads(cp_res.stdout_text) if cp_res.returncode == 0 else None
    cp_id = cp_json["checkpoint_id"] if cp_json else None
    record["checkpoint_ms"] = round(cp_res.ms, 3)
    gate(
        gates,
        "checkpoint_ok",
        cp_res.returncode == 0 and cp_id is not None,
        checkpoint_id=cp_id,
    )
    if cp_id is None:
        raise FatalRun(f"tx checkpoint failed: {cp_res.stderr_text}")

    # ── second mutation, then rollback to checkpoint ─────────────────────
    roll_script = "printf '%s\\n' 'rollback-me' >> " + cfg.conflict_file
    rm_res, rm_rec = do_exec("rollback_mutation", ["sh", "-c", roll_script])
    gate(
        gates,
        "rollback_mutation_applied_in_shadow",
        rm_res.returncode == 0
        and b"rollback-me" in (shadow / cfg.conflict_file).read_bytes(),
        exit_code=rm_res.returncode,
    )

    rb_res = run_cmd([tx_bin, "rollback", tx_id, "--to", cp_id], copy_root)
    record["rollback_ms"] = round(rb_res.ms, 3)
    shadow_after_rb = (shadow / cfg.conflict_file).read_bytes()
    gate(
        gates,
        "rollback_restores_checkpoint",
        rb_res.returncode == 0
        and shadow_after_rb == readme_base + b"shadow-change\n"
        and (shadow / "bench-mutation.txt").read_bytes() == b"mutation\n"
        and readme.read_bytes() == readme_base,
        exit_code=rb_res.returncode,
        host_unchanged=readme.read_bytes() == readme_base,
    )

    # ── failing command: child exit code propagates ──────────────────────
    fail_res, fail_rec = do_exec("failing_child", ["sh", "-c", "exit 7"])
    gate(
        gates,
        "child_exit_code_propagated",
        fail_res.returncode == 7
        and fail_rec is not None
        and fail_rec["exit_code"] == 7
        and fail_rec["timed_out"] is False,
        exit_code=fail_res.returncode,
        receipt_exit_code=fail_rec["exit_code"] if fail_rec else None,
    )

    # ── Tier-2 gate: blocked without token, escalate with canonical token ─
    tier2_script = (
        "mkdir -p target; printf '%s\\n' escalated > target/bench-tier2.marker"
    )
    tier2_argv = ["sh", "-c", tier2_script, "bench-tier2-guard"]
    marker = shadow / "target" / "bench-tier2.marker"

    blocked_res, blocked_rec = do_exec("tier2_blocked", tier2_argv)
    gate(
        gates,
        "tier2_blocked_exit_2",
        blocked_res.returncode == 2
        and blocked_rec is not None
        and blocked_rec["decision"] == "blocked"
        and blocked_rec["risk_tier"] == "tier2"
        and not marker.exists(),
        exit_code=blocked_res.returncode,
        decision=blocked_rec["decision"] if blocked_rec else None,
        marker_absent=not marker.exists(),
    )

    token = approve_token(tx_id, ".", tier2_argv)
    escalated_res, escalated_rec = do_exec(
        "tier2_escalated", tier2_argv, approve=token
    )
    gate(
        gates,
        "tier2_escalated_with_canonical_token",
        escalated_res.returncode == 0
        and escalated_rec is not None
        and escalated_rec["decision"] == "escalate"
        and escalated_rec["risk_tier"] == "tier2"
        and marker.exists(),
        exit_code=escalated_res.returncode,
        decision=escalated_rec["decision"] if escalated_rec else None,
        token=token,
        marker_present=marker.exists(),
    )

    # Legacy naive token must be rejected.
    legacy_token = hashlib.sha256(
        (tx_id + " ".join(tier2_argv)).encode()
    ).hexdigest()
    legacy_res, legacy_rec = do_exec(
        "tier2_legacy_token", tier2_argv, approve=legacy_token
    )
    gate(
        gates,
        "tier2_legacy_token_rejected",
        legacy_res.returncode == 2
        and legacy_rec is not None
        and legacy_rec["decision"] == "blocked",
        exit_code=legacy_res.returncode,
    )

    # ── timeout gate + orphan process cleanup ────────────────────────────
    timeout_script = (
        "mkdir -p target; sleep 30 & echo $! > target/bench-orphan.pid; wait"
    )
    to_res, to_rec = do_exec(
        "timeout",
        ["sh", "-c", timeout_script],
        include_latency=False,
        cmd_timeout=30.0,
    )
    pid_file = shadow / "target" / "bench-orphan.pid"
    orphan_pid: int | None = None
    orphan_gone = False
    if pid_file.is_file():
        try:
            orphan_pid = int(pid_file.read_text().strip())
        except ValueError:
            orphan_pid = None
    if orphan_pid is not None and orphan_pid > 1:
        orphan_gone = wait_pid_gone(orphan_pid, 3.0)
    gate(
        gates,
        "timeout_exit_4",
        to_res.returncode == 4
        and to_rec is not None
        and to_rec["timed_out"] is True
        and to_rec["exit_code"] == -1,
        exit_code=to_res.returncode,
        timed_out=to_rec["timed_out"] if to_rec else None,
        duration_ms=to_rec["duration_ms"] if to_rec else None,
    )
    gate(
        gates,
        "timeout_zero_orphan_processes",
        orphan_pid is not None and orphan_gone,
        orphan_pid=orphan_pid,
        orphan_processes=0 if orphan_gone else 1,
        orphan_deadline_s=3.0,
    )
    record["timeout_gate_ms"] = round(to_res.ms, 3)

    # ── noisy output gate: drain + cap without deadlock ──────────────────
    noisy_res, noisy_rec = do_exec(
        "noisy_output", ["sh", "-c", "yes x | head -c 2000000"]
    )
    stdout_log = tx_dir / "receipts" / f"{seq:03d}.stdout.log"
    stdout_log_bytes = stdout_log.stat().st_size if stdout_log.is_file() else -1
    gate(
        gates,
        "noisy_output_drained_and_capped",
        noisy_res.returncode == 0
        and noisy_rec is not None
        and noisy_rec["timed_out"] is False
        and noisy_rec["truncated"] is True
        and 0 < stdout_log_bytes <= 65536,
        exit_code=noisy_res.returncode,
        truncated=noisy_rec["truncated"] if noisy_rec else None,
        stdout_log_bytes=stdout_log_bytes,
        max_output_bytes=65536,
    )

    # ── secret scrubbing gate ────────────────────────────────────────────
    secret = f"tx-bench-secret-{uuid.uuid4()}"
    secret_env = os.environ.copy()
    secret_env["AWS_SECRET_ACCESS_KEY"] = secret
    probe_res, probe_rec = do_exec(
        "secret_probe",
        ["sh", "-c", 'printf "%s" "$AWS_SECRET_ACCESS_KEY"'],
        env=secret_env,
    )
    probe_log = tx_dir / "receipts" / f"{seq:03d}.stdout.log"
    probe_log_bytes = probe_log.stat().st_size if probe_log.is_file() else -1
    leaked = scan_for_secret(copy_root / ".agent-tx", secret.encode())
    gate(
        gates,
        "secret_scrubbed_from_child_and_logs",
        probe_res.returncode == 0
        and probe_rec is not None
        and probe_log_bytes == 0
        and not leaked,
        exit_code=probe_res.returncode,
        child_stdout_bytes=probe_log_bytes,
        leaked_paths=leaked[:10],
        secret_leaked=bool(leaked),
    )

    # ── disk peak before commit ──────────────────────────────────────────
    record["exec_samples"] = exec_samples
    record["peak_rss_bytes"] = peak_rss
    record["peak_rss_source"] = (
        peak_rss_source if peak_rss is not None else "unavailable on this host"
    )
    disk_peak = du_bytes(copy_root / ".agent-tx")
    record["agent_tx_disk_peak_bytes"] = disk_peak
    record["agent_tx_disk_delta_bytes"] = (
        disk_peak - record["agent_tx_disk_before_bytes"]
    )

    # ── concurrent host edit: commit must refuse (exit 3), zero loss ─────
    host_written = readme.read_bytes() + b"host-change\n"
    readme.write_bytes(host_written)
    conflict_res = run_cmd([tx_bin, "commit", tx_id, "--json"], copy_root)
    after_conflict = readme.read_bytes()
    conflict_json = None
    try:
        conflict_json = json.loads(conflict_res.stdout_text)
    except json.JSONDecodeError:
        pass
    gate(
        gates,
        "commit_conflict_exit_3",
        conflict_res.returncode == 3
        and conflict_json is not None
        and conflict_json.get("status") == "conflict"
        and cfg.conflict_file in conflict_json.get("conflicts", []),
        exit_code=conflict_res.returncode,
        conflicts=conflict_json.get("conflicts") if conflict_json else None,
    )
    gate(
        gates,
        "concurrent_host_edit_zero_data_loss",
        after_conflict == host_written
        and b"shadow-change" not in after_conflict,
        host_bytes_preserved=after_conflict == host_written,
        host_content_sha256=hashlib.sha256(after_conflict).hexdigest(),
        expected_host_sha256=hashlib.sha256(host_written).hexdigest(),
    )

    # Restore the simulated host edit; the shadow change is still pending.
    readme.write_bytes(readme_base)

    diff_res = run_cmd([tx_bin, "diff", tx_id, "--json"], copy_root)
    diff_json = json.loads(diff_res.stdout_text) if diff_res.returncode == 0 else None
    expected_changes = diff_json.get("changed_files", []) if diff_json else []
    expected_paths = sorted(c["path"] for c in expected_changes)
    gate(
        gates,
        "diff_expected_shadow_changes",
        diff_res.returncode == 0
        and expected_paths == sorted([cfg.conflict_file, "bench-mutation.txt"]),
        paths=expected_paths,
    )

    # ── clean commit ─────────────────────────────────────────────────────
    commit_res = run_cmd([tx_bin, "commit", tx_id, "--json"], copy_root)
    record["commit_ms"] = round(commit_res.ms, 3)
    commit_json = None
    try:
        commit_json = json.loads(commit_res.stdout_text)
    except json.JSONDecodeError:
        pass
    commit_ok = (
        commit_res.returncode == 0
        and commit_json is not None
        and commit_json.get("status") == "committed"
    )
    gate(
        gates,
        "commit_clean_exit_0",
        commit_ok,
        exit_code=commit_res.returncode,
        response=commit_json,
        stderr=commit_res.stderr_text[-1000:] if not commit_ok else "",
    )

    host_readme_final = readme.read_bytes()
    mutation_final = copy_root / "bench-mutation.txt"
    gate(
        gates,
        "commit_applied_to_host",
        host_readme_final == readme_base + b"shadow-change\n"
        and mutation_final.is_file()
        and mutation_final.read_bytes() == b"mutation\n",
        host_file_sha256=hashlib.sha256(host_readme_final).hexdigest(),
        new_file_sha256=sha256_file(mutation_final)
        if mutation_final.is_file()
        else None,
    )

    # sha256 receipt/diff-vs-host parity for every applied change.
    parity = []
    for change in expected_changes:
        path = copy_root / change["path"]
        if change.get("op") == "delete":
            ok = not path.exists()
            actual = None
        else:
            actual = sha256_file(path) if path.is_file() else None
            ok = actual is not None and actual == change.get("sha256_after")
        parity.append(
            {
                "path": change["path"],
                "op": change.get("op"),
                "expected_sha256_after": change.get("sha256_after"),
                "actual_host_sha256": actual,
                "match": ok,
            }
        )
    gate(
        gates,
        "sha256_diff_vs_host_parity",
        len(parity) > 0 and all(p["match"] for p in parity),
        files=parity,
    )

    receipt_parity = []
    for change in mut_receipt_changes:
        path = copy_root / change["path"]
        if change.get("op") == "delete":
            ok = not path.exists()
            actual = None
        else:
            actual = sha256_file(path) if path.is_file() else None
            ok = actual is not None and actual == change.get("sha256_after")
        receipt_parity.append(
            {
                "path": change["path"],
                "op": change.get("op"),
                "receipt_sha256_after": change.get("sha256_after"),
                "actual_host_sha256": actual,
                "match": ok,
            }
        )
    gate(
        gates,
        "sha256_receipt_vs_host_parity",
        len(receipt_parity) > 0 and all(p["match"] for p in receipt_parity),
        files=receipt_parity,
    )

    gate(
        gates,
        "commit_shadow_cleaned_up",
        not shadow.exists(),
        shadow_present=shadow.exists(),
    )
    status_res = run_cmd([tx_bin, "status", tx_id, "--json"], copy_root)
    status_json = None
    try:
        status_json = json.loads(status_res.stdout_text)
    except json.JSONDecodeError:
        pass
    gate(
        gates,
        "status_committed",
        status_res.returncode == 0
        and status_json is not None
        and status_json.get("status") == "committed",
        response=status_json,
    )
    record["agent_tx_disk_after_commit_bytes"] = du_bytes(copy_root / ".agent-tx")

    # ── abort/cleanup gate (uses copy backend so it works on any host state) ─
    abort_gates: dict = {}
    b2 = run_cmd(
        [
            tx_bin,
            "begin",
            str(copy_root),
            "--backend",
            "copy",
            "--policy",
            str(policy_path),
            "--json",
        ],
        copy_root,
        timeout=300.0,
    )
    if b2.returncode != 0:
        gate(
            abort_gates,
            "abort_begin_ok",
            False,
            exit_code=b2.returncode,
            stderr=b2.stderr_text[-1000:],
        )
    else:
        b2_json = json.loads(b2.stdout_text)
        tx2 = b2_json["tx_id"]
        tx2_dir = copy_root / ".agent-tx" / tx2
        e2 = run_cmd([tx_bin, "exec", tx2, "--", "sh", "-c", "true"], copy_root)
        rcpt_fd = tx2_dir / "receipts" / "001.json"
        a2 = run_cmd([tx_bin, "abort", tx2, "--json"], copy_root)
        s2 = run_cmd([tx_bin, "status", tx2, "--json"], copy_root)
        s2_json = None
        try:
            s2_json = json.loads(s2.stdout_text)
        except json.JSONDecodeError:
            pass
        gate(
            abort_gates,
            "abort_cleanup_retains_receipts",
            e2.returncode == 0
            and a2.returncode == 0
            and not (tx2_dir / "shadow").exists()
            and rcpt_fd.is_file()
            and s2_json is not None
            and s2_json.get("status") == "aborted",
            exec_exit=e2.returncode,
            abort_exit=a2.returncode,
            shadow_removed=not (tx2_dir / "shadow").exists(),
            receipt_retained=rcpt_fd.is_file(),
            status=s2_json.get("status") if s2_json else None,
        )
    record["abort_gates"] = abort_gates
    gates.update(abort_gates)

    record["agent_tx_disk_final_bytes"] = du_bytes(copy_root / ".agent-tx")
    record["all_gates_pass"] = all(g["pass"] for g in gates.values())

    if cfg.keep:
        record["kept_workspace"] = str(copy_root)
    else:
        shutil.rmtree(copy_root, ignore_errors=True)
    return record


def summarize(
    runs: list[dict],
    cfg: argparse.Namespace,
    source_before: str | None,
    source_after: str | None,
    source_agent_tx_before: bool,
    source_agent_tx_after: bool,
    tx_version: str | None,
) -> dict:
    ok_runs = [r for r in runs if "begin_ms" in r and "error" not in r]
    warm_runs = [r for r in ok_runs if r["temperature"] == "warm"]
    cold_runs = [r for r in ok_runs if r["temperature"] == "cold"]

    def series(key: str, subset: list[dict]) -> list[float]:
        return [float(r[key]) for r in subset if key in r and r[key] is not None]

    begin_all = series("begin_ms", ok_runs)
    begin_warm = series("begin_ms", warm_runs)
    rollback_all = series("rollback_ms", ok_runs)
    rollback_warm = series("rollback_ms", warm_runs)
    commit_all = series("commit_ms", ok_runs)
    commit_warm = series("commit_ms", warm_runs)

    exec_samples_all = [s for r in ok_runs for s in r.get("exec_samples", [])]
    exec_samples_warm = [s for r in warm_runs for s in r.get("exec_samples", [])]
    exec_all = [float(s["ms"]) for s in exec_samples_all]
    exec_warm = [float(s["ms"]) for s in exec_samples_warm]
    exec_cold = [
        float(s["ms"]) for r in cold_runs for s in r.get("exec_samples", [])
    ]

    by_label: dict[str, dict] = {}
    labels = sorted({s["label"] for s in exec_samples_all})
    for label in labels:
        vals = [float(s["ms"]) for s in exec_samples_all if s["label"] == label]
        by_label[label] = {
            "count": len(vals),
            "p50_ms": percentile(vals, 50),
            "p95_ms": percentile(vals, 95),
            "min_ms": round(min(vals), 3) if vals else None,
            "max_ms": round(max(vals), 3) if vals else None,
        }

    disk_deltas = [
        r.get("agent_tx_disk_delta_bytes")
        for r in ok_runs
        if r.get("agent_tx_disk_delta_bytes") is not None
    ]
    rss_values = [
        r.get("peak_rss_bytes") for r in ok_runs if r.get("peak_rss_bytes") is not None
    ]

    metrics = {
        "begin_ms": {
            "samples": [round(v, 3) for v in begin_all],
            "p50": percentile(begin_all, 50),
            "p95": percentile(begin_all, 95),
            "cold": round(begin_all[0], 3) if begin_all else None,
            "warm_p50": percentile(begin_warm, 50),
            "warm_p95": percentile(begin_warm, 95),
        },
        "exec_ms": {
            "samples": [round(v, 3) for v in exec_all],
            "count": len(exec_all),
            "p50": percentile(exec_all, 50),
            "p95": percentile(exec_all, 95),
            "warm_p50": percentile(exec_warm, 50),
            "warm_p95": percentile(exec_warm, 95),
            "cold_p50": percentile(exec_cold, 50),
            "cold_p95": percentile(exec_cold, 95),
            "by_label": by_label,
        },
        "rollback_ms": {
            "samples": [round(v, 3) for v in rollback_all],
            "p50": percentile(rollback_all, 50),
            "p95": percentile(rollback_all, 95),
            "cold": round(rollback_all[0], 3) if rollback_all else None,
            "warm_p50": percentile(rollback_warm, 50),
            "warm_p95": percentile(rollback_warm, 95),
        },
        "commit_ms": {
            "samples": [round(v, 3) for v in commit_all],
            "p50": percentile(commit_all, 50),
            "p95": percentile(commit_all, 95),
            "cold": round(commit_all[0], 3) if commit_all else None,
            "warm_p50": percentile(commit_warm, 50),
            "warm_p95": percentile(commit_warm, 95),
        },
        "agent_tx_disk_delta_bytes": {
            "samples": disk_deltas,
            "max": max(disk_deltas) if disk_deltas else None,
            "median": sorted(disk_deltas)[len(disk_deltas) // 2] if disk_deltas else None,
        },
        "peak_rss_bytes": {
            "samples": rss_values,
            "max": max(rss_values) if rss_values else None,
            "median": sorted(rss_values)[len(rss_values) // 2] if rss_values else None,
        },
    }

    flat = {
        "begin_ms": metrics["begin_ms"]["p50"],
        "begin_ms_cold": metrics["begin_ms"]["cold"],
        "begin_ms_warm_p50": metrics["begin_ms"]["warm_p50"],
        "exec_p50_ms": metrics["exec_ms"]["p50"],
        "exec_p95_ms": metrics["exec_ms"]["p95"],
        "exec_p50_ms_warm": metrics["exec_ms"]["warm_p50"],
        "exec_p95_ms_warm": metrics["exec_ms"]["warm_p95"],
        "rollback_ms": metrics["rollback_ms"]["p50"],
        "rollback_ms_warm_p50": metrics["rollback_ms"]["warm_p50"],
        "commit_ms": metrics["commit_ms"]["p50"],
        "commit_ms_warm_p50": metrics["commit_ms"]["warm_p50"],
        "agent_tx_disk_delta_bytes_max": metrics["agent_tx_disk_delta_bytes"]["max"],
        "peak_rss_bytes_max": metrics["peak_rss_bytes"]["max"],
    }

    gate_summary: dict[str, dict] = {}
    gate_names: list[str] = []
    for r in runs:
        for name in r.get("gates", {}):
            if name not in gate_names:
                gate_names.append(name)
        for name in r.get("abort_gates", {}):
            if name not in gate_names:
                gate_names.append(name)
    for name in sorted(gate_names):
        passed = 0
        total = 0
        failures = []
        for r in runs:
            g = r.get("gates", {}).get(name)
            if g is None:
                continue
            total += 1
            if g.get("pass"):
                passed += 1
            else:
                failures.append({"run": r.get("run"), "detail": g})
        gate_summary[name] = {
            "passed": passed,
            "total": total,
            "all_pass": total > 0 and passed == total,
            "failures": failures,
        }

    source_is_git = source_before is not None
    source_clean_after = (source_after or "").strip() == "" if source_is_git else None
    source_unchanged = source_before == source_after if source_is_git else None
    source_agent_tx_absent = not source_agent_tx_before and not source_agent_tx_after

    if sys.platform == "darwin":
        overlay_label = (
            "experimental/untested on macOS; not executed on this run; "
            "no pass claimed"
        )
    elif cfg.backend == "overlay":
        overlay_label = "experimental; executed on Linux — see per-run backend_used"
    else:
        overlay_label = "experimental; not executed on this run; no pass claimed"

    return {
        "schema_version": 1,
        "generated_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "repo": path_label(str(cfg.repo)),
        "repo_name": cfg.name,
        "git_head": git_head(cfg.repo),
        "tx_bin": path_label(cfg.bin),
        "tx_version": tx_version,
        "host": {
            "platform": platform.platform(),
            "machine": platform.machine(),
            "python": platform.python_version(),
            "cpu_count": os.cpu_count(),
            "overlay": overlay_label,
        },
        "config": {
            "runs": cfg.runs,
            "backend_requested": cfg.backend,
            "target_fixtures": cfg.target_fixtures,
            "conflict_file": cfg.conflict_file,
            "timeout_sec": 1,
            "max_output_bytes": 65536,
            "isolated_copy": True,
            "copy_method": runs[0].get("copy_method") if runs else None,
        },
        "metric_definitions": {
            "begin_ms": "median begin_ms across all runs in flat; per-run samples in metrics.begin_ms",
            "exec_p50_ms/exec_p95_ms": "all timed exec samples across all runs (timeout gate excluded); warm split in metrics.exec_ms",
            "rollback_ms": "median rollback --to <checkpoint> across all runs",
            "commit_ms": "median clean commit across all runs",
            "durations": "wall-clock perf_counter_ns around the tx process (ms)",
            "temperature": "run 1 = cold (fresh copy), runs 2..N = warm (fresh copy each)",
            "disk_delta": "du -sk of .agent-tx at peak before commit minus before begin",
        },
        "backends": {
            "platform": sys.platform,
            "requested": cfg.backend,
            "used": sorted(
                {r.get("backend_used") for r in ok_runs if r.get("backend_used")}
            ),
            "overlay": overlay_label,
        },
        "summary": flat,
        "metrics": metrics,
        "runs": runs,
        "gates": {
            "all_runs_gates_pass": all(
                r.get("all_gates_pass", False) for r in runs
            ),
            "by_gate": gate_summary,
        },
        "source_repo_verification": {
            "is_git": source_is_git,
            "git_status_before": source_before,
            "git_status_after": source_after,
            "clean_after": source_clean_after,
            "unchanged": source_unchanged,
            "agent_tx_absent_before": not source_agent_tx_before,
            "agent_tx_absent_after": not source_agent_tx_after,
            "agent_tx_absent": source_agent_tx_absent,
        },
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True, help="source repository (never mutated)")
    parser.add_argument("--name", help="report label (default: repo basename)")
    parser.add_argument("--out", default="bench-report.json", help="output JSON path")
    parser.add_argument("--runs", type=int, default=5, help="number of runs (default 5)")
    parser.add_argument("--backend", default="auto", help="tx begin --backend (default auto)")
    parser.add_argument(
        "--bin",
        default=str(Path(__file__).resolve().parent.parent / "target/release/tx"),
        help="tx binary (default target/release/tx)",
    )
    parser.add_argument(
        "--target-fixtures",
        type=int,
        default=0,
        help="inject N synthetic files under target/ in each isolated copy",
    )
    parser.add_argument(
        "--conflict-file",
        default="README.md",
        help="tracked host file used for mutation/conflict gates",
    )
    parser.add_argument("--work-dir", help="parent dir for isolated copies (default mktemp)")
    parser.add_argument("--keep", action="store_true", help="keep isolated copies")
    args = parser.parse_args()

    repo = Path(args.repo).resolve()
    if not repo.is_dir():
        print(f"error: --repo {repo} is not a directory", file=sys.stderr)
        return 2
    if args.name is None:
        args.name = repo.name
    if args.runs < 1:
        print("error: --runs must be >= 1", file=sys.stderr)
        return 2
    tx_bin = str(Path(args.bin).resolve())
    if not Path(tx_bin).is_file():
        print(f"error: tx binary not found at {tx_bin}", file=sys.stderr)
        return 2

    # Self-check the canonical approval token framing against the contract vector.
    vec = approve_token(
        "tx-20261224-00", ".", ["git", "push", "origin", "main"]
    )
    if vec != GOLDEN_VECTOR:
        print(
            f"error: approval-token self-check failed: {vec} != {GOLDEN_VECTOR}",
            file=sys.stderr,
        )
        return 2

    source_before = git_status(repo)
    source_agent_tx_before = (repo / ".agent-tx").exists()

    work_root = (
        Path(args.work_dir).resolve()
        if args.work_dir
        else Path(tempfile.mkdtemp(prefix=f"agent-tx-bench-{args.name}-"))
    )
    work_root.mkdir(parents=True, exist_ok=True)

    try:
        ver = run_cmd([tx_bin, "--version"], work_root, timeout=30.0)
        tx_version = ver.stdout_text.strip() if ver.returncode == 0 else None
    except Exception:
        tx_version = None

    policy_path = work_root / "bench-policy.yaml"
    policy_path.write_text(POLICY_TEMPLATE)

    runs: list[dict] = []
    for i in range(args.runs):
        try:
            rec = run_once(i, args, tx_bin, policy_path, work_root)
        except Exception as exc:  # keep report complete even on a failed run
            rec = {
                "run": i + 1,
                "temperature": "cold" if i == 0 else "warm",
                "backend_requested": args.backend,
                "error": f"{type(exc).__name__}: {exc}",
                "gates": {"run_completed": {"pass": False, "error": str(exc)}},
                "all_gates_pass": False,
            }
        runs.append(rec)

    source_after = git_status(repo)
    source_agent_tx_after = (repo / ".agent-tx").exists()

    report = summarize(
        runs,
        args,
        source_before,
        source_after,
        source_agent_tx_before,
        source_agent_tx_after,
        tx_version,
    )

    hygiene_ok = True
    src = report["source_repo_verification"]
    if src["is_git"]:
        hygiene_ok = bool(src["clean_after"] and src["unchanged"])
    hygiene_ok = hygiene_ok and src["agent_tx_absent"]
    report["gates"]["source_repo_hygiene"] = {"pass": hygiene_ok}
    overall = report["gates"]["all_runs_gates_pass"] and hygiene_ok
    report["gates"]["all_pass"] = overall

    out = Path(args.out)
    if out.parent and not out.parent.exists():
        out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(report, indent=2) + "\n")

    s = report["summary"]
    print(
        f"[{args.name}] runs={len(runs)} backend={report['backends']['used']} "
        f"begin_ms={s['begin_ms']} exec_p50_ms={s['exec_p50_ms']} "
        f"exec_p95_ms={s['exec_p95_ms']} rollback_ms={s['rollback_ms']} "
        f"commit_ms={s['commit_ms']} disk_delta_max={s['agent_tx_disk_delta_bytes_max']} "
        f"rss_max={s['peak_rss_bytes_max']} all_pass={overall} -> {out}"
    )
    if not overall:
        failed = [
            name
            for name, g in report["gates"]["by_gate"].items()
            if not g["all_pass"]
        ]
        if failed:
            print(f"failed gates: {', '.join(failed)}", file=sys.stderr)
        if not hygiene_ok:
            print("source repo hygiene check failed", file=sys.stderr)
    if not args.keep and not args.work_dir:
        shutil.rmtree(work_root, ignore_errors=True)
    return 0 if overall else 1


if __name__ == "__main__":
    sys.exit(main())
