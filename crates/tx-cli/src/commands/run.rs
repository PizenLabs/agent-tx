//! `tx run` — single-shot begin → exec → summarize/commit/abort workflow.
//!
//! This is a thin composition over the low-level commands; it adds no new
//! isolation or policy semantics. `--json` emits exactly the `receipt.json`
//! object (`schema_version: 1`) and nothing else on stdout.

use std::io::{IsTerminal, Write};

use anyhow::{Context, Result};
use tx_core::manifest::DiffStats;
use tx_core::receipt::Receipt;

use crate::commands::{abort, begin, commit, exec};
use crate::output::emit_json;
use crate::RunArgs;

pub fn run(args: &RunArgs, json_out: bool) -> Result<i32> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let task = args
        .task
        .clone()
        .or_else(|| std::env::var("TX_TASK_ID").ok().filter(|s| !s.is_empty()));
    let owner = args
        .owner
        .clone()
        .or_else(|| std::env::var("TX_OWNER").ok().filter(|s| !s.is_empty()));
    let began = begin::begin_transaction(
        &cwd,
        args.policy.as_deref(),
        &args.backend,
        args.timeout_sec,
        task.as_deref(),
        owner.as_deref(),
    )?;
    let tx_id = began.tx_id.as_str();

    let outcome = match exec::execute(tx_id, None, &args.command) {
        Ok(outcome) => outcome,
        Err(e) => {
            let _ = abort::abort_transaction(tx_id);
            return Err(e);
        }
    };

    if !json_out {
        write_stream(&mut std::io::stdout(), &outcome.stdout)?;
        write_stream(&mut std::io::stderr(), &outcome.stderr)?;
    }

    let clean_success = outcome.exit_code == 0;
    let mut conflicts: Vec<String> = Vec::new();

    // Fast paths before any host manifest walk: a failed or ephemeral run is
    // aborted, and a clean run with no shadow changes has nothing to inspect
    // or commit. Read-only inspection commands therefore pay no dry-run
    // manifest diff.
    let (status, exit_code, changes) = if !clean_success || args.ephemeral {
        abort::abort_transaction(tx_id)?;
        (
            "aborted",
            outcome.exit_code,
            outcome.receipt.changed_files.clone(),
        )
    } else if outcome.receipt.changed_files.is_empty() {
        // Nothing to commit: discard the empty shadow, keep the receipt.
        abort::abort_transaction(tx_id)?;
        ("clean", 0, Vec::new())
    } else {
        // Inspect the net diff and whether concurrent host edits already
        // conflict. Dry-run commit never mutates the host.
        let inspection = commit::commit_transaction(tx_id, true, false)?;
        let changes = inspection.would_apply;
        conflicts = inspection.conflicts;
        if !conflicts.is_empty() {
            // Never prompt or commit over concurrent host work; the
            // transaction stays active for inspection or `tx abort`.
            ("conflict", 3, changes)
        } else if args.auto_commit {
            match commit::commit_transaction(tx_id, false, false)? {
                committed if committed.exit_code == 0 => ("committed", 0, changes),
                conflict => {
                    conflicts = conflict.conflicts;
                    ("conflict", 3, changes)
                }
            }
        } else if !json_out && std::io::stdin().is_terminal() {
            let stats = DiffStats::from_changes(&changes);
            let tier1 = tier1_warnings(&outcome.receipt);
            print!(
                "commit {} file(s) (added={} modified={} deleted={}, tier1={})? [y/N] ",
                changes.len(),
                stats.added,
                stats.modified,
                stats.deleted,
                tier1
            );
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            let answer = answer.trim().to_ascii_lowercase();
            if matches!(answer.as_str(), "y" | "yes") {
                match commit::commit_transaction(tx_id, false, false)? {
                    committed if committed.exit_code == 0 => ("committed", 0, changes),
                    conflict => {
                        conflicts = conflict.conflicts;
                        ("conflict", 3, changes)
                    }
                }
            } else {
                ("active", 0, changes)
            }
        } else {
            // Non-interactive without --auto-commit: leave the transaction active.
            ("active", 0, changes)
        }
    };

    if json_out {
        emit_json(&serde_json::to_value(&outcome.receipt)?);
    } else {
        if outcome.receipt.decision == "blocked" {
            eprintln!(
                "blocked: tier2 command requires explicit approval; tx run does not auto-approve"
            );
        } else if status == "active" {
            eprintln!(
                "transaction {tx_id} left active; commit with `tx commit {tx_id}` or discard with `tx abort {tx_id}`"
            );
        }
        let stats = DiffStats::from_changes(&changes);
        println!(
            "tx run: {tx_id} exit={exit_code} status={status} files added={} modified={} deleted={} tier1={} blocked={} timeout={} conflict={}",
            stats.added,
            stats.modified,
            stats.deleted,
            tier1_warnings(&outcome.receipt),
            yes_no(outcome.receipt.decision == "blocked"),
            yes_no(outcome.receipt.timed_out),
            yes_no(!conflicts.is_empty()),
        );
    }

    Ok(exit_code)
}

fn tier1_warnings(receipt: &Receipt) -> u8 {
    u8::from(receipt.risk_tier == "tier1")
}

fn yes_no(v: bool) -> &'static str {
    if v {
        "yes"
    } else {
        "no"
    }
}

/// Forward captured child output, ensuring the summary starts on its own line.
fn write_stream(stream: &mut impl Write, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    stream.write_all(bytes)?;
    if !bytes.ends_with(b"\n") {
        stream.write_all(b"\n")?;
    }
    stream.flush()?;
    Ok(())
}
