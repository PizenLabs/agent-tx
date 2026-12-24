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
- Any change to the CLI or `receipt.json` shape must bump the relevant
  `schema_version` and update `README.md` so `ohgo` (Go) can stay in sync.
- Add or update tests covering the changed behavior. The four phase gates in
  `crates/tx-cli/tests/integration.rs` must stay green.
- Run `cargo clippy --all-targets -- -D warnings` and `cargo fmt` before
  opening a PR.

## License

By contributing, you agree that your contributions are licensed under the
MIT License (see [LICENSE](LICENSE)).
