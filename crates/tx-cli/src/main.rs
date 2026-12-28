//! `tx` — the agent-tx command-line interface.

mod commands;
mod ctx;
mod output;
mod supervisor;
mod txpaths;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use commands::{abort, begin, checkpoint, commit, diff, exec, gc, list, receipt, rollback, status};

#[derive(Parser)]
#[command(
    name = "tx",
    version,
    about = "Workspace transaction & policy gate",
    disable_help_subcommand = true
)]
struct Cli {
    /// Emit machine-readable JSON on stdout.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Single-shot begin → exec → summarize/commit/abort workflow.
    Run(RunArgs),
    /// Initialize a transaction: capture the base manifest and create the shadow workspace.
    Begin(BeginArgs),
    /// Classify, scrub, execute a command in the shadow workspace and write a receipt.
    Exec(ExecArgs),
    /// Save a restore point of the shadow workspace.
    Checkpoint(CheckpointArgs),
    /// Restore the shadow workspace to a checkpoint or the base state.
    Rollback(RollbackArgs),
    /// Report transaction status.
    Status(StatusArgs),
    /// Diff the shadow workspace against the base manifest.
    Diff(DiffArgs),
    /// Apply shadow changes to the host workspace, refusing on conflict.
    Commit(CommitArgs),
    /// Discard the shadow workspace and mark the transaction aborted.
    Abort(AbortArgs),
    /// Read a recorded execution receipt.
    Receipt(ReceiptArgs),
    /// List transactions in this workspace.
    List(ListArgs),
    /// Reclaim shadow payloads for terminal (and explicitly forced stale pending) transactions.
    #[command(alias = "prune")]
    Gc(GcArgs),
}

#[derive(clap::Args)]
struct RunArgs {
    /// Automatically commit the shadow changes on clean success (when conflict-free).
    #[arg(long)]
    auto_commit: bool,

    /// Always abort after execution, even on clean success (for CI / PR grading).
    #[arg(long)]
    ephemeral: bool,

    /// Policy file to use (defaults to the built-in policy).
    #[arg(long, value_name = "FILE")]
    policy: Option<PathBuf>,

    /// Isolation backend: auto, apfs, overlay, worktree or copy.
    #[arg(long, value_name = "BACKEND", default_value = "auto")]
    backend: String,

    /// Override the policy timeout for this run, in seconds.
    #[arg(long, value_name = "SECONDS")]
    timeout_sec: Option<u64>,

    /// Optional task/window association recorded on the transaction.
    #[arg(long, value_name = "ID")]
    task: Option<String>,

    /// Optional owner association recorded on the transaction.
    #[arg(long, value_name = "NAME")]
    owner: Option<String>,

    /// The command to run. Everything after `--` is taken verbatim.
    #[arg(
        value_name = "CMD",
        num_args = 1..,
        required = true,
        allow_hyphen_values = true,
        trailing_var_arg = true
    )]
    command: Vec<String>,
}

#[derive(clap::Args)]
struct BeginArgs {
    /// Workspace directory to transact on (defaults to the current directory).
    #[arg(value_name = "DIR", default_value = ".")]
    dir: PathBuf,

    /// Policy file to use (defaults to the built-in policy).
    #[arg(long, value_name = "FILE")]
    policy: Option<PathBuf>,

    /// Isolation backend: auto, apfs, overlay, worktree or copy.
    #[arg(long, value_name = "BACKEND", default_value = "auto")]
    backend: String,

    /// Optional task/window association recorded on the transaction.
    #[arg(long, value_name = "ID")]
    task: Option<String>,

    /// Optional owner association recorded on the transaction.
    #[arg(long, value_name = "NAME")]
    owner: Option<String>,
}

#[derive(clap::Args)]
struct ExecArgs {
    /// Transaction id (or path to its directory).
    #[arg(value_name = "TX_ID")]
    tx_id: String,

    /// Approval token for a tier-2 command (canonical SHA-256 frame over tx_id, cwd_rel and argv).
    #[arg(long, value_name = "TOKEN")]
    approve: Option<String>,

