//! `tx-policy` — the deterministic policy gate.
//!
//! Parses `policy.yaml`, classifies commands into risk tiers and scrubs the
//! environment before execution. No intent guessing: matching is regex over
//! the joined command line.

pub mod classify;
pub mod env;
pub mod policy;

pub use classify::{approve_token, classify_command};
pub use policy::{default_policy_yaml, Policy};
pub use tx_core::receipt::{Decision, RiskTier};
