# agent-tx

**The transaction, receipt, and safety boundary underneath coding agents.**

[![CI](https://github.com/PizenLabs/agent-tx/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/PizenLabs/agent-tx/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](Cargo.toml)
[![Latest release](https://img.shields.io/github/v/release/PizenLabs/agent-tx?sort=semver)](https://github.com/PizenLabs/agent-tx/releases)

`agent-tx` is a layer that an agent runtime (`ohgo`, Claude Code, Codex, a CI
harness, or a thin wrapper script) calls between *“the agent wants to run this”*
and *“the result is allowed to land in the real workspace.”*

Every agent command runs in an isolated shadow workspace, risky actions are
gated by a deterministic policy, and every execution produces a machine-readable
receipt (`receipts/<seq>.json`). The real workspace is untouched until an
explicit commit, which refuses concurrent conflicts unless forced.

No VM. No Docker. No LLM in the loop. Decisions are policy patterns, SHA-256
hashes, exit codes, and an explicit approval token.

## Contents

- [Why agent-tx?](#why-agent-tx)
- [Installation](#installation)
- [Quick start](#quick-start)
- [Usage](#usage)
  - [Low-level commands](#low-level-commands)
  - [JSON output](#json-output)
  - [Exit codes](#exit-codes)
  - [Receipts](#receipts)
- [Policy](#policy)
  - [Risk tiers](#risk-tiers)
  - [Approval token](#approval-token)
  - [Environment scrubbing](#environment-scrubbing)
  - [Workspace snapshot & exclusions](#workspace-snapshot--exclusions)
- [Backends](#backends)
- [Integrations](#integrations)
- [Architecture](#architecture)
- [Storage](#storage)
- [Scope & non-goals](#scope--non-goals)
- [Development](#development)
- [Contributing](#contributing)
- [Security](#security)
- [License](#license)

## Why agent-tx?

### vs. running agents directly on the host

One bad `rm`, a dirty half-refactor, or an agent’s write racing your own edit
can wipe real work. Worse, the control plane cannot prove whether tests
actually ran or what changed — it has to trust the agent’s prose.

`agent-tx` isolates the agent in a shadow workspace (APFS copy-on-write,
git worktree, or plain copy), and only `tx commit` applies changes. Commit
refuses with exit `3` if the host changed the same file concurrently,
preserving your bytes.

### vs. interactive `[y/N]` approval prompting

Human approval fatigue sets in after about five prompts; people start
clicking “yes” without reading. `agent-tx` moves the human to the boundary
instead of into every command:

- **Tier 0** — auto-allowed in the shadow.
- **Tier 1** — executed and flagged for batch review in the receipt.
- **Tier 2** — hard-blocked (exit `2`) unless the caller presents the
  canonical SHA-256 approval token for the exact transaction, cwd and argv.
- **Conflicting commit** — refused with exit `3`; your concurrent host edits
  are never silently overwritten unless `--force` is passed.

### vs. full Docker / MicroVM sandboxes

Containers and microVMs are the right tool for hostile code, but they are
heavy for everyday agent edits: slow boot, broken host toolchains and caches,
awkward file sync, and duplicate copies of a large repository.

`agent-tx` gives instant clone/worktree/copy isolation while preserving host
compilers, package caches, and tool versions. A repair loop is a checkpoint
plus a rollback, not a container restart.

### Where it helps

| Use case | What `agent-tx` provides |
|---|---|
| **Control planes & claim auditing** (`ohgo`) | Receipts record argv, `exit_code`, `timed_out`, `duration_ms`, policy `decision`, and per-file SHA-256 changes. A fantasized “all tests pass” claim cannot survive a receipt with `"exit_code": 1`. |
| **Cheap repair loops** | Edit → checkpoint → test fails → rollback → retry. On APFS this is a snapshot/restore, with representative rollbacks in the ~85–172 ms range and exact manifest hash parity. |
| **Parallel human + agent work** | You keep editing on the host while an agent works in its shadow. If you both touch a file, `tx commit` exits `3` and leaves your host bytes untouched. |
| **Headless PR / eval grading & CI** | Run an untrusted patch in shadow, export the receipt and diff bundle, and discard the shadow with `tx abort` or `tx run --ephemeral`. No host mutation, no live shadow left behind. |
| **Secret & runaway hygiene** | The child environment is scrubbed of configured prefixes (`AWS_*`, `OPENAI_*`, `ANTHROPIC_*`, `GITHUB_TOKEN`, …). Commands run in their own process group; a timeout SIGKILLs the whole group (exit `4`), including grandchildren. |

## Installation

**Requirements:** Rust **1.89+** (source builds) and macOS or Linux (Unix
process groups and advisory file locking).

Install a prebuilt release:

```sh
curl -fsSL https://raw.githubusercontent.com/PizenLabs/agent-tx/main/install.sh | sh
```

Or build from a checkout:

```sh
./install.sh --from-source
# or
cargo install --path crates/tx-cli
cargo build --release        # binary at target/release/tx
```

`install.sh` (and `make install`) install `tx` plus an `agent-tx` symlink into
`$HOME/.local/bin` by default; override with `--dir <path>` or
`INSTALL_DIR` / `PREFIX`. Pin a release with `--version v0.1.0`.

## Quick start

You do not need to drive the nine low-level commands from a shell. Point
`tx run` at the command an agent would execute:

```sh
$ cd my-project

# Isolate, run, print one-line impact, then prompt to commit on clean success.
$ tx run -- npm test

# Non-interactive agent / wrapper: auto-commit only when conflict-free.
$ tx run --auto-commit -- sh -c 'cargo fmt && cargo test'

# CI / PR grading: keep receipt.json, never mutate the host.
$ tx run --ephemeral --json -- ./grade_candidate.sh > receipt.json
```

What `tx run` does:

1. `begin` — snapshots the host manifest and creates a shadow workspace.
2. `exec` — classifies, scrubs the environment, runs the command, writes the
   receipt and logs.
3. Prints one impact line (or emits the exact receipt with `--json`):

```text
tx run: tx-20261224-00 exit=0 status=committed files added=1 modified=1 deleted=0 tier1=1 blocked=no timeout=no conflict=no
```

4. On failure, policy block, or timeout: **aborts** the shadow and propagates
   the child / block / timeout exit code (`child` / `2` / `4`); `--ephemeral`
   aborts even on clean success. A clean run with no workspace changes discards
   the empty shadow (`status=clean`) and exits `0`. Otherwise it dry-runs the
   conflict check: a conflict exits `3` and leaves the transaction active
   without touching the host; `--auto-commit` commits only when clean and
   conflict-free.

`tx run` options:

| Option | Effect |
|---|---|
| `--auto-commit` | On clean success with no conflict, commit instead of prompting. |
| `--ephemeral` | Abort after execution even on clean success; the host is never mutated. |
| `--policy <file>` | Snapshot this `policy.yaml` for the run. |
| `--backend <name>` | `auto` (default), `apfs`, `overlay`, `worktree`, or `copy`. |
| `--timeout-sec <N>` | Override the policy timeout for this run only (`N` is clamped to at least `1`). |
| `--json` | Emit only the receipt JSON on stdout; child output and summary are not echoed. |

`status` is one of `committed`, `aborted`, `clean`, `conflict`, or `active`.

**Interactive prompt:** when there are changes and no conflict, `tx run`
prompts only if stdin is a TTY and `--json` is not set. Only `y`/`yes`
commits; any other answer leaves the transaction active (`status=active`, exit
`0`). Without a TTY and without `--auto-commit` / `--ephemeral`, the
transaction is also left active. `tx run` never auto-approves tier-2 commands;
use the low-level workflow for explicit escalation.

**Machine consumers (`ohgo`, CI):** `tx run --json` prints exactly the
receipt (`schema_version: 1`) object from the executed command on stdout and
does not echo child stdout/stderr. Child logs remain at the receipt’s
`stdout_path` / `stderr_path`, relative to the transaction directory. Use the
process exit code for the transaction outcome: `0` ok, `2` blocked, `3`
conflict, `4` timeout, or the child’s own non-zero exit code propagated
unchanged. A conflict leaves the transaction active and is not encoded inside
the receipt, so inspect `tx status <tx-id>` or
`tx commit <tx-id> --dry-run --json` before deciding what to do.

### Try the rescue scenarios

```sh
./scripts/demo_value.sh
```

The demo uses a throwaway directory and proves: concurrent host edits are
refused with exit `3` and byte-for-byte preservation; secrets are scrubbed and
a runaway grandchild is killed on timeout with exit `4`; and a destructive
failure is rolled back to a checkpoint with exact receipt hash parity.

## Usage

### Low-level commands

The nine primitive commands remain stable and scriptable; `tx run` is only a
composition of them.

| Command | Purpose |
|---|---|
| `tx begin [dir] [--policy <file>] [--backend auto\|apfs\|overlay\|worktree\|copy]` | Initialize a transaction, capture the base manifest, create the shadow workspace (`dir` defaults to `.`, backend to `auto`) |
| `tx exec <tx-id> [--approve <token>] -- <cmd...>` | Classify, scrub env, run in the shadow, write a receipt and logs |
| `tx checkpoint <tx-id> [--name <label>]` | Save a restore point of the shadow (`--name` is sanitized into the checkpoint id; otherwise `cp-001`, `cp-002`, …) |
| `tx rollback <tx-id> [--to <cp-id\|base>]` | Restore the shadow to a checkpoint or the base state (default `base`) |
| `tx status <tx-id>` | Status, executed-command count, changed-file count, backend |
| `tx diff <tx-id> [--stat]` | Diff the shadow against the base manifest |
| `tx commit <tx-id> [--dry-run] [--force]` | Apply shadow changes atomically to the host, refusing on conflict |
| `tx abort <tx-id>` | Remove the shadow, mark aborted, keep receipts |
| `tx receipt <tx-id> [--seq <n>]` | Read a recorded execution receipt (latest when `--seq` is omitted) |
| `tx list [dir] [--state pending\|committed\|aborted\|all]` | Deterministic transaction inventory (id, state, age, changes, typechanges, disk bytes, task/owner) |
| `tx gc [dir] [--dry-run] [--older-than <duration>] [--pending] [--force]` | Reclaim terminal shadow/base payloads while preserving receipts and metadata; pending requires explicit opt-in or `--force` |

`<tx-id>` is resolved against `./.agent-tx/`. `tx commit --dry-run` never mutates the host and exits
`0` even when it reports conflicts; a real `tx commit` exits `3` on conflict.
`tx status`’s `commands_executed` counts recorded receipts, including blocked
attempts.

`tx list` orders transactions deterministically by `(created_at, id)` and
reports `active` transactions as `state: "pending"` (`--state pending` filters
them; `--state all` is the default). `files_changed` is the current
base-to-shadow diff for pending transactions and the recorded terminal summary
for committed/aborted transactions; `typechanges` counts kind changes between
regular files and internal symlinks. Optional task/owner associations are
recorded by `tx begin --task <id> --owner <name>` (or `tx run` with the same
flags / `TX_TASK_ID` and `TX_OWNER` environment variables) and are always
present as `task`/`owner` keys in JSON, `null` when unset.

`tx gc` reclaims `shadow/`, `base/`, `checkpoints/`, `cache/`, and interrupted
`commit-work-*` payloads for `committed` and `aborted` transactions. Receipts
(`receipts/`), `base_manifest.json`, `policy.yaml`, `source`, and `meta.json`
are preserved so `tx status`, `tx receipt`, and `tx list` keep working. Pending
transactions are never reclaimed by default: pass `--older-than <duration>`
(alone or with `--pending`) to target stale pending work, or `--force` to allow
all pending transactions (still age-gated when `--older-than` is also given).
A reclaimed pending transaction is transitioned to `aborted` so its removed
shadow can never be committed as a mass delete. `tx gc --dry-run --json`
reports the same plan and byte counts without deleting anything.

```sh
$ tx begin .
tx-id:     tx-20261224-00
backend:   apfs
workspace: /Users/me/my-project
files:     42

$ tx exec tx-20261224-00 -- cargo test --workspace
seq 1  tier tier0  decision allow  exit 0  1420ms

$ tx diff tx-20261224-00
M src/lib.rs

$ tx commit tx-20261224-00
committed 1 file(s)
```

A tier-2 command is stopped before it runs:

```sh
$ tx exec tx-20261224-00 -- git push origin main
blocked: tier2 command requires explicit approval
  approve: tx exec tx-20261224-00 --approve <token> -- git push origin main
# exit code 2 — nothing was executed
```

### JSON output

Add `--json` to any command for a single JSON object on stdout:

```sh
$ tx status tx-20261224-00 --json
{"tx_id":"tx-20261224-00","status":"active","backend":"apfs","commands_executed":1,"changed_files":1}
```

With `--json`, stdout contains exactly one compact JSON object (errors go to
stderr). A known nonzero outcome still emits JSON before exiting, e.g. a
blocked `exec` exits `2` with a receipt and a conflicting `commit` exits `3`
with a conflict object.

| Command | `--json` object |
|---|---|
| `tx begin` | `tx_id`, `backend`, `workspace`, `file_count` |
| `tx run`, `tx exec`, `tx receipt` | the receipt object (`schema_version: 1`, see [Receipts](#receipts)) |
| `tx checkpoint` | `tx_id`, `checkpoint_id`, `name`, `file_count` |
| `tx rollback` | `tx_id`, `rolled_back_to` |
| `tx status` | `tx_id`, `status`, `backend`, `commands_executed`, `changed_files` |
| `tx diff` | `tx_id`, `added`, `modified`, `deleted`, `changed_files` |
| `tx commit --dry-run` | `tx_id`, `dry_run: true`, `would_apply`, `conflicts` |
| `tx commit` | success: `tx_id`, `status: "committed"`, `applied`, `forced`; conflict: `tx_id`, `status: "conflict"`, `conflicts` |
| `tx abort` | `tx_id`, `status: "aborted"` |
| `tx list` | `schema_version: 1`, `transactions: [{id, state, backend, created_at, created_at_iso, age_seconds, files_changed, typechanges, disk_bytes, task, owner}]` (plus `error` for missing/corrupt records) |
| `tx gc` | `schema_version: 1`, `dry_run`, `reclaimed_bytes`, `transactions: [{id, state, action, reclaimed_bytes, purged, reason?}]` |

> Place `--json` **before** the `--` separator in `tx exec`; everything after
> `--` is the command to run.

### Exit codes

`tx run` and the low-level commands share the same contract:

| Code | Meaning |
|---|---|
| `0` | Success (or the child exited 0) |
| `1` | Internal / runtime error |
| `2` | Command blocked by the policy gate (tier 2 without approval) |
| `3` | `tx commit` / `tx run` blocked by a conflict (host changed after `begin`) |
| `4` | `tx exec` / `tx run` timed out |

For `tx exec` and `tx run`, a child’s own non-zero exit code propagates
unchanged (a signal death records `128 + signal` on Unix); the receipt is
authoritative. On timeout the receipt records `exit_code: -1` and
`timed_out: true`, while the CLI exits `4`.

### Receipts

Every `tx exec` writes `receipts/<seq>.json` plus captured logs:

```json
{
  "schema_version": 1,
  "tx_id": "tx-20261224-01",
  "seq": 1,
  "backend": "apfs",
  "command": ["cargo", "test", "--workspace"],
  "cwd_rel": ".",
  "risk_tier": "tier0",
  "decision": "allow",
  "exit_code": 0,
  "timed_out": false,
  "duration_ms": 1420,
  "changed_files": [
    {
      "path": "crates/tx-core/src/manifest.rs",
      "op": "modify",
      "sha256_before": "...",
      "sha256_after": "..."
    }
  ],
  "stdout_path": "receipts/001.stdout.log",
  "stderr_path": "receipts/001.stderr.log",
  "truncated": false
}
```

- `risk_tier`: `tier0` | `tier1` | `tier2`
- `decision`: `allow` | `defer` | `escalate` | `blocked`
- `op`: `add` | `modify` | `delete`
- `changed_files` is the net manifest diff across that single command
  (`shadow_manifest` before vs after), not the cumulative transaction diff.
  Use `tx diff` for the cumulative base-to-shadow comparison.
- `stdout_path` / `stderr_path` are relative to the transaction directory.
  They are non-empty for executed commands; a blocked (tier-2) command records
  a receipt with `decision: "blocked"`, `exit_code: 2`, and empty log paths
  (nothing was executed, so no log files are written).
- `truncated` is `true` when either stream exceeded
  `limits.max_output_bytes`; log files keep the first N bytes per stream while
  the child continues to be drained.
- A timed-out command records `timed_out: true` with `exit_code: -1`; the CLI
  itself exits `4`. A child terminated by a signal records `128 + signal` as
  `exit_code` on Unix.
- Bump `schema_version` for any incompatible change — `ohgo` depends on it.

## Policy

Pass `--policy <file>` to `tx begin` / `tx run` to set the policy for that
transaction. The file is snapshotted into the transaction, so `tx exec` is
deterministic. Without `--policy`, the built-in default is used:

```yaml
schema_version: 1
workspace:
  max_file_bytes: 10485760        # 10 MB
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
    # Root-only recursive force delete; `/tmp/...` must not match Tier 2.
    - 'rm\s+-(?:[a-zA-Z]*r[a-zA-Z]*f|[a-zA-Z]*f[a-zA-Z]*r)[a-zA-Z]*\s+/(?:\s|$|\*|;|&|\|)'
    - "DROP TABLE"
    - "curl .*-X POST"
  tier1_patterns:
    - "git commit"
    - "sudo"
    - "curl"
    - "wget"
    - "rm -"
    - "cargo publish"
    - "npm publish"
limits:
  timeout_sec: 120
  max_output_bytes: 1048576       # 1 MB per stream
```

`schema_version: 1` is required. `limits.timeout_sec` applies to every
`tx exec`; `limits.max_output_bytes` caps each stream independently (excess
output is drained and discarded, and the receipt sets `truncated: true`).
`workspace.max_file_bytes` keeps oversized files out of the manifest, diff
and commit, though directory backends may still place them in the shadow.

The default Tier-2 `rm` rule matches recursive force deletion **of `/` itself**
(for example `rm -rf /` or `rm -rf /*`), not paths like `/tmp/...`; other
`rm -` commands remain Tier 1.

### Risk tiers

| Tier | Decision | Behavior |
|---|---|---|
| **0** | `allow` | Execute immediately in the shadow. |
| **1** | `defer` | Execute, flagged in the receipt for review at commit time. |
| **2** | `escalate` / `blocked` | Do **not** execute unless `--approve <token>` is valid; otherwise exit `2`. |

Classification is case-insensitive regex over the space-joined argv, so
literal patterns (`git push`) and regex patterns (`curl .*-X POST`) share one
mechanism. Tier 2 is checked before tier 1.

### Approval token

A tier-2 command runs only when `--approve` equals the canonical SHA-256
(hex) token over a domain-separated, length-prefixed frame:

```text
"agent-tx.approve.v2\0"
u64_be(len(tx_id))    || tx_id
u64_be(len(cwd_rel))  || cwd_rel
u64_be(argc)
for each argv element:
    u64_be(len(arg))  || arg
```

`cwd_rel` is the receipt’s `cwd_rel` value; `tx exec` currently always runs at
the shadow root, so it is `"."`. Every field is length-prefixed with a
big-endian `u64` and argv carries an explicit `argc`, so split points and
argument boundaries are unambiguous (the old naive concatenation allowed
`tx-ab` + `["c"]` to collide with `tx-a` + `["bc"]`, and `["a b"]` to collide
with `["a","b"]`).

`ohgo` (Go) computes the same value:

```go
const approveDomain = "agent-tx.approve.v2"

func writeField(buf *bytes.Buffer, s string) {
	_ = binary.Write(buf, binary.BigEndian, uint64(len(s)))
	buf.WriteString(s)
}

func ApproveToken(txID, cwdRel string, command []string) string {
	var buf bytes.Buffer
	buf.WriteString(approveDomain)
	buf.WriteByte(0)
	writeField(&buf, txID)
	writeField(&buf, cwdRel)
	_ = binary.Write(buf, binary.BigEndian, uint64(len(command)))
	for _, arg := range command {
		writeField(&buf, arg)
	}
	sum := sha256.Sum256(buf.Bytes())
	return hex.EncodeToString(sum[:])
}
```

Contract vector:
`ApproveToken("tx-20261224-00", ".", []string{"git", "push", "origin", "main"})`
= `5b7bf19312e7f97477269f66133b110d370923686e13b3d6512de4d3be57064b`.

**Backward compatibility:** tokens from the previous naive
`sha256(tx_id + strings.Join(argv, " "))` formula are rejected with exit `2`
(no legacy fallback). Tokens are derived on demand and never stored, so there
is no on-disk migration. Any incompatible framing change must bump the domain
suffix (`agent-tx.approve.v2`) and update `ohgo` in lockstep.

### Environment scrubbing

The child environment is the inherited environment minus any variable whose
name starts with a `scrub_prefixes` entry, unless the name is listed in
`allow_keys` (which always survive). It is a deny-list: unrelated variables
(`TERM`, `LANG`, `SHELL`, …) pass through.

### Workspace snapshot & exclusions

`tx begin` records `base_manifest.json` as `path -> {size, sha256}` for every
included regular file:

- Git-tracked files are included even when `.gitignore` or a global git
  exclude matches them (git never ignores tracked files). Untracked files are
  included unless repository ignore rules exclude them; hidden files are
  included.
- `exclude_globs` win over ignore rules. A literal (`node_modules`) or
  `dir/**` glob excludes that path segment at any depth; remaining wildcard
  globs use `globset` semantics. `.agent-tx/` is always excluded regardless
  of policy, and `.git/` is never tracked by a manifest.
- Heavy build/dependency directories (`node_modules/`, `target/`) are excluded
  by default even when a custom policy omits them. Git-tracked files beneath
  them are kept: a tracked asset is never silently dropped from the manifest,
  diff, or conflict detection.
- Symlinks are never followed. Workspace-internal symlinks (relative targets
  that stay inside the workspace) are preserved as links in `shadow/` and
  tracked in the manifest, so a regular-file ↔ symlink change is reported as
  `op: "typechange"` and counted in `typechanges`. Absolute or escaping
  symlinks are skipped and never copied, tracked, or committed.
- Files larger than `workspace.max_file_bytes` are omitted from the manifest,
  diff and commit, though directory backends may still copy them into
  `shadow/`.

`tx commit` applies only manifest-tracked changes; excluded paths and
symlinks in the shadow never leak onto the host. Target paths are validated
against symlink components on the host and staged before the first mutation.
A concurrent host change is refused with exit `3`; failures while applying
roll back already-applied files and return exit `1`.

## Backends

`--backend auto` tries candidates in platform order and keeps the first whose
`prepare` succeeds:

| Platform | `auto` candidate order |
|---|---|
| macOS | `apfs` → `worktree` (clean git repo only) → `copy` |
| Linux | `overlay` (mount privileges) → `worktree` (clean git repo) → `copy` |
| other Unix | `worktree` (clean git repo) → `copy` |

A “clean git repo” has a valid `HEAD` (`git rev-parse --verify HEAD`) and an
empty `git status --porcelain`. Explicit backend names select that backend
directly and fail with exit `1` if it cannot prepare the shadow.

| Backend | Mechanism | Notes |
|---|---|---|
| `apfs` | per-file CoW `clonefile` on macOS (Linux `FICLONE`), plain-copy fallback | covered by tests |
| `worktree` | `git worktree add --detach HEAD` | clean git repo required; covered by tests |
| `copy` | recursive copy with CoW/reflink acceleration when available, plain-copy fallback | universal fallback; covered by tests |
| `overlay` | Linux `overlayfs` mount with writable upper layer | Linux + mount privileges; experimental, not covered |

On Linux, `auto` tries `overlay` first; pass `--backend worktree` or
`--backend copy` explicitly to avoid the experimental mount path.

Under the default policy `.git/**` is excluded from the manifest and commit,
but `copy` and `apfs` copy the repository-local `.git` into the shadow so a
`git` command run there resolves to the shadow instead of walking up into the
source repository. `worktree` has its own worktree registration instead.
Shadow-side `.git` changes are never diffed or committed. `.agent-tx/` is
always excluded from shadow copies and the manifest.

Checkpoint and rollback snapshot the shadow working tree for every backend;
`rollback --to base` restores the begin snapshot (`copy`/`apfs`), resets to
HEAD (`worktree`), or clears the upper layer over the lowerdir (`overlay`).
`apfs`, `worktree`, and `copy` are covered by the integration suite. `overlay`
is experimental and not claimed as passing unless actually executed on Linux.

## Integrations

### `ohgo`

Enable the opt-in integration in `~/.ohgo/settings.json`:

```json
{
  "agentTx": {
    "enabled": true,
    "binary": "/Users/you/.local/bin/tx",
    "backend": "auto",
    "mode": "auto",
    "autoApply": false
  }
}
```

`ohgo` runs its foreground shell commands, background jobs, and shell escapes
through `tx run --json` (ephemeral under read-only authority), decodes the
receipt, reads the captured logs, and records the receipt metadata in the
tool result. `mode: "auto"` falls back to the native shell when `tx` is missing;
`mode: "strict"` fails closed. `autoApply` defaults to `false`, leaving BUILD
changes in an active transaction for explicit `tx commit <tx-id>` gating.

Environment overrides: `OHGO_AGENT_TX=1|0`, `OHGO_AGENT_TX_MODE`,
`OHGO_TX_AUTO_APPLY`, `OHGO_TX_BIN`, `OHGO_TX_POLICY`, `OHGO_TX_BACKEND`.

## Architecture

> For the full design — crate boundaries, data model, workspace scanning,
> backend mechanics, supervisor internals, the commit protocol, concurrency
> behavior, and the testing map — see
> [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

Four crates, with a hard boundary between control and data:

| Crate | Responsibility |
|---|---|
| `crates/tx-core` | Manifest hashing, diff/conflict detection, receipt schema, SQLite index, lock |
| `crates/tx-policy` | `policy.yaml` parsing, risk tiering, env scrubbing, approval token |
| `crates/tx-backend` | `WorkspaceBackend` trait + `copy` / `apfs` / `worktree` / `overlay` |
| `crates/tx-cli` | `tx` binary: clap CLI, process supervisor, subcommands |

```mermaid
flowchart LR
    A[tx begin] --> B[(shadow workspace)]
    B --> C[tx exec]
    C -->|tier 0 / 1| D[receipt.json]
    C -->|tier 2, no token| E[blocked · exit 2]
    B --> F[tx checkpoint / rollback]
    B --> G[tx diff]
    G --> H[tx commit]
    H -->|conflict| I[exit 3 · host preserved]
    H -->|clean| J[host workspace updated]
    B --> K[tx abort]
    R[tx run] --> A
    R --> C
    R --> H
    R --> K
```

## Storage

All state lives under the workspace’s `.agent-tx/` (best-effort added to
`.git/info/exclude` when the workspace is a git repository):

```text
.agent-tx/
├── state.db                     # SQLite (WAL) index: transactions, receipt seq
└── tx-<id>/
    ├── lock                     # exclusive lock for mutating commands
    ├── policy.yaml              # policy snapshot at `begin`
    ├── source                   # absolute path of the host workspace
    ├── meta.json                # lightweight lifecycle summary + task/owner (kept by gc)
    ├── base_manifest.json       # manifest at `begin` (SHA-256 + size per tracked file/link)
    ├── base/                    # pristine snapshot (copy/apfs backends)
    ├── shadow/                  # isolated workspace (copy/apfs preserve .git untracked)
    ├── cache/                   # mtime/ctime/size/inode/sha256 manifest cache (commit bypasses)
    ├── checkpoints/<cp-id>.json # checkpoint metadata + manifest
    ├── checkpoints/<cp-id>/     # checkpoint snapshot
    └── receipts/<seq>.json | .stdout.log | .stderr.log
```

`base_manifest.json`, `meta.json`, and the receipt JSON files are the durable
contract; `state.db` is an index over them. The manifest cache only
accelerates read-side walks (`status`/`diff`/`exec`/`list`); `tx commit`
always recomputes fresh hashes for the host and shadow before conflict
detection.

## Scope & non-goals

- **Not a kernel sandbox against malicious approved commands.** Once a
  command is allowed or explicitly approved, it runs as your user on your
  kernel in the shadow directory. It can still make network calls, read
  absolute host paths, or exhaust resources up to policy limits. If you must
  contain actively hostile code, use a VM or container. `agent-tx` is a
  transaction, policy, and evidence boundary for agents you are already able
  to run on your machine.
- **Not an LLM, planner, or auto-fixer.** It never decides what the agent
  should do; it only makes execution and evidence deterministic.
- **Not a replacement for git history.** Checkpoints and commits are
  workspace snapshots, not branches or a replacement for version control.
- **`overlay` is experimental and not covered by the test suite.** It only
  works on a Linux host with mount privileges and is not claimed as passing
  unless actually executed on Linux. `apfs`, `worktree`, and `copy` are the
  covered backends.

## Development

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

Or use the `Makefile`:

```sh
make help          # list targets
make build         # debug build
make release       # optimized build
make test          # run the suite
make lint          # fmt-check + clippy (-D warnings)
make check         # lint + test (what CI runs)
make install       # install tx + agent-tx alias to ~/.local/bin (override PREFIX=...)
```

Tests cover the four delivery gates: shadow isolation, timeout + env scrubbing,
policy blocking + rollback, and conflict-safe commit — see
`crates/tx-cli/tests/integration.rs`; golden contracts (receipt schema, exit
codes `0–4`, `status`/`diff --json`, symlink/exclude boundaries, concurrent
SQLite access and locks) live in `crates/tx-cli/tests/contract.rs`.

The reproducible benchmark harness runs the workflow on isolated copies of a
repository (never mutating the source) and emits a JSON report with five runs,
cold/warm split, latency percentiles, `.agent-tx/` disk delta, peak RSS and
hard gates:

```sh
./scripts/bench_agent_tx.sh --repo /path/to/repo --name my-repo \
    --runs 5 --out bench-report.json
```

Run it against `target/release/tx`; `overlay` results are always labelled
experimental/untested unless the harness actually executes on Linux. Reports
record the source repository and `tx` binary by basename only, so no absolute
host paths are written.

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for the
development setup, project layout, and review checklist. In short:

1. Open an issue for bugs or proposals before large changes.
2. Add or update tests for observable behavior.
3. Run `make check` before opening a pull request.

Please follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Security

Do not report security vulnerabilities through public issues. See
[SECURITY.md](SECURITY.md) for the private reporting process and scope notes.

## License

[MIT](LICENSE) © PizenLabs
