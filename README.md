# agent-tx

**A workspace transaction & policy gate for coding agents.**

`agent-tx` lets an autonomous agent (or any script) work inside your repository
without ever touching the real workspace. Every command runs in an isolated
shadow workspace; risky commands are hard-gated by a declarative policy; and
every run produces a machine-readable **receipt** that downstream tools —
`ohgo` and other agents — treat as the single source of truth.

No VM. No Docker. No LLM in the loop. Decisions are deterministic: policy
patterns, file hashes, exit codes, and an explicit approval token.

---

## Why agent-tx

An agent editing files directly is one bad command away from a lost workday:
a stray `rm`, an accidental `git push`, a refactor that conflicts with your
own concurrent edits. `agent-tx` makes that impossible by construction:

1. **Isolation by transaction, not by machine.** Commands run in a shadow
   workspace (copy-on-write on APFS, a git worktree, or a plain copy). The real
   workspace is untouched until you explicitly `commit`.
2. **A deterministic policy gate.** `policy.yaml` classifies every command into
   a risk tier. Tier 0 runs automatically, Tier 1 runs and is flagged for
   review, Tier 2 is blocked unless you hand it an approval token.
3. **A receipt as the contract.** Each `exec` writes `receipt.json` plus
   captured stdout/stderr, describing exactly what ran, how it exited, and what
   changed on disk.
4. **Conflict-safe commit.** If the host workspace changed the same file since
   `tx begin`, `tx commit` refuses (exit `3`) instead of clobbering your work.

---

## Features

- **Shadow workspaces** with automatic best-backend selection
  (APFS clonefile → overlayfs → git worktree → copy).
- **Policy gate** with regex-matched tiers 0/1/2 and `sha256` approval tokens.
- **Environment scrubbing** — strip `AWS_*`, `OPENAI_*`, `GITHUB_TOKEN`, … from
  the child environment before execution.
- **Process supervision** — process-group timeout, per-stream output caps,
  clean killing of the whole child group.
- **Checkpoints & rollback** — snapshot the shadow and restore any point, or
  the original base state.
- **Conflict detection** on `commit`, with `--dry-run` and `--force`.
- **Machine-readable output** — every command supports `--json`.
- **Auditable state** — SQLite (WAL, 10s `busy_timeout` plus bounded retry of
  the initial WAL/schema race) transaction index + plain JSON receipts and logs
  under `.agent-tx/`. Symlinks are never followed or copied, and directory
  excludes (`.git`, `.agent-tx`, `node_modules`, `target`) match at any depth.
- **Single static binary**, `tx`, built from four small crates.

---

## Requirements

- Rust **1.89+**
- macOS or Linux (uses Unix process groups and `flock`-style file locking)

---

## Install

Use the installer to fetch a prebuilt release binary:

```sh
curl -fsSL https://raw.githubusercontent.com/PizenLabs/agent-tx/main/install.sh | sh
```

Or from a checkout (builds with Cargo):

```sh
./install.sh --from-source
# or
cargo install --path crates/tx-cli
cargo build --release        # binary at target/release/tx
```

`install.sh` (and `make install`) install `tx` plus an `agent-tx` symlink
into `$HOME/.local/bin` by default; override with `--dir <path>` (or
`INSTALL_DIR` / `PREFIX`). `install.sh` pins a release with `--version v0.1.0`
and falls back to a source build when run inside a checkout.

---

## Quick start

```sh
$ cd my-project

$ tx begin .
tx-id:     tx-20261224-00
backend:   apfs
workspace: /Users/me/my-project
files:     42

# Run something in the shadow workspace. It cannot touch your real files.
$ tx exec tx-20261224-00 -- cargo test --workspace
seq 1  tier tier0  decision allow  exit 0  1420ms

# See what the command changed relative to the base manifest.
$ tx diff tx-20261224-00
M src/lib.rs

# Apply the shadow changes to the host workspace (refuses on conflict).
$ tx commit tx-20261224-00
committed 1 file(s)
```

A dangerous command is stopped before it runs:

```sh
$ tx exec tx-20261224-00 -- git push origin main
blocked: tier2 command requires explicit approval
  approve: tx exec tx-20261224-00 --approve <token> -- git push origin main
# exit code 2 — nothing was executed
```

Add `--json` to any command for a single JSON object on stdout:

