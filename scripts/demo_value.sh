#!/usr/bin/env bash
# Reproducible "save-my-work" demo for agent-tx.
#
# Runs three isolated rescue scenarios in a throwaway directory and never
# touches the repository containing this script:
#   1. Concurrent Edit Rescue        (host bytes preserved, commit exits 3)
#   2. Secret Leak & Runaway Child   (env scrubbed, timeout exit 4, no orphans)
#   3. Zero-Regret Repair Loop       (checkpoint/rollback + receipt hash parity)
#
# Usage: ./scripts/demo_value.sh
# Override the binary with TX_BIN=/path/to/tx.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ -n "${TX_BIN:-}" ]]; then
    TX="$TX_BIN"
else
    (cd "$ROOT" && cargo build --locked --quiet)
    TX="$ROOT/target/debug/tx"
fi
[[ -x "$TX" ]] || { echo "error: tx binary not executable: $TX" >&2; exit 1; }

TMP="$(mktemp -d "${TMPDIR:-/tmp}/agent-tx-demo.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

pass() { printf 'PASS  %s\n' "$*"; }
fail() { printf 'FAIL  %s\n' "$*" >&2; exit 1; }
tx_in() { local dir="$1"; shift; (cd "$dir" && "$TX" "$@"); }

if command -v sha256sum >/dev/null 2>&1; then
    sha256_file() { sha256sum "$1" | awk '{print $1}'; }
else
    sha256_file() { shasum -a 256 "$1" | awk '{print $1}'; }
fi

now_ms() {
    if command -v python3 >/dev/null 2>&1; then
        python3 -c 'import time; print(int(time.time() * 1000))'
    else
        date +%s
    fi
}

# ───────────────────── 1. Concurrent Edit Rescue ─────────────────────
ws="$TMP/concurrent"
mkdir -p "$ws"
printf 'base readme\n' > "$ws/README.md"

