//! The execution receipt schema — the single source of truth shared with
//! `ohgo` (Go) and other agents. `schema_version` guards against drift.

use serde::{Deserialize, Serialize};

use crate::manifest::FileChange;

pub const RECEIPT_SCHEMA_VERSION: u32 = 1;

/// Risk tier assigned by the policy gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskTier {
    Tier0,
    Tier1,
    Tier2,
}

impl RiskTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            RiskTier::Tier0 => "tier0",
            RiskTier::Tier1 => "tier1",
            RiskTier::Tier2 => "tier2",
        }
    }
}

/// The gate decision recorded for a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    /// Tier 0 — executed immediately.
    Allow,
    /// Tier 1 — executed, flagged for review at commit time.
    Defer,
    /// Tier 2 — executed only with a valid `--approve` token.
    Escalate,
    /// Tier 2 without approval — not executed.
    Blocked,
}

impl Decision {
    pub fn as_str(&self) -> &'static str {
        match self {
            Decision::Allow => "allow",
            Decision::Defer => "defer",
            Decision::Escalate => "escalate",
            Decision::Blocked => "blocked",
        }
    }
}

/// A single execution record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub schema_version: u32,
    pub tx_id: String,
    pub seq: u32,
    pub backend: String,
    pub command: Vec<String>,
    pub cwd_rel: String,
    pub risk_tier: String,
    pub decision: String,
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    #[serde(default)]
    pub changed_files: Vec<FileChange>,
    pub stdout_path: String,
    pub stderr_path: String,
    pub truncated: bool,
}

impl Receipt {
    pub fn new(
        tx_id: impl Into<String>,
        seq: u32,
        backend: impl Into<String>,
        command: Vec<String>,
        risk_tier: RiskTier,
        decision: Decision,
    ) -> Self {
        Receipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            tx_id: tx_id.into(),
            seq,
            backend: backend.into(),
            command,
            cwd_rel: ".".to_string(),
            risk_tier: risk_tier.as_str().to_string(),
            decision: decision.as_str().to_string(),
            exit_code: 0,
            timed_out: false,
            duration_ms: 0,
            changed_files: Vec::new(),
            stdout_path: String::new(),
            stderr_path: String::new(),
            truncated: false,
        }
    }
}
