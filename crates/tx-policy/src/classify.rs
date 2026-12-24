//! Risk-tier classification and the approval token.

use tx_core::receipt::RiskTier;
use tx_core::sha256_hex;

use crate::policy::Policy;

/// Classify a command (already split into argv) into a risk tier.
///
/// Tier 2 patterns are checked first, then tier 1; anything else is tier 0.
/// Matching is case-insensitive regex over the space-joined argv, which lets
/// literal patterns like `git push` and regex patterns like `curl .*-X POST`
/// share one code path.
pub fn classify_command(policy: &Policy, command: &[String]) -> RiskTier {
    let joined = command.join(" ");
    for pattern in &policy.rules.tier2_patterns {
        if matches(pattern, &joined) {
            return RiskTier::Tier2;
        }
    }
    for pattern in &policy.rules.tier1_patterns {
        if matches(pattern, &joined) {
            return RiskTier::Tier1;
        }
    }
    RiskTier::Tier0
}

/// Case-insensitive pattern match. Falls back to a substring match when the
/// pattern is not a valid regex.
fn matches(pattern: &str, haystack: &str) -> bool {
    let compiled = regex::Regex::new(&format!("(?i){pattern}"));
    match compiled {
        Ok(re) => re.is_match(haystack),
        Err(_) => {
            let p = pattern.to_lowercase();
            let h = haystack.to_lowercase();
            h.contains(&p)
        }
    }
}

/// The `--approve` token for a tier-2 command:
///
/// ```text
/// sha256_hex(tx_id ++ command.join(" "))
/// ```
///
/// `ohgo` (Go) must compute the same value: `sha256(txID + strings.Join(cmd, " "))`,
/// hex-encoded. The joined command is the *argv* joined by single spaces, not
/// a shell-quoted string.
pub fn approve_token(tx_id: &str, command: &[String]) -> String {
    let joined = command.join(" ");
    let data = format!("{tx_id}{joined}");
    sha256_hex(data.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Policy;

    fn policy() -> Policy {
        Policy::parse(crate::policy::DEFAULT_POLICY_YAML).unwrap()
    }

    #[test]
    fn tier2_literal_is_blocked() {
        let p = policy();
        let c = vec![
            "git".to_string(),
            "push".to_string(),
            "origin".to_string(),
            "main".to_string(),
        ];
        assert_eq!(classify_command(&p, &c), RiskTier::Tier2);
    }

    #[test]
    fn tier2_regex_matches_curl_post() {
        let p = policy();
        let c = vec![
            "curl".to_string(),
            "-X".to_string(),
            "POST".to_string(),
            "https://x".to_string(),
        ];
        assert_eq!(classify_command(&p, &c), RiskTier::Tier2);
    }

    #[test]
    fn tier2_case_insensitive() {
        let p = policy();
        let c = vec!["git".to_string(), "PUSH".to_string()];
        assert_eq!(classify_command(&p, &c), RiskTier::Tier2);
    }

    #[test]
    fn tier1_deferred() {
        let p = policy();
        let c = vec![
            "git".to_string(),
            "commit".to_string(),
            "-m".to_string(),
            "x".to_string(),
        ];
        assert_eq!(classify_command(&p, &c), RiskTier::Tier1);
    }

    #[test]
    fn tier0_allowed() {
        let p = policy();
        let c = vec!["cargo".to_string(), "test".to_string()];
        assert_eq!(classify_command(&p, &c), RiskTier::Tier0);
    }

    #[test]
    fn rm_rf_slash_blocks_before_rm_dash() {
        let p = policy();
        let c = vec!["rm".to_string(), "-rf".to_string(), "/".to_string()];
        assert_eq!(classify_command(&p, &c), RiskTier::Tier2);
    }

    #[test]
    fn token_is_deterministic() {
        let cmd = vec!["git".to_string(), "push".to_string()];
        assert_eq!(approve_token("tx-1", &cmd), approve_token("tx-1", &cmd));
        assert_ne!(approve_token("tx-1", &cmd), approve_token("tx-2", &cmd));
        let expected = tx_core::sha256_hex(b"tx-1git push");
        assert_eq!(approve_token("tx-1", &cmd), expected);
    }
}
