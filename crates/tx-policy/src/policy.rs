//! `policy.yaml` model and the built-in default policy.

use serde::{Deserialize, Serialize};

pub const POLICY_SCHEMA_VERSION: u32 = 1;

/// The full policy document.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Policy {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub workspace: WorkspacePolicy,
    #[serde(default)]
    pub env: EnvPolicy,
    #[serde(default)]
    pub rules: RulesPolicy,
    #[serde(default)]
    pub limits: LimitsPolicy,
}

fn default_schema_version() -> u32 {
    POLICY_SCHEMA_VERSION
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct WorkspacePolicy {
    #[serde(default = "default_max_file_bytes")]
    pub max_file_bytes: u64,
    #[serde(default)]
    pub exclude_globs: Vec<String>,
}

fn default_max_file_bytes() -> u64 {
    10 * 1024 * 1024
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct EnvPolicy {
    #[serde(default)]
    pub scrub_prefixes: Vec<String>,
    #[serde(default)]
    pub allow_keys: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RulesPolicy {
    #[serde(default)]
    pub tier2_patterns: Vec<String>,
    #[serde(default)]
    pub tier1_patterns: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LimitsPolicy {
    #[serde(default = "default_timeout")]
    pub timeout_sec: u64,
    #[serde(default = "default_max_output")]
    pub max_output_bytes: u64,
}

fn default_timeout() -> u64 {
    120
}

fn default_max_output() -> u64 {
    1024 * 1024
}

impl Default for LimitsPolicy {
    fn default() -> Self {
        LimitsPolicy {
            timeout_sec: default_timeout(),
            max_output_bytes: default_max_output(),
        }
    }
}

impl Policy {
    /// Parse a policy document from YAML.
    pub fn parse(yaml: &str) -> anyhow::Result<Self> {
        let policy: Policy =
            serde_yaml::from_str(yaml).map_err(|e| anyhow::anyhow!("invalid policy.yaml: {e}"))?;
        if policy.schema_version != POLICY_SCHEMA_VERSION {
            anyhow::bail!(
                "unsupported policy schema_version {} (expected {})",
                policy.schema_version,
                POLICY_SCHEMA_VERSION
            );
        }
        Ok(policy)
    }

    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let yaml = std::fs::read_to_string(path)?;
        Self::parse(&yaml)
    }

    /// Serialize a policy snapshot back to YAML.
    pub fn to_yaml(&self) -> anyhow::Result<String> {
        Ok(serde_yaml::to_string(self)?)
    }
}

/// The built-in default policy, written to `tx-<id>/policy.yaml` when the
/// user does not supply `--policy`.
pub const DEFAULT_POLICY_YAML: &str = r#"schema_version: 1
workspace:
  max_file_bytes: 10485760      # 10 MB
  exclude_globs:
    - ".git/**"
    - ".agent-tx/**"
    - "node_modules/**"
    - "target/**"
env:
  scrub_prefixes:
    - "AWS_"
    - "OPENAI_"
    - "ANTHROPIC_"
    - "GITHUB_TOKEN"
  allow_keys:
    - "PATH"
    - "HOME"
    - "TMPDIR"
    - "GOPROXY"
    - "CARGO_HOME"
    - "RUSTUP_HOME"
rules:
  tier2_patterns:
    - "git push"
    # Root-only recursive force delete: `/tmp/x` and other absolute paths
    # are not root targets and must not trip Tier 2.
    - 'rm\s+-(?:[a-zA-Z]*r[a-zA-Z]*f|[a-zA-Z]*f[a-zA-Z]*r)[a-zA-Z]*\s+/(?:\s|$|\*|;|&|\|)'
    - "DROP TABLE"
    - "curl .*-X POST"
  # Tier 1: execute inside shadow, flag for review at commit time.
  tier1_patterns:
    - "git commit"
    - "sudo"
    - "curl"
    - "wget"
    - "rm -"
    - "cargo publish"
    - "npm publish"
limits:
  timeout_sec: 120
  max_output_bytes: 1048576     # 1 MB per stream
"#;

pub fn default_policy_yaml() -> &'static str {
    DEFAULT_POLICY_YAML
}
