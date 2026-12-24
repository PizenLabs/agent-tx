//! Shared helpers for command handlers.

use std::path::Path;

use anyhow::{Context, Result};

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
#[cfg(any(test, not(unix)))]
fn civil_from_days(days: i64) -> (i64, u32, u32) {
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
