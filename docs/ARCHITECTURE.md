# Architecture deep dive

This document explains how `agent-tx` is put together: the crate boundaries,
the on-disk contracts, the execution and commit protocols, and the invariants
that keep host bytes safe. For user-facing usage and the CLI reference, see the
[README](../README.md).

## Contents

- [Design invariants](#design-invariants)
- [Crate graph](#crate-graph)
- [Transaction lifecycle](#transaction-lifecycle)
- [On-disk layout and authority](#on-disk-layout-and-authority)
- [Core data model](#core-data-model)
- [Workspace scanning and exclusions](#workspace-scanning-and-exclusions)
- [Shadow backends](#shadow-backends)
- [Policy gate](#policy-gate)
- [Process supervisor](#process-supervisor)
- [Commit protocol](#commit-protocol)
- [`tx run` orchestration](#tx-run-orchestration)
- [Concurrency and failure model](#concurrency-and-failure-model)
- [Testing map](#testing-map)
- [Extension points and contracts to preserve](#extension-points-and-contracts-to-preserve)

## Design invariants

1. **Transactions, not VMs.** Agent work happens in a shadow workspace. The
   host workspace is only mutated by `tx commit`, never by `tx exec`,
   `tx checkpoint`, `tx rollback`, `tx diff`, `tx status`, or `tx abort`.
2. **Deterministic control plane.** Decisions come from `policy.yaml`, SHA-256
   manifests, exit codes, and the approval token. There is no model, planner,
   or intent guessing anywhere in the decision path.
3. **Human at the boundary.** Tier 0 runs, Tier 1 runs and is flagged, Tier 2
   requires an explicit approval token, and a conflicting commit is refused.
4. **Receipt-first contracts.** Every execution produces a durable receipt
   (`receipts/<seq>.json`, `schema_version: 1`). Receipts and manifests are the
   durable JSON contract; the SQLite index is only an index over them.
5. **Host preservation on conflict.** A commit whose targets changed on the
   host after `begin` exits `3` without overwriting host bytes unless `--force`
   is passed.
6. **Hard control/data boundary.** `tx-core` knows nothing about policy or
   process execution; `tx-policy` and `tx-backend` depend only on `tx-core`;
   `tx-cli` is the only crate that composes them and spawns processes.

## Crate graph

```mermaid
flowchart BT
    core[tx-core]
    policy[tx-policy]
    backend[tx-backend]
    cli[tx-cli / tx binary]

    policy --> core
    backend --> core
    cli --> core
    cli --> policy
    cli --> backend
```

| Crate | Modules | Responsibility |
|---|---|---|
| `tx-core` | `manifest`, `receipt`, `store`, `lock`, `fsutil` | Workspace manifest hashing and diffing, receipt schema, SQLite transaction index, advisory transaction lock, workspace walk and exclusion rules |
| `tx-policy` | `policy`, `classify`, `env` | `policy.yaml` model and defaults, risk-tier classification, approval-token framing, environment scrubbing |
| `tx-backend` | `lib`, `copy`, `apfs`, `worktree`, `overlay`, `util` | `WorkspaceBackend` trait and shadow-workspace adapters |
| `tx-cli` | `main`, `ctx`, `txpaths`, `supervisor`, `output`, `commands/*` | clap CLI, transaction context loading, process supervisor, subcommand handlers |

Dependency direction is strictly downward: no crate below `tx-cli` depends on
`tx-cli`, and `tx-policy` / `tx-backend` do not depend on each other.

## Transaction lifecycle

```mermaid
stateDiagram-v2
    [*] --> active: tx begin
    active --> active: exec / checkpoint / rollback / diff / status
    active --> committed: tx commit (clean, or --force)
    active --> aborted: tx abort / tx run failure, ephemeral, or empty run
    committed --> [*]
    aborted --> [*]
```

- `active`: mutable shadow workspace; all mutating commands require the
  transaction lock.
- `committed`: shadow changes applied to the host; the shadow has been
  cleaned up. Further `exec`/`commit`/`abort` on the transaction fail because
  it is no longer active (`abort` reports "already committed").
- `aborted`: shadow and snapshots removed, status recorded, receipts retained
  for audit. Repeating `tx abort` on an already-aborted transaction is a no-op
  that succeeds.

A full transaction is a small state machine over `.agent-tx/tx-<id>/` plus one
row in `state.db`. Every command reloads the transaction from disk through
`TxContext::load` (`crates/tx-cli/src/ctx.rs`), which resolves paths, reads the
index record, loads the snapshotted policy and base manifest, and instantiates
the recorded backend by name.

## On-disk layout and authority

State lives under `<workspace>/.agent-tx/`. `tx begin` attempts to add
`/.agent-tx/` to `.git/info/exclude` **before** creating the directory so a
`worktree` backend's clean-repository precondition is not broken by our own
state directory.

```text
.agent-tx/
├── state.db                       # SQLite (WAL) index: transactions, receipts
└── tx-<id>/
    ├── lock                       # flock held by mutating commands
    ├── policy.yaml                # policy snapshot
    ├── source                     # absolute path of the host workspace
    ├── meta.json                  # lifecycle summary + task/owner (survives gc)
    ├── base_manifest.json         # manifest at begin (tracked files + internal symlinks)
    ├── base/                      # begin snapshot (copy, apfs)
    ├── shadow/                    # isolated workspace
    ├── cache/                     # manifest hash cache (mtime/ctime/size/inode)
    ├── checkpoints/
    │   ├── <cp-id>.json           # metadata + manifest
    │   └── <cp-id>/               # snapshot directory
    ├── receipts/
    │   ├── <seq>.json             # receipt contract (schema_version: 1)
    │   ├── <seq>.stdout.log
    │   └── <seq>.stderr.log
    └── commit-work-<pid>/         # transient staging + backups during commit
```

Authority is deliberately split:

| Artifact | Role | Source of truth for |
|---|---|---|
| `base_manifest.json` | JSON snapshot | Base state of the host at `begin`; conflict baseline |
| `receipts/<seq>.json` | JSON | What ran, policy decision, exit code, timing, net file changes |
| `checkpoints/<cp-id>.json` | JSON | Checkpoint manifest used to verify a rollback |
| `state.db` | SQLite index | Transaction status/directory/backend and receipt sequence |
| `shadow/`, `base/`, checkpoint dirs | Files | Actual shadow contents and snapshots |
| `lock` | Lock file | Mutual exclusion for mutating commands |

**Transaction IDs and resolution.** `tx begin` generates `tx-YYYYMMDD-NN` using
the local date and allocates it with an atomic `create_dir` loop, incrementing
`NN` on `AlreadyExists`, so concurrent `begin` calls never share a directory.
`TxPaths::resolve` maps a bare ID either directly to `.agent-tx/<id>` or, if
that directory is absent but `state.db` exists, to the directory recorded in
the index. The `source` marker stores the canonical host workspace path so
later commands work from any working directory.

**Path-like IDs.** `TxPaths::resolve` also accepts a filesystem path, but
`TxContext::load` currently fetches the index record using the raw `tx_id`
string. Bare transaction IDs (e.g. `tx-20261224-00`) are the supported form
for all commands today.

## Core data model

### Manifests and diffs

`tx-core::manifest` defines the canonical model:

```rust
pub struct FileEntry { pub sha256: String, pub size: u64 }
pub struct SymlinkEntry { pub target: String }

pub struct Manifest {
    pub schema_version: u32,               // currently 1
    pub files: BTreeMap<String, FileEntry>,     // sorted regular files
    pub symlinks: BTreeMap<String, SymlinkEntry>, // safe workspace-internal links
}
```

`Manifest::from_dir(root, excludes, max_file_bytes)` walks the workspace via
`fsutil::collect_files`, skips files larger than `max_file_bytes`, hashes each
regular file with SHA-256, and stores it in the sorted map. `diff_manifests`
compares a base manifest to a newer one and emits sorted `FileChange` entries:

| `op` | When | `sha256_before` / `sha256_after` |
|---|---|---|
| `add` | Present only in the newer manifest | `None` / `Some` |
| `modify` | Present in both, different SHA-256 | `Some` / `Some` |
| `delete` | Present only in the base | `Some` / `None` |

Three manifests appear during a transaction:

| Manifest | Built from | Used for |
|---|---|---|
| `base_manifest` | Host at `begin` (persisted) | Cumulative diff, commit plan, conflict baseline |
| `shadow_manifest` | `shadow/` at a point in time | Per-command `changed_files`, `tx status`/`diff`, commit source |
| `host_manifest` | Host at commit time | Conflict detection and post-staging race recheck |

### Receipts

`tx-core::receipt::Receipt` is the JSON contract shared with `ohgo`. Required
fields: `schema_version`, `tx_id`, `seq`, `backend`, `command`, `cwd_rel`,
`risk_tier`, `decision`, `exit_code`, `timed_out`, `duration_ms`,
`changed_files`, `stdout_path`, `stderr_path`, `truncated`.

- `exec` computes `changed_files` as the net manifest diff of `shadow/` before
  and after that single command — not the cumulative transaction diff.
- A blocked Tier-2 command still writes a receipt (`decision: "blocked"`,
  `exit_code: 2`, empty log paths) and advances `seq`.
- A timeout records `timed_out: true`, `exit_code: -1` in the receipt, while
  the CLI exits `4`.
- A signal-terminated child records `128 + signal` on Unix.
- `stdout_path` / `stderr_path` are relative to the transaction directory.

### SQLite index

`tx-core::store::TxStore` owns `.agent-tx/state.db`:

```sql
CREATE TABLE transactions (
    id          TEXT PRIMARY KEY,
    dir         TEXT NOT NULL,
    status      TEXT NOT NULL,   -- active | committed | aborted
    backend     TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE TABLE receipts (
    tx_id      TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    json_path  TEXT NOT NULL,
    PRIMARY KEY (tx_id, seq)
);
```

Concurrency details:

- WAL journal mode with `synchronous = NORMAL`; a 10-second `busy_timeout`.
- Opening a fresh database races on the one-time WAL transition and schema
  creation: `PRAGMA journal_mode` can return `SQLITE_BUSY` without honouring
  the busy handler. `TxStore::open` retries the whole initialization with
  bounded backoff (up to 15 seconds) on `DatabaseBusy`/`DatabaseLocked`, so
  parallel `tx begin` / `tx exec` processes do not fail spuriously.
- `next_seq` is `MAX(seq) + 1` (or `1`); callers hold the transaction lock
  while allocating and writing a receipt, so sequence allocation is serialized
  per transaction.
- `receipt_count` counts receipts, including blocked attempts; `tx status`
  reports it as `commands_executed`.

### Transaction lock

`tx-core::lock::TxLock` takes an exclusive non-blocking `flock`-style lock on
`tx-<id>/lock` via `File::try_lock`. Mutating commands (`exec`, `checkpoint`,
`rollback`, `commit`, `abort`) acquire it for the duration of the operation;
a second concurrent mutator fails immediately with
`transaction ... is locked by another process`. Read-only commands (`status`,
`diff`, `receipt`) do not take the lock.

## Workspace scanning and exclusions

`fsutil::collect_entries(root, excludes)` is the single scanner used for
base manifests, shadow manifests, host manifests, directory copies, and
checkpoints (with empty excludes for snapshots); `collect_manifest_entries`
adds the manifest-only `.git` default. Its behavior is intentionally aligned
with `git status`:

- Uses `ignore::WalkBuilder` with hidden files **included**, `.gitignore` and
  `.git/info/exclude` and global git excludes enabled, parent-directory ignore
  files disabled, symlink following disabled, and `require_git(false)`.
- `filter_entry` applies the precompiled exclusion matchers to every entry
  before descending.
- Regular files and workspace-internal symlinks are returned. Symlinks are
  never followed; absolute or lexically escaping targets are skipped.
- `node_modules/` and `target/` are implicit heavy defaults (and `.git/` for
  manifests). Heavy-directory policy globs are delegated to those defaults so
  git-tracked assets beneath them survive; other explicit policy excludes win
  even over tracked files.
- If the root contains a `.git` directory or file, `git ls-files -z` is run
  and tracked entries that the ignore walker dropped are merged back in (both
  regular files and safe symlinks). Git never ignores tracked files, but the
  ignore walker has no index; without this merge a tracked file matching a
  global exclude would vanish from the base manifest and from the shadow,
  turning into a spurious delete at commit.

`is_excluded(rel, excludes)` semantics:

1. `.agent-tx` (and anything under it) is always excluded, independent of
   policy, because the transaction state lives inside the workspace and would
   otherwise recurse into its own shadows and receipts.
2. A matrix entry ending in `/**` or a literal without wildcards is treated as
   a **directory segment prefix**: `node_modules/**` matches both
   `node_modules/...` and `a/node_modules/...`, but not `src/node_modules_helper`
   or `targets/out.bin`. Matching is on component boundaries, not substrings.
3. Remaining wildcard globs are compiled with `globset`.

`Manifest::from_dir` applies `workspace.max_file_bytes` after collection, so
oversized files are omitted from manifests, diffs, and commits, though
directory backends may still place them in `shadow/`.

## Shadow backends

`tx-backend` defines the isolation contract:

```rust
pub trait WorkspaceBackend {
    fn name(&self) -> &'static str;
    fn prepare(&self, source: &Path, shadow: &Path, excludes: &[String]) -> Result<()>;
    fn checkpoint(&self, shadow: &Path, cp_dir: &Path) -> Result<()>;
    fn rollback(&self, shadow: &Path, target_dir: &Path) -> Result<()>;
    fn cleanup(&self, shadow: &Path) -> Result<()>;
    fn restore_base(&self, shadow: &Path, base_dir: &Path) -> Result<()> {
        self.rollback(shadow, base_dir)
    }
}
```

`prepare` and `cleanup` are adapter-specific; checkpoint/rollback are
directory snapshots for every adapter, with the worktree and overlay variants
respecting their own base identity.

### Backend selection

`auto_candidates(source)` returns the platform order and `begin` keeps the
first candidate whose `prepare` succeeds (cleaning up the failed attempt
first):

| Platform | Candidate order |
|---|---|
| macOS | `apfs`, `worktree` if source is a clean git repo, `copy` |
| Linux | `overlay`, `worktree` if source is a clean git repo, `copy` |
| other Unix | `worktree` if clean git repo, `copy` |

A clean git repo (`WorktreeBackend::is_clean_repo`) requires `git rev-parse
--git-dir` and `git rev-parse --verify HEAD` to succeed and
`git status --porcelain` to be empty. Explicit `--backend <name>` bypasses the
candidate list and fails with exit `1` if `prepare` fails.

### Adapter mechanics

| Backend | `prepare` | Checkpoint / rollback | Base restore | Cleanup |
|---|---|---|---|---|
| `copy` | Recursive copy (and safe internal symlinks) with CoW/reflink attempt + plain-copy fallback | Clone/copy / clear + copy from snapshot | From `base/` snapshot | Remove `shadow/` |
| `apfs` | Same as `copy`, using `clonefile(2)` on macOS and `FICLONE` on Linux with plain-copy fallback | Same as `copy` with CoW cloning | From `base/` snapshot | Remove `shadow/` |
| `worktree` | `git worktree add --detach <shadow> HEAD`; requires clean repo | Snapshot working tree excluding `.git`; rollback syncs files while preserving `.git` pointer | `git reset --hard HEAD` + `git clean -fd` | `git worktree remove --force`, fallback `remove_dir_all` |
| `overlay` | Linux only: `mount -t overlay` with source as lowerdir, transaction-local upper/work dirs, records `overlay-lower` marker | Snapshot merged view; rollback rewrites upper with copies and char-device whiteouts | Clear upper layer | `umount`, remove upper/work/marker/shadow |

Linux `overlay` is experimental and not exercised by the test suite on
non-Linux development machines; non-Linux builds return an error from `prepare`.

### The `.git` boundary

Under the default policy `.git/**` is excluded from manifests and commits, but
`begin` filters `.git` entries out of the exclude list passed to
`backend.prepare` (`tree_excludes`). Directory backends (`copy`, `apfs`) then
carry the repository-local `.git` into the shadow, so a `git` command executed
in the shadow resolves to the shadow's own repository instead of walking up
into the source repo and mutating host git state. `.agent-tx/` remains
excluded everywhere. `worktree` has its own worktree registration. Shadow-side
`.git` changes are never part of a manifest, diff, or commit.

`begin` also creates a pristine `base/` snapshot only for `copy` and `apfs`;
`worktree` restores from `HEAD` and `overlay` restores by clearing its upper
layer. Directory snapshots and manifest walks preserve safe internal symlinks
and recreate parent directories on demand, but do not preserve empty
directories. Symlink writes are validated lexically: parent components are
never symlinks, leaf symlinks are only replaced when tracked in both base and
host, and staging uses temp symlink + `rename`.

### Checkpoint and rollback verification

`tx checkpoint` snapshots the shadow into `checkpoints/<cp-id>/` (or a
sanitized `--name`) and writes a metadata JSON containing the checkpoint's
manifest. `tx rollback` restores from a checkpoint or base, then rebuilds the
shadow manifest and compares it to the expected manifest (the base manifest,
or the checkpoint metadata's manifest). A mismatch fails with
`rollback verification failed`, so backups are checked by hash rather than
assumed.

## Policy gate

`tx-policy::Policy` is parsed from YAML with a required `schema_version: 1`.
The policy file is copied into `tx-<id>/policy.yaml` at `begin`; without
`--policy`, the built-in `DEFAULT_POLICY_YAML` is snapshotted. With
`--timeout-sec`, `begin` parses the policy, clamps the timeout to at least 1,
and serializes the resulting policy back to YAML; otherwise the original file
bytes are preserved verbatim in the snapshot. Later commands only ever read the
snapshot, so changing the source policy file mid-transaction has no effect.

### Classification

`classify_command(policy, argv)` joins argv with single spaces and tests each
pattern case-insensitively as a regex (`(?i)<pattern>`). Tier-2 patterns are
checked before Tier-1; no match means Tier 0. If a pattern is not valid regex,
it falls back to a lowercase substring search, so malformed patterns degrade
rather than crash. Because matching is over the joined string, a pattern such
as `git push` catches arguments and compound `sh -c` scripts; the default
Tier-2 `rm` regex is intentionally root-targeted so benign `/tmp` cleanup does
not escalate.

### Approval token

For Tier 2, `exec` computes the expected token and compares it to `--approve`
with exact string equality. The token is SHA-256 hex over:

```text
"agent-tx.approve.v2\0"
u64_be(len(tx_id))    || tx_id
u64_be(len(cwd_rel))  || cwd_rel
u64_be(argc)
for each argv element: u64_be(len(arg)) || arg
```

`cwd_rel` is `"."` (`EXEC_CWD_REL` in `commands/exec.rs`), matching the receipt
field. Length prefixes plus `argc` make the frame unambiguous across argument
and field boundaries. Tokens are never stored; they are derived on demand.
Any incompatible framing change must bump the domain suffix and update `ohgo`
in lockstep.

### Environment scrubbing

`scrub_env` is a deny-list over the inherited environment: remove any variable
whose name starts with a `scrub_prefixes` entry unless the exact name is in
`allow_keys` (which wins). `exec` scrubs `std::env::vars()` with the
snapshotted policy, then appends `PWD=<absolute shadow path>` so the child sees
the shadow as its working directory. The supervisor starts from `env_clear()`
and applies only the scrubbed environment.

## Process supervisor

`tx-cli::supervisor::run_command` executes a command in the shadow root with:

- stdin from `/dev/null`, stdout/stderr piped.
- Its own process group: `process_group(0)` in the child before `exec` **and**
  a parent-side `setpgid(pid, pid)` after spawn to close the fork/exec race.
- A 2 ms `try_wait` poll loop enforcing `limits.timeout_sec`.
- On timeout: `SIGKILL` to the whole group (`kill(-pgid, SIGKILL)`) plus the
  leader as a fallback, bounded reaping (5 s grace) with repeated group kills,
  then a final group sweep.
- Dedicated reader threads per stream. Each stream keeps at most
  `limits.max_output_bytes`, continues draining and discarding beyond the cap,
  and records `truncated`. This prevents a noisy child from blocking on a full
  pipe and keeps truncation observable.
- Bounded drain: after the direct child exits, readers get a 750 ms grace
  period. If pipes remain open (a surviving grandchild inherited them), the
  group is killed and readers get another grace period; a still-blocked reader
  is abandoned rather than hanging the transaction. Captured bytes are kept.
- Exit-code mapping: child exit code as-is; signal death `128 + signal` on
  Unix; timeout `-1` in the receipt with CLI exit code `4`.

`exec` writes stdout/stderr logs and the receipt after the supervisor returns,
computes the per-command manifest diff on either side of the run, and records
the receipt in SQLite. A Tier-2 block skips the supervisor entirely and writes
a blocked receipt.

## Commit protocol

`commands/commit.rs` is the only code path that mutates the host. It is staged
and conservative.

### Conflict predicate

A path is a conflict when it changed in **both** the shadow and the host
relative to the base manifest, and the two results differ:

```text
shadow_changed(path) && host_changed(path) && !shadow_equivalent_host(path)
```

- `shadow_changed` / `host_changed`: entry is added, deleted, or has a
  different SHA-256 compared to `base_manifest`.
- `shadow_equivalent_host`: both sides have the same SHA-256, or both deleted.
  Identical concurrent edits are therefore not conflicts.
- A path changed only on one side is not a conflict; the shadow-side change is
  applied (host-side-only changes are not part of the shadow diff).

### Phases

1. **Load and lock.** Resolve the transaction, verify it is active, acquire the
   exclusive transaction lock.
2. **Diff and conflict check.** Build shadow and host manifests. If `--dry-run`,
   return the plan (`would_apply`, `conflicts`) with exit `0` and touch
   nothing. If conflicts exist and `--force` is not set, return exit `3` with
   the conflicting paths and touch nothing.
3. **Validate targets (before mutation).**
   - `safe_rel_path` rejects absolute paths, `..`, roots, prefixes, and empty
     paths.
   - `validate_target` checks every existing path component under the source
     root: no symlink components, non-leaf components must be directories, and
     an existing leaf must be a regular file.
   - `check_parent_writable` walks up to the nearest existing ancestor and
     checks `W_OK | X_OK`.
   - For adds/modifies, the shadow source must be a regular file.
4. **Stage and back up.** Copy new shadow contents into
   `tx-<id>/commit-work-<pid>/stage/` and existing host targets into
   `.../backup/`. The work directory lives under the transaction (same
   filesystem as the workspace). Any error here removes the work dir and
   leaves the host untouched.
5. **Narrow the race.** Re-walk the host manifest after staging. For every
   target, compare the current host entry to the snapshot captured in phase 2;
   any difference (unless `--force`) removes the work dir and returns exit `3`
   with `applied: 0`.
6. **Apply with per-file CAS.** For each target:
   - Unless `--force`, re-check the file still matches the phase-2 host
     snapshot (`host_matches_snapshot`).
   - Create missing parent directories, recording those actually created.
   - Add/modify: write a temporary file in the destination directory and
     `rename` it over the target (atomic per file), so readers never see a
     half-written file.
   - Delete: remove the existing file if present.
   - Record each applied operation with its backup and created directories.
7. **Failure handling.** If a per-file CAS conflict appears mid-apply, or any
   apply operation fails, restore applied files in reverse order from backups,
   remove added files, and remove created directories. If restoration itself
   fails, the error reports the backup location (`commit-work-<pid>/backup`).
8. **Finalize.** Set the transaction status to `committed` in SQLite. If that
   update fails, roll the host back from backups and report the backup
   location. On success, remove the work directory and clean up the shadow via
   the backend. `forced` is reported when conflicts existed and `--force` was
   used.

`tx commit` is therefore conflict-safe and atomic per file, with an
all-or-nothing rollback on handled failures. It is **not** distributed across
hosts and not crash-atomic across a process kill mid-apply: a `SIGKILL` between
file replacements can leave a partially applied set with backups under
`commit-work-<pid>/`. Normal error paths roll back.

## `tx run` orchestration

`tx run` is a thin composition over `begin`, `exec`, `commit`, and `abort`; it
adds no isolation or policy semantics. It always starts by calling
`begin_transaction` on the current directory, passing `--policy`, `--backend`,
and `--timeout-sec`.

After `exec`:

| Condition | Action | Reported `status` | Exit code |
|---|---|---|---|
| Child failed (`exit != 0`) | Abort shadow | `aborted` | Child exit code |
| `--ephemeral` set | Abort shadow even on success | `aborted` | Child exit code (0 on success) |
| Clean success, no changed files | Abort empty shadow, keep receipt | `clean` | `0` |
| Clean success, changes, conflict present | Leave transaction active | `conflict` | `3` |
| Clean success, changes, `--auto-commit` | Commit | `committed` | `0` (or `3` on conflict) |
| Clean success, changes, interactive TTY, no `--json` | Prompt `[y/N]`; only `y`/`yes` commits | `committed` or `active` | `0` (or `3` on conflict) |
| Clean success, changes, non-interactive without `--auto-commit` | Leave transaction active | `active` | `0` |
| Blocked Tier 2 outcome (`exit_code: 2`) | Treat as failed run and abort shadow | `aborted` | `2` |
| Timeout | `exec` returns `4`, treated as failure (exit `4`) | `aborted` | `4` |

Behavioral details:

- Non-JSON mode forwards captured child stdout/stderr (ensuring a trailing
  newline), then prints the one-line impact summary or interactive prompt.
- `--json` prints **only** the receipt object (`schema_version: 1`) on stdout;
  child output, prompt, and summary are suppressed. A conflict leaves the
  transaction active and is not encoded inside the receipt, so callers inspect
  `tx status` or `tx commit --dry-run --json`.
- Fast paths avoid a host manifest walk for failed, ephemeral, and no-change
  runs.
- `tx run` calls `exec::execute` without an approval token, so a Tier-2 command
  is always blocked rather than auto-approved.
- An error from `exec::execute` triggers an abort attempt before the error is
  propagated.

## Concurrency and failure model

- **Per-transaction mutators** are serialized by the advisory lock. Attempts
  to run two mutating commands on the same transaction concurrently fail fast
  rather than block.
- **Independent transactions** can run concurrently. `tx begin` allocation is
  race-safe via atomic `mkdir`; SQLite initialization retries around WAL
  creation; WAL allows concurrent readers with a single writer.
- **Manifest writes** are direct writes to transaction-local JSON files; they
  are not fsynced or atomically renamed. A crash during `begin` can leave a
  transaction directory without a complete index row; such a directory is
  inert unless registered.
- **Shadow isolation** means an agent cannot corrupt the host except by
  intentionally targeting absolute paths outside the shadow; the supervisor
  constrains resources (timeout and output caps) but is not a filesystem jail.
- **Commit** validates and stages before writing, rechecks host content before
  applying, and rolls back handled failures. Hard process death mid-apply can
  leave partial host changes and a `commit-work-<pid>/` directory containing
  backups for manual recovery.
- **Abort** is idempotent for aborted transactions; committed transactions
  cannot be aborted.

## Testing map

- **Unit tests** live beside modules: exclusion/glob semantics and git-tracked
  file retention (`tx-core/src/fsutil.rs`), classification and approval-token
  golden vectors (`tx-policy/src/classify.rs`), env scrubbing
  (`tx-policy/src/env.rs`), date/checkpoint-id helpers (`tx-cli/src/commands/common.rs`).
- **Integration gates** (`crates/tx-cli/tests/integration.rs`): shadow
  isolation, timeout + env scrubbing, policy blocking/approval + rollback, and
  conflict-safe commit; plus `tx run` auto-commit/JSON, ephemeral/failure abort,
  timeout override, conflict preservation, and worktree round-trip.
- **Contract tests** (`crates/tx-cli/tests/contract.rs`): golden receipt JSON,
  exit codes `0–4` and child propagation, `status`/`diff --json`, nested
  excludes/symlinks/`max_file_bytes`, symlink-safe commit, concurrent SQLite
  access, active-transaction locking, approval-token canonicality and legacy
  rejection, permission failures leaving the host untouched, noisy-output
  draining, and process-group grandchild kills.

Test names and assertions are the precise source of truth for current
behavior; update them with any contract change.

## Extension points and contracts to preserve

- **Listing/GC:** `tx list` is read-only and ordered by `(created_at, id)`;
  `tx gc` preserves `receipts/`, `meta.json`, `base_manifest.json`,
  `policy.yaml`, and `source`, and only reclaims pending payloads with an
  explicit opt-in/`--force` (TTL-gated). Reclaimed pending transactions are
  marked `aborted` under the transaction lock.
- **Manifest cache:** `cache/shadow-manifest.json` is keyed by canonical root
  and file size/mtime/ctime/inode/dev. Read commands may reuse it; `tx commit`
  and its dry-run always bypass it and rehash both sides before conflict
  detection.
- **New backend:** implement `WorkspaceBackend`, add it to `backend_by_name`
  and (if appropriate) `auto_candidates`. Document whether it keeps a `base/`
  snapshot or restores from an intrinsic base; update the `begin` logic that
  creates `base/` for directory-snapshot backends. Add integration coverage.
- **New policy field:** add it with a serde default so existing policy files
  still parse, apply it in the right crate (policy parsing in `tx-policy`,
  enforcement wherever the effect lives), and update the default policy and
  README. Bump `schema_version` only for incompatible changes.
- **Receipt or JSON changes:** incompatible changes bump `schema_version` and
  require lockstep updates in `ohgo` and the golden contract tests. Additive
  fields should be optional or serde-defaulted for consumers.
- **Approval-token changes:** bump the domain suffix
  (`agent-tx.approve.v2`), update the Go implementation and golden test vector
  in lockstep, and keep the old token rejected (no fallback).
- **Filesystem invariants:** keep workspace walks consistent with `git status`
  (tracked files survive ignore rules, symlinks are never followed,
  `.agent-tx/` is always excluded), and keep directory shadows carrying their
  own `.git` while excluding it from manifests and commits.
