//! Shared helpers for command handlers.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Generate a `tx-YYYYMMDD-NN` id, creating its directory atomically so that
/// concurrent `tx begin` calls never collide.
pub fn create_tx_id(agent_dir: &Path) -> Result<String> {
    let (y, m, d) = today_ymd();
    let prefix = format!("tx-{y:04}{m:02}{d:02}-");

    let mut max: u32 = 0;
    for entry in
        std::fs::read_dir(agent_dir).with_context(|| format!("reading {}", agent_dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(suffix) = name.strip_prefix(&prefix) {
            if let Ok(n) = suffix.parse::<u32>() {
                max = max.max(n);
            }
        }
    }

    loop {
        let id = format!("{prefix}{max:02}");
        let dir = agent_dir.join(&id);
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(id),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                max += 1;
            }
            Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
        }
    }
}

/// Current local date as `(year, month, day)`.
fn today_ymd() -> (i64, u32, u32) {
    #[cfg(unix)]
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as libc::time_t)
            .unwrap_or(0);
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe {
            libc::localtime_r(&now, &mut tm);
        }
        (
            tm.tm_year as i64 + 1900,
            (tm.tm_mon + 1) as u32,
            tm.tm_mday as u32,
        )
    }
    #[cfg(not(unix))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        civil_from_days(secs.div_euclid(86_400))
    }
}

/// Convert days since the Unix epoch to `(year, month, day)` using the
/// civil-from-days algorithm (Howard Hinnant).
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    if m <= 2 {
        y += 1;
    }
    (y, m, d)
}

/// Zero-padded sequence filename component, e.g. `001`.
pub fn pad(seq: u32) -> String {
    format!("{seq:03}")
}

/// Best-effort: add `.agent-tx/` to the repo's `.git/info/exclude`.
pub fn ignore_agent_tx(source: &Path) {
    let info = source.join(".git").join("info").join("exclude");
    if !info.exists() {
        return;
    }
    let Ok(text) = std::fs::read_to_string(&info) else {
        return;
    };
    if text.lines().any(|l| l.trim() == "/.agent-tx/") {
        return;
    }
    let mut updated = text;
    if !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str("/.agent-tx/\n");
    let _ = std::fs::write(&info, updated);
}

/// Unix timestamp in seconds.
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Render a Unix timestamp as deterministic UTC RFC-3339 (`...Z`).
pub fn iso_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Metadata persisted in `tx-<id>/meta.json`: lightweight lifecycle summary
/// plus optional task/owner association, kept across `tx gc`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxMeta {
    #[serde(default = "default_meta_schema")]
    pub schema_version: u32,
    #[serde(default)]
    pub tx_id: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
    #[serde(default, alias = "task_id")]
    pub task: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub files_changed: usize,
    #[serde(default)]
    pub typechanges: usize,
    #[serde(default)]
    pub reclaimed_at: Option<i64>,
    #[serde(default)]
    pub reclaimed_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub purged: Vec<String>,
}

fn default_meta_schema() -> u32 {
    1
}

impl Default for TxMeta {
    fn default() -> Self {
        TxMeta {
            schema_version: 1,
            tx_id: String::new(),
            state: String::new(),
            backend: String::new(),
            created_at: None,
            updated_at: None,
            task: None,
            owner: None,
            files_changed: 0,
            typechanges: 0,
            reclaimed_at: None,
            reclaimed_bytes: None,
            purged: Vec::new(),
        }
    }
}

pub fn meta_path(tx_dir: &Path) -> PathBuf {
    tx_dir.join("meta.json")
}

/// Read `meta.json`. A missing file yields `Ok(None)`; a corrupt file yields
/// an actionable error naming the path.
pub fn read_meta(tx_dir: &Path) -> Result<Option<TxMeta>> {
    let path = meta_path(tx_dir);
    match std::fs::read_to_string(&path) {
        Ok(data) => {
            let meta: TxMeta = serde_json::from_str(&data)
                .with_context(|| format!("parsing transaction metadata {}", path.display()))?;
            Ok(Some(meta))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Atomically write `meta.json` (temp file in the same directory + rename).
pub fn write_meta(tx_dir: &Path, meta: &TxMeta) -> Result<()> {
    std::fs::create_dir_all(tx_dir).with_context(|| format!("creating {}", tx_dir.display()))?;
    let path = meta_path(tx_dir);
    let data = serde_json::to_string_pretty(meta)?;
    let tmp = tx_dir.join(format!(".meta.json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, data).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Parse a human duration (`30`, `45s`, `10m`, `2h`, `7d`, `1h30m`) into
/// seconds. Bare integers are seconds.
pub fn parse_duration_secs(spec: &str) -> Result<u64> {
    let spec = spec.trim();
    if spec.is_empty() {
        anyhow::bail!("empty duration (expected e.g. 30m, 24h, 7d or seconds)");
    }
    let mut total: u64 = 0;
    let mut num: u64 = 0;
    let mut have_num = false;
    let mut any = false;
    for ch in spec.chars() {
        if let Some(d) = ch.to_digit(10) {
            num = num
                .checked_mul(10)
                .and_then(|v| v.checked_add(d as u64))
                .context("duration value overflow")?;
            have_num = true;
            continue;
        }
        if !have_num {
            anyhow::bail!("invalid duration {spec:?}");
        }
        let mult: u64 = match ch {
            's' | 'S' => 1,
            'm' | 'M' => 60,
            'h' | 'H' => 3600,
            'd' | 'D' => 86_400,
            'w' | 'W' => 604_800,
            _ => anyhow::bail!("invalid duration unit {ch:?} in {spec:?}"),
        };
        total = total.saturating_add(num.saturating_mul(mult));
        num = 0;
        have_num = false;
        any = true;
    }
    if have_num {
        total = total.saturating_add(num);
        any = true;
    }
    if !any {
        anyhow::bail!("invalid duration {spec:?}");
    }
    Ok(total)
}

/// Update `meta.json` for a lifecycle transition, preserving any recorded
/// task/owner association.
pub fn update_meta_state(
    tx_dir: &Path,
    tx_id: &str,
    state: &str,
    backend: &str,
    files_changed: usize,
    typechanges: usize,
) -> Result<()> {
    let mut meta = read_meta(tx_dir).ok().flatten().unwrap_or_default();
    meta.schema_version = 1;
    if meta.tx_id.is_empty() {
        meta.tx_id = tx_id.to_string();
    }
    if !backend.is_empty() {
        meta.backend = backend.to_string();
    }
    meta.state = state.to_string();
    meta.files_changed = files_changed;
    meta.typechanges = typechanges;
    let now = unix_now();
    if meta.created_at.is_none() {
        meta.created_at = Some(now);
    }
    meta.updated_at = Some(now);
    write_meta(tx_dir, &meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_algorithm_matches_known_epoch() {
        // Day 0 of the Unix epoch is 1970-01-01.
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(1), (1970, 1, 2));
        // 1970 (365) + 1971 (365) + 1972 (366, leap) = 1096 days.
        assert_eq!(civil_from_days(365), (1971, 1, 1));
        assert_eq!(civil_from_days(1096), (1973, 1, 1));
    }

    #[test]
    fn pad_widths() {
        assert_eq!(pad(1), "001");
        assert_eq!(pad(42), "042");
        assert_eq!(pad(1000), "1000");
    }
}
