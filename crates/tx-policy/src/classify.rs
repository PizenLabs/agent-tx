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

/// Domain separator for the approval-token framing. Bump the suffix only for
/// an incompatible change; `ohgo` must use the identical prefix.
pub const APPROVE_TOKEN_DOMAIN: &[u8] = b"agent-tx.approve.v2";

fn push_field(buf: &mut Vec<u8>, field: &[u8]) {
    buf.extend_from_slice(&(field.len() as u64).to_be_bytes());
    buf.extend_from_slice(field);
}

/// The `--approve` token for a tier-2 command.
///
/// The token is SHA-256 (hex) over a domain-separated, length-prefixed frame:
///
/// ```text
/// "agent-tx.approve.v2\0"
/// u64_be(len(tx_id))    || tx_id
/// u64_be(len(cwd_rel))  || cwd_rel
/// u64_be(argc)
/// for each argv element:
///     u64_be(len(arg))  || arg
/// ```
///
/// `cwd_rel` is the `/`-relative working directory recorded in the receipt
/// (`"."` for `tx exec`, which always runs at the shadow root). Length
/// prefixes and the argc field make every framing unambiguous: no
/// concatenation of `tx_id`, `cwd_rel` and argv can collide with a different
/// split. `ohgo` (Go) must compute the same frame; the old naive
/// `sha256(tx_id + strings.Join(argv, " "))` token is rejected.
pub fn approve_token(tx_id: &str, cwd_rel: &str, command: &[String]) -> String {
    let mut buf =
        Vec::with_capacity(APPROVE_TOKEN_DOMAIN.len() + 1 + tx_id.len() + cwd_rel.len() + 64);
    buf.extend_from_slice(APPROVE_TOKEN_DOMAIN);
    buf.push(0);
    push_field(&mut buf, tx_id.as_bytes());
    push_field(&mut buf, cwd_rel.as_bytes());
    buf.extend_from_slice(&(command.len() as u64).to_be_bytes());
    for arg in command {
        push_field(&mut buf, arg.as_bytes());
    }
    sha256_hex(&buf)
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
        let c2 = vec!["rm".to_string(), "-fr".to_string(), "/*".to_string()];
        assert_eq!(classify_command(&p, &c2), RiskTier::Tier2);
    }

    #[test]
    fn compound_inspection_script_is_not_tier2() {
        // The fzf E2E harness shape: staging a copy in /tmp and inspecting
        // git status must never be escalated as a root-destroying command.
        let p = policy();
        let script = "mkdir -p /tmp/ohgo-tx-evidence && \
printf 'src\\n' | tee /tmp/ohgo-tx-evidence/preflight.txt && \
rsync -a --exclude .agent-tx src/ /tmp/ohgo-tx-fzf/ && \
rm -rf /tmp/ohgo-tx-fzf/old && \
git -C /tmp/ohgo-tx-fzf status --short";
        let c = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
        let tier = classify_command(&p, &c);
        assert!(
            matches!(tier, RiskTier::Tier0 | RiskTier::Tier1),
            "benign compound script classified as {tier:?}"
        );
    }

    #[test]
    fn true_tier2_patterns_remain_blocked() {
        let p = policy();
        for cmd in [
            vec!["git", "push", "origin", "main"],
            vec!["sh", "-c", "rm -rf / --no-preserve-root"],
            vec!["sh", "-c", "psql -c 'DROP TABLE users'"],
            vec!["curl", "-X", "POST", "https://example.test"],
        ] {
            let c: Vec<String> = cmd.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(classify_command(&p, &c), RiskTier::Tier2, "{cmd:?}");
        }
    }

    #[test]
    fn token_is_deterministic_golden_and_domain_separated() {
        let cmd: Vec<String> = ["git", "push", "origin", "main"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let tok = approve_token("tx-20261224-00", ".", &cmd);
        assert_eq!(tok, approve_token("tx-20261224-00", ".", &cmd));
        // Golden vector: pins the Rust implementation to the README/ohgo
        // contract. Update only with a domain-version bump.
        assert_eq!(
            tok,
            "5b7bf19312e7f97477269f66133b110d370923686e13b3d6512de4d3be57064b"
        );
        // Old naive sha256(tx_id + join(cmd, " ")) must not match.
        let legacy = tx_core::sha256_hex(b"tx-20261224-00git push origin main");
        assert_ne!(tok, legacy);
    }

    #[test]
    fn token_framing_prevents_split_and_boundary_collisions() {
        let a = vec!["c".to_string()];
        let b = vec!["bc".to_string()];
        // Naive concatenation collided for ("tx-ab", ["c"]) vs ("tx-a", ["bc"]).
        assert_ne!(
            approve_token("tx-ab", ".", &a),
            approve_token("tx-a", ".", &b)
        );
        // tx_id / cwd_rel swap.
        assert_ne!(approve_token("ab", "c", &a), approve_token("a", "bc", &a));
        // argv boundaries: one arg with a space vs two args.
        assert_ne!(
            approve_token("tx-1", ".", &["a b".to_string()]),
            approve_token("tx-1", ".", &["a".to_string(), "b".to_string()])
        );
        // cwd_rel is part of the frame.
        assert_ne!(
            approve_token("tx-1", ".", &a),
            approve_token("tx-1", "src", &a)
        );
        // argc distinguishes [] from [""].
        assert_ne!(
            approve_token("tx-1", ".", &[]),
            approve_token("tx-1", ".", &[String::new()])
        );
    }
}
