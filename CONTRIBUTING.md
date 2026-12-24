# Contributing to agent-tx

Thanks for your interest in improving `agent-tx`.

## Development setup

Requires Rust 1.89+ (see `rust-version` in `Cargo.toml`).

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

## Project layout

| Crate | Responsibility |
|---|---|
| `crates/tx-core` | manifest, diff/conflict detection, receipt schema, SQLite index, lock |
| `crates/tx-policy` | `policy.yaml` parsing, risk tiering, env scrubbing, approve token |
| `crates/tx-backend` | `WorkspaceBackend` trait + `copy`/`apfs`/`worktree`/`overlay` adapters |
| `crates/tx-cli` | `tx` binary: clap CLI, process supervisor, subcommands |

## Guidelines

- Keep the control/data boundary: decisions come from `policy.yaml`, file
  hashes, exit codes, and the approval token — never from heuristics or intent
  guessing.
- Keep workspace walks consistent with `git status`: git-tracked files must
  not be dropped by ignore rules, symlinks are never followed, and
  `.agent-tx/` stays excluded. Directory shadows must carry their own `.git`
  without exposing it to the manifest or commit.
- Any change to the CLI or `receipt.json` shape must bump the relevant
  `schema_version` and update `README.md` (plus `spec.md` and `CHANGELOG.md`
  when contracts or user-visible behavior change) so `ohgo` can stay in sync.
- Add or update tests covering the changed behavior. The four phase gates in
  `crates/tx-cli/tests/integration.rs` must stay green.
- Run `cargo clippy --all-targets -- -D warnings` and `cargo fmt` before
  opening a PR, or run `make check` (lint + test, what CI runs).

## Releasing

Cut releases from `main` with a clean working tree:

```sh
./scripts/release.sh patch   # or minor, major, or an explicit X.Y.Z
```

The script bumps the workspace version and internal dependency versions,
updates `Cargo.lock`, commits, creates an annotated `vX.Y.Z` tag, and pushes
the branch and tag atomically. Pushing the tag triggers
`.github/workflows/release.yml`, which verifies the tag matches the workspace
version, publishes the crates to crates.io, and creates the GitHub release.
The repository secret `CARGO_REGISTRY_TOKEN` must be configured.

## CI

Pull requests and pushes to `main` run the Linux gate in
`.github/workflows/ci.yml` (`fmt`, `clippy`, `msrv`, `test-linux`). Darwin
verification runs in `.github/workflows/macos.yml` weekly, on `main` pushes
that touch code, and via `workflow_dispatch`; macOS release binaries are
cross-compiled on Linux with `cargo-zigbuild`.

## License

By contributing, you agree that your contributions are licensed under the
MIT License (see [LICENSE](LICENSE)).