```sh
$ tx status tx-20261224-00 --json
{"tx_id":"tx-20261224-00","status":"active","backend":"apfs","commands_executed":1,"changed_files":1}
```

> Place `--json` **before** the `--` separator in `tx exec`; everything after
> `--` is the command to run.

---

## Commands

| Command | Purpose |
|---|---|
| `tx begin <dir> [--policy <file>] [--backend auto\|apfs\|overlay\|worktree\|copy]` | Initialize a transaction, capture the base manifest, create the shadow workspace |
| `tx exec <tx-id> [--approve <token>] -- <cmd...>` | Classify, scrub env, run in the shadow, write a receipt |
| `tx checkpoint <tx-id> [--name <label>]` | Save a restore point of the shadow |
| `tx rollback <tx-id> [--to <cp-id\|base>]` | Restore the shadow to a checkpoint or the base state |
| `tx status <tx-id>` | Status, command count, changed-file count, backend |
| `tx diff <tx-id> [--stat]` | Diff the shadow against the base manifest |
| `tx commit <tx-id> [--dry-run] [--force]` | Apply shadow changes atomically to the host |
| `tx abort <tx-id>` | Remove the shadow, mark aborted, keep receipts |
| `tx receipt <tx-id> [--seq <n>]` | Read a recorded execution receipt |

`<tx-id>` is resolved against `./.agent-tx/`; it may also be a path to a
transaction directory.

---

## Policy (`policy.yaml`)

Pass `--policy <file>` to `tx begin` to set the policy for that transaction.
The file is snapshotted into the transaction, so `tx exec` is deterministic.
Without `--policy`, the built-in default is used:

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
    - "rm -rf /"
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

`cwd_rel` is the receipt's `cwd_rel` value; `tx exec` currently always runs at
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
	_ = binary.Write(&buf, binary.BigEndian, uint64(len(command)))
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

---

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success (or the child exited 0) |
| `1` | Internal / runtime error |
| `2` | Command blocked by the policy gate (tier 2 without approval) |
| `3` | `tx commit` blocked by a conflict (host changed after `tx begin`) |
| `4` | `tx exec` timed out |

For `tx exec`, a child's own non-zero exit code is propagated unchanged; the
receipt is authoritative.

---

## Receipts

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
- `stdout_path` / `stderr_path` are relative to the transaction directory.
- A blocked (tier-2) command still records a receipt with `decision: "blocked"`.
- Bump `schema_version` for any incompatible change — `ohgo` depends on it.

---

## Backends

`tx begin --backend auto` picks the first available backend in this order:

| Priority | Backend | Platform | Mechanism |
|---|---|---|---|
| 1 | `apfs` | macOS | CoW `clonefile`, falling back to copy |
| 2 | `overlay` | Linux | `overlayfs` mount (requires privileges) |
| 3 | `worktree` | any (clean git repo) | `git worktree add --detach HEAD` |
| 4 | `copy` | any | plain recursive copy |

`apfs`, `worktree`, and `copy` are covered by the integration suite.
`overlay` requires a Linux host with mount privileges; it is
**experimental/untested on macOS** and is not claimed as passing unless
actually executed on Linux (it is not exercised by the macOS benchmark runs).

---

## Architecture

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
```

---

## Storage

All state lives under the workspace's `.agent-tx/` (auto-added to
`.git/info/exclude` when the workspace is a git repository):

```
.agent-tx/
├── state.db                     # SQLite (WAL): transactions, receipt index
└── tx-<id>/
    ├── lock                     # exclusive lock for mutating commands
    ├── policy.yaml              # policy snapshot at `begin`
    ├── source                   # absolute path of the host workspace
    ├── base_manifest.json       # SHA-256 of every tracked file at `begin`
    ├── base/                    # pristine snapshot (copy/apfs backends)
    ├── shadow/                  # isolated workspace where commands run
    ├── checkpoints/<cp-id>.json # checkpoint metadata + manifest
    ├── checkpoints/<cp-id>/     # checkpoint snapshot
    └── receipts/<seq>.json | .stdout.log | .stderr.log
```

`base_manifest.json` and the receipt JSON files are the durable contract;
`state.db` is an index over them.

---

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
make install       # install tx to /usr/local/bin (override PREFIX=...)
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
experimental/untested unless the harness actually executes on Linux.

---

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT © 2026 PizenLabs. See [LICENSE](LICENSE).