txid="$(tx_in "$ws" begin . --backend copy --json | sed -E 's/.*"tx_id":"([^"]+)".*/\1/')"
[[ -n "$txid" ]] || fail "could not create transaction"

# Agent edits README.md inside the shadow workspace.
tx_in "$ws" exec "$txid" -- sh -c 'printf "agent edit\n" > README.md' >/dev/null
# Human edits the same file on the host while the transaction is open.
printf 'human edit\n' > "$ws/README.md"
expected_host_hash="$(sha256_file "$ws/README.md")"

set +e
tx_in "$ws" commit "$txid" >/dev/null 2>&1
commit_code=$?
set -e
[[ $commit_code -eq 3 ]] || fail "concurrent edit: expected commit exit 3, got $commit_code"

actual_host_hash="$(sha256_file "$ws/README.md")"
[[ "$actual_host_hash" == "$expected_host_hash" ]] || fail "concurrent edit: host bytes changed"
printf 'human edit\n' > "$TMP/expected-readme"
cmp -s "$ws/README.md" "$TMP/expected-readme" || fail "concurrent edit: host README differs byte-for-byte"
pass "Concurrent Edit Rescue (commit exit 3, host bytes preserved: ${actual_host_hash:0:16}...)"

# ───────────────── 2. Secret Leak & Runaway Child Guard ─────────────────
ws="$TMP/guard"
mkdir -p "$ws"
cat > "$TMP/policy.yaml" <<'YAML'
schema_version: 1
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
rules:
  tier2_patterns:
    - "git push"
    - "rm -rf /"
  tier1_patterns: []
limits:
  timeout_sec: 1
  max_output_bytes: 1048576
YAML

txid="$(tx_in "$ws" begin . --backend copy --policy "$TMP/policy.yaml" --json | sed -E 's/.*"tx_id":"([^"]+)".*/\1/')"
[[ -n "$txid" ]] || fail "could not create guard transaction"

secret_marker="demo-aws-secret-do-not-leak-9f3a"
set +e
AWS_SECRET_ACCESS_KEY="$secret_marker" \
    tx_in "$ws" exec "$txid" -- sh -c 'printf "%s" "$AWS_SECRET_ACCESS_KEY"' >/dev/null 2>&1
secret_code=$?
set -e
[[ $secret_code -eq 0 ]] || fail "secret guard command failed with exit $secret_code"

receipts="$ws/.agent-tx/$txid/receipts"
if grep -R -q -- "$secret_marker" "$receipts"; then
    fail "secret leaked into receipts or logs"
fi
if [[ -s "$receipts/001.stdout.log" ]]; then
    fail "scrubbed variable produced stdout: $(cat "$receipts/001.stdout.log")"
fi

started="$(now_ms)"
set +e
tx_in "$ws" exec "$txid" -- sh -c 'sleep 30 & echo $! > orphan.pid; wait' >/dev/null 2>&1
timeout_code=$?
set -e
elapsed_ms=$(( $(now_ms) - started ))
[[ $timeout_code -eq 4 ]] || fail "runaway child: expected exit 4, got $timeout_code"
[[ $elapsed_ms -lt 10000 ]] || fail "runaway child: timeout took ${elapsed_ms}ms"

pid_file="$ws/.agent-tx/$txid/shadow/orphan.pid"
[[ -s "$pid_file" ]] || fail "runaway child: grandchild pid file missing"
grandchild_pid="$(tr -d '[:space:]' < "$pid_file")"
[[ "$grandchild_pid" =~ ^[0-9]+$ ]] || fail "runaway child: invalid pid '$grandchild_pid'"

deadline=$(( $(date +%s) + 3 ))
while kill -0 "$grandchild_pid" 2>/dev/null; do
    if (( $(date +%s) >= deadline )); then
        fail "runaway child: grandchild $grandchild_pid survived timeout cleanup"
    fi
    sleep 0.05
done

pass "Secret Leak & Runaway Child Guard (env scrubbed, timeout exit 4 in ${elapsed_ms}ms, zero orphan PIDs)"

# ───────────────────── 3. Zero-Regret Repair Loop ─────────────────────
ws="$TMP/repair"
mkdir -p "$ws/src"
printf 'v1\n' > "$ws/src/app.txt"
base_hash="$(sha256_file "$ws/src/app.txt")"

txid="$(tx_in "$ws" begin . --backend copy --json | sed -E 's/.*"tx_id":"([^"]+)".*/\1/')"
[[ -n "$txid" ]] || fail "could not create repair transaction"

cp_id="$(tx_in "$ws" checkpoint "$txid" --json | sed -E 's/.*"checkpoint_id":"([^"]+)".*/\1/')"
[[ -n "$cp_id" ]] || fail "could not create checkpoint"

# Agent deletes src/ and fails.
set +e
tx_in "$ws" exec "$txid" -- sh -c 'rm -rf src && exit 1' >/dev/null 2>&1
fail_code=$?
set -e
[[ $fail_code -eq 1 ]] || fail "repair loop: expected failed command exit 1, got $fail_code"
[[ ! -e "$ws/.agent-tx/$txid/shadow/src" ]] || fail "repair loop: shadow src/ was not deleted"

rollback_started="$(now_ms)"
tx_in "$ws" rollback "$txid" --to "$cp_id" >/dev/null
rollback_ms=$(( $(now_ms) - rollback_started ))
cmp -s "$ws/.agent-tx/$txid/shadow/src/app.txt" <(printf 'v1\n') || fail "repair loop: rollback did not restore src/"

# Agent finishes cleanly after the rollback.
tx_in "$ws" exec "$txid" -- sh -c 'printf "v2\n" > src/app.txt' >/dev/null
receipt="$ws/.agent-tx/$txid/receipts/002.json"
[[ -f "$receipt" ]] || fail "repair loop: receipt 002.json missing"

before_hash="$(sed -n 's/.*"sha256_before": *"\([0-9a-f]\{64\}\)".*/\1/p' "$receipt")"
after_hash="$(sed -n 's/.*"sha256_after": *"\([0-9a-f]\{64\}\)".*/\1/p' "$receipt")"
[[ "$before_hash" == "$base_hash" ]] || fail "repair loop: sha256_before ($before_hash) != base ($base_hash)"

tx_in "$ws" commit "$txid" >/dev/null
host_hash="$(sha256_file "$ws/src/app.txt")"
[[ "$after_hash" == "$host_hash" ]] || fail "repair loop: sha256_after ($after_hash) != host ($host_hash)"
cmp -s "$ws/src/app.txt" <(printf 'v2\n') || fail "repair loop: committed content mismatch"

pass "Zero-Regret Repair Loop (rollback=${rollback_ms}ms, sha256_before=${before_hash}, sha256_after=${after_hash}, parity=exact)"

printf '\nAll 3 save-my-work scenarios passed.\n'
