//! Output helpers for the `--json` / human split.

use serde_json::Value;

/// Print a structured value. With `--json`, compact JSON on stdout;
/// otherwise the caller formats human text itself (this helper only emits
/// JSON for machine consumers).
pub fn emit_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string(value).unwrap_or_else(|_| "{}".into())
    );
}
