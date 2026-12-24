//! Environment scrubbing.

use std::collections::HashSet;

use crate::policy::EnvPolicy;

/// Produce a scrubbed environment.
///
/// A variable is removed iff its name matches a `scrub_prefixes` prefix and is
/// not explicitly listed in `allow_keys`. Everything else passes through
/// untouched (this is a deny-list, not an allow-list).
pub fn scrub_env(
    env: impl IntoIterator<Item = (String, String)>,
    policy: &EnvPolicy,
) -> Vec<(String, String)> {
    let allow: HashSet<&str> = policy.allow_keys.iter().map(|s| s.as_str()).collect();
    env.into_iter()
        .filter(|(key, _)| {
            if allow.contains(key.as_str()) {
                return true;
            }
            !policy
                .scrub_prefixes
                .iter()
                .any(|prefix| key.starts_with(prefix.as_str()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_matching_prefixes_and_keeps_allowed() {
        let policy = EnvPolicy {
            scrub_prefixes: vec!["AWS_".to_string(), "GITHUB_TOKEN".to_string()],
            allow_keys: vec!["PATH".to_string(), "HOME".to_string()],
        };
        let env = vec![
            ("AWS_SECRET_ACCESS_KEY".to_string(), "secret".to_string()),
            ("GITHUB_TOKEN".to_string(), "ghp_123".to_string()),
            ("AWS_ACCESS_KEY_ID".to_string(), "akid".to_string()),
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("HOME".to_string(), "/home/u".to_string()),
            ("TERM".to_string(), "xterm".to_string()),
        ];
        let out = scrub_env(env, &policy);
        let keys: Vec<&str> = out.iter().map(|(k, _)| k.as_str()).collect();
        assert!(!keys.contains(&"AWS_SECRET_ACCESS_KEY"));
        assert!(!keys.contains(&"GITHUB_TOKEN"));
        assert!(!keys.contains(&"AWS_ACCESS_KEY_ID"));
        assert!(keys.contains(&"PATH"));
        assert!(keys.contains(&"HOME"));
        assert!(keys.contains(&"TERM"));
    }

    #[test]
    fn allow_key_wins_over_prefix() {
        let policy = EnvPolicy {
            scrub_prefixes: vec!["AWS_".to_string()],
            allow_keys: vec!["AWS_ALLOWED".to_string()],
        };
        let env = vec![("AWS_ALLOWED".to_string(), "yes".to_string())];
        let out = scrub_env(env, &policy);
        assert_eq!(out.len(), 1);
    }
}
