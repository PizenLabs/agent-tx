//! `tx exec` — classify, scrub, execute, and record.

use std::time::Duration;

use anyhow::{Context, Result};
use tx_core::lock::TxLock;
use tx_core::manifest::diff_manifests;
use tx_core::receipt::{Decision, Receipt, RiskTier};
use tx_policy::classify::{approve_token, classify_command};
use tx_policy::env::scrub_env;

use crate::commands::common::pad;
use crate::ctx::TxContext;
use crate::output::emit_json;
use crate::supervisor::run_command;
use crate::ExecArgs;

/// Working directory, relative to the shadow root, in which `tx exec` runs.
/// This value is part of the approval-token frame and `receipt.cwd_rel`.
pub const EXEC_CWD_REL: &str = ".";

pub fn run(args: &ExecArgs, json_out: bool) -> Result<i32> {
    let cwd = std::env::current_dir().context("reading cwd")?;
    let ctx = TxContext::load(&args.tx_id, &cwd)?;
    if !ctx.is_active() {
        anyhow::bail!(
            "transaction {} is not active (status: {})",
            ctx.id(),
            ctx.record.status.as_str()
        );
    }
    let _lock = TxLock::acquire_exclusive(&ctx.paths.lock_path())?;

    let command = &args.command;
    match classify_command(&ctx.policy, command) {
        RiskTier::Tier2 => {
            let expected = approve_token(ctx.id(), EXEC_CWD_REL, command);
            match &args.approve {
                Some(tok) if *tok == expected => {
                    execute(&ctx, command, RiskTier::Tier2, Decision::Escalate, json_out)
                }
                _ => block(&ctx, command, json_out),
            }
        }
        RiskTier::Tier1 => execute(&ctx, command, RiskTier::Tier1, Decision::Defer, json_out),
        RiskTier::Tier0 => execute(&ctx, command, RiskTier::Tier0, Decision::Allow, json_out),
    }
}

fn execute(
    ctx: &TxContext,
    command: &[String],
    tier: RiskTier,
    decision: Decision,
    json_out: bool,
) -> Result<i32> {
    let store = ctx.store()?;
    let seq = store.next_seq(ctx.id())?;
    let before = ctx.shadow_manifest()?;

    // Scrub the inherited environment and point PWD at the shadow root.
    let mut env = scrub_env(std::env::vars(), &ctx.policy.env);
    env.push((
        "PWD".to_string(),
        ctx.paths.shadow().to_string_lossy().into_owned(),
    ));

    let outcome = run_command(
        command,
        &ctx.paths.shadow(),
        env,
        Duration::from_secs(ctx.policy.limits.timeout_sec),
        ctx.policy.limits.max_output_bytes as usize,
    )?;

    let after = ctx.shadow_manifest()?;
    let changed = diff_manifests(&before, &after);

    let receipts = ctx.paths.receipts_dir();
    std::fs::create_dir_all(&receipts)?;
    let seq_str = pad(seq);
    let stdout_name = format!("{seq_str}.stdout.log");
    let stderr_name = format!("{seq_str}.stderr.log");
    std::fs::write(receipts.join(&stdout_name), &outcome.stdout)?;
    std::fs::write(receipts.join(&stderr_name), &outcome.stderr)?;

    let mut receipt = Receipt::new(
        ctx.id(),
        seq,
        ctx.backend.name(),
        command.to_vec(),
        tier,
        decision,
    );
    receipt.exit_code = outcome.exit_code;
    receipt.timed_out = outcome.timed_out;
    receipt.duration_ms = outcome.duration_ms;
    receipt.changed_files = changed;
    receipt.stdout_path = format!("receipts/{stdout_name}");
    receipt.stderr_path = format!("receipts/{stderr_name}");
    receipt.truncated = outcome.truncated();

    let receipt_path = receipts.join(format!("{seq_str}.json"));
    std::fs::write(&receipt_path, serde_json::to_string_pretty(&receipt)?)?;
    ctx.store()?
        .record_receipt(ctx.id(), seq, receipt_path.to_string_lossy().as_ref())?;

    if json_out {
        emit_json(&serde_json::to_value(&receipt)?);
    } else {
        println!(
            "seq {}  tier {}  decision {}  exit {}  {}ms",
            receipt.seq,
            receipt.risk_tier,
            receipt.decision,
            receipt.exit_code,
            receipt.duration_ms
        );
        for change in &receipt.changed_files {
            let op = match change.op {
                tx_core::manifest::FileOp::Add => "A",
                tx_core::manifest::FileOp::Modify => "M",
                tx_core::manifest::FileOp::Delete => "D",
            };
            println!("  {op} {}", change.path);
        }
        if receipt.truncated {
            println!("  (output truncated at limit)");
        }
    }

    Ok(if outcome.timed_out {
        4
    } else {
        outcome.exit_code
    })
}

fn block(ctx: &TxContext, command: &[String], json_out: bool) -> Result<i32> {
    let store = ctx.store()?;
    let seq = store.next_seq(ctx.id())?;

    let mut receipt = Receipt::new(
        ctx.id(),
        seq,
        ctx.backend.name(),
        command.to_vec(),
        RiskTier::Tier2,
        Decision::Blocked,
    );
    receipt.exit_code = 2;

    let receipts = ctx.paths.receipts_dir();
    std::fs::create_dir_all(&receipts)?;
    let seq_str = pad(seq);
    let path = receipts.join(format!("{seq_str}.json"));
    std::fs::write(&path, serde_json::to_string_pretty(&receipt)?)?;
    ctx.store()?
        .record_receipt(ctx.id(), seq, path.to_string_lossy().as_ref())?;

    if json_out {
        emit_json(&serde_json::to_value(&receipt)?);
    } else {
        eprintln!("blocked: tier2 command requires explicit approval");
        eprintln!(
            "  approve: tx exec {} --approve {} -- {}",
            ctx.id(),
            approve_token(ctx.id(), EXEC_CWD_REL, command),
            command.join(" ")
        );
    }
    Ok(2)
}