    /// The command to run. Everything after `--` is taken verbatim.
    #[arg(
        value_name = "CMD",
        num_args = 1..,
        required = true,
        allow_hyphen_values = true,
        trailing_var_arg = true
    )]
    command: Vec<String>,
}

#[derive(clap::Args)]
struct CheckpointArgs {
    #[arg(value_name = "TX_ID")]
    tx_id: String,

    /// Human-readable label for the checkpoint.
    #[arg(long, value_name = "LABEL")]
    name: Option<String>,
}

#[derive(clap::Args)]
struct RollbackArgs {
    #[arg(value_name = "TX_ID")]
    tx_id: String,

    /// Checkpoint id to restore, or `base` for the original state.
    #[arg(long, value_name = "CP_ID|base", default_value = "base")]
    to: String,
}

#[derive(clap::Args)]
struct StatusArgs {
    #[arg(value_name = "TX_ID")]
    tx_id: String,
}

#[derive(clap::Args)]
struct DiffArgs {
    #[arg(value_name = "TX_ID")]
    tx_id: String,

    /// Print counts only.
    #[arg(long)]
    stat: bool,
}

#[derive(clap::Args)]
struct CommitArgs {
    #[arg(value_name = "TX_ID")]
    tx_id: String,

    /// Report the plan without applying it.
    #[arg(long)]
    dry_run: bool,

    /// Overwrite concurrent host changes with shadow changes.
    #[arg(long)]
    force: bool,
}

#[derive(clap::Args)]
struct AbortArgs {
    #[arg(value_name = "TX_ID")]
    tx_id: String,
}

#[derive(clap::Args)]
struct ReceiptArgs {
    #[arg(value_name = "TX_ID")]
    tx_id: String,

    /// Receipt sequence number (defaults to the latest).
    #[arg(long, value_name = "N")]
    seq: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum ListState {
    #[value(alias = "active")]
    Pending,
    Committed,
    Aborted,
    All,
}

#[derive(clap::Args)]
struct ListArgs {
    /// Workspace directory (defaults to the current directory).
    #[arg(value_name = "DIR", default_value = ".")]
    dir: PathBuf,

    /// Filter by transaction state (default: all).
    #[arg(long, value_enum, default_value = "all")]
    state: ListState,
}

#[derive(clap::Args)]
struct GcArgs {
    /// Workspace directory (defaults to the current directory).
    #[arg(value_name = "DIR", default_value = ".")]
    dir: PathBuf,

    /// Report what would be reclaimed without deleting anything.
    #[arg(long)]
    dry_run: bool,

    /// Reclaim stale pending transactions older than this duration
    /// (e.g. 30m, 24h, 7d, or seconds).
    #[arg(long, visible_alias = "ttl", value_name = "DURATION")]
    older_than: Option<String>,

    /// Opt in to reclaiming pending transactions (with --older-than).
    #[arg(long)]
    pending: bool,

    /// Explicitly allow reclaiming pending transactions (all ages if
    /// --older-than is omitted).
    #[arg(long)]
    force: bool,
}

fn main() {
    let code = match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            // Errors are human-formatted on stderr; the JSON contract caller
            // already got its structured failure via each command's output.
            eprintln!("error: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run(cli: Cli) -> anyhow::Result<i32> {
    match cli.command {
        Command::Run(a) => commands::run::run(&a, cli.json),
        Command::Begin(a) => begin::run(&a, cli.json),
        Command::Exec(a) => exec::run(&a, cli.json),
        Command::Checkpoint(a) => checkpoint::run(&a, cli.json),
        Command::Rollback(a) => rollback::run(&a, cli.json),
        Command::Status(a) => status::run(&a, cli.json),
        Command::Diff(a) => diff::run(&a, cli.json),
        Command::Commit(a) => commit::run(&a, cli.json),
        Command::Abort(a) => abort::run(&a, cli.json),
        Command::Receipt(a) => receipt::run(&a, cli.json),
        Command::List(a) => list::run(&a, cli.json),
        Command::Gc(a) => gc::run(&a, cli.json),
    }
}
