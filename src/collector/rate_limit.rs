use crate::model::RateLimitInfo;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// File written by the StatusLine hook: ~/.claude/abtop-rate-limits.json
const CLAUDE_RATE_FILE: &str = "abtop-rate-limits.json";

/// Cached Codex rate limit: ~/.cache/abtop/codex-rate-limits.json
const CODEX_CACHE_FILE: &str = "codex-rate-limits.json";

/// Cached AGY (Antigravity CLI) rate limits: ~/.cache/abtop/agy-rate-limits.json
const AGY_CACHE_FILE: &str = "agy-rate-limits.json";

#[derive(Debug, Deserialize)]
struct RateLimitFile {
    #[serde(default)]
    source: String,
    #[serde(default)]
    five_hour: Option<WindowInfo>,
    #[serde(default)]
    seven_day: Option<WindowInfo>,
    #[serde(default)]
    updated_at: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct WindowInfo {
    #[serde(default)]
    used_percentage: f64,
    #[serde(default)]
    resets_at: u64,
    #[serde(default)]
    window_minutes: Option<u64>,
}

/// Read rate limit info from all known Claude config directories.
/// Checks the default ~/.claude, CLAUDE_CONFIG_DIR if set, and any
/// additional directories discovered from running Claude processes.
pub fn read_rate_limits(extra_dirs: &[PathBuf]) -> Vec<RateLimitInfo> {
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // Collect candidate directories: defaults + discovered
    let mut dirs = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".claude"));
    }
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    dirs.extend_from_slice(extra_dirs);

    for dir in dirs {
        if !dir.is_dir() || !seen.insert(dir.clone()) {
            continue;
        }
        let path = dir.join(CLAUDE_RATE_FILE);
        if let Some(info) = read_rate_file(&path, "claude") {
            results.push(info);
        }
    }

    results
}

/// Read cached Codex rate limit (fallback when no live session provides one).
/// Rate limits have their own `resets_at` expiry and the cache is refreshed
/// whenever the next Codex session runs, so the reader keeps serving the last
/// known value regardless of file age — the UI shows "N m ago" for staleness.
pub fn read_codex_cache() -> Option<RateLimitInfo> {
    let path = codex_cache_path()?;
    read_rate_file(&path, "codex")
}

/// Write Codex rate limit to cache file (atomic: write temp + rename).
pub fn write_codex_cache(info: &RateLimitInfo) {
    let Some(path) = codex_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let json = format!(
        r#"{{"source":"codex","five_hour":{},"seven_day":{},"updated_at":{}}}"#,
        window_json(
            info.five_hour_pct,
            info.five_hour_resets_at,
            info.five_hour_window_minutes
        ),
        window_json(
            info.seven_day_pct,
            info.seven_day_resets_at,
            info.seven_day_window_minutes
        ),
        info.updated_at
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
    );

    // Atomic write: temp file + rename to avoid corrupted reads
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, &json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn window_json(pct: Option<f64>, resets_at: Option<u64>, window_minutes: Option<u64>) -> String {
    match (pct, resets_at) {
        (Some(p), Some(r)) => match window_minutes {
            Some(m) => format!(
                r#"{{"used_percentage":{},"resets_at":{},"window_minutes":{}}}"#,
                p, r, m
            ),
            None => format!(r#"{{"used_percentage":{},"resets_at":{}}}"#, p, r),
        },
        (Some(p), None) => match window_minutes {
            Some(m) => format!(
                r#"{{"used_percentage":{},"resets_at":0,"window_minutes":{}}}"#,
                p, m
            ),
            None => format!(r#"{{"used_percentage":{},"resets_at":0}}"#, p),
        },
        _ => "null".to_string(),
    }
}

fn codex_cache_path() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("abtop").join(CODEX_CACHE_FILE))
}

fn agy_cache_path() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("abtop").join(AGY_CACHE_FILE))
}

/// Read cached AGY rate limits (fallback until the background poller refreshes).
pub fn read_agy_cache() -> Vec<RateLimitInfo> {
    let Some(path) = agy_cache_path() else {
        return Vec::new();
    };
    read_rate_array_file(&path)
}

/// Write AGY rate limits to cache file (atomic: write temp + rename).
pub fn write_agy_cache(infos: &[RateLimitInfo]) {
    let Some(path) = agy_cache_path() else {
        return;
    };
    write_rate_array_file(&path, infos);
}

fn read_rate_array_file(path: &Path) -> Vec<RateLimitInfo> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(files) = serde_json::from_str::<Vec<RateLimitFile>>(&content) else {
        return Vec::new();
    };
    files
        .into_iter()
        .filter_map(|file| rate_limit_from_file(file, "agy"))
        .collect()
}

fn write_rate_array_file(path: &Path, infos: &[RateLimitInfo]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let items: Vec<String> = infos
        .iter()
        .map(|info| {
            let source = serde_json::to_string(&info.source).unwrap_or_else(|_| "\"agy\"".into());
            format!(
                r#"{{"source":{},"five_hour":{},"seven_day":{},"updated_at":{}}}"#,
                source,
                window_json(
                    info.five_hour_pct,
                    info.five_hour_resets_at,
                    info.five_hour_window_minutes
                ),
                window_json(
                    info.seven_day_pct,
                    info.seven_day_resets_at,
                    info.seven_day_window_minutes
                ),
                info.updated_at
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string()),
            )
        })
        .collect();
    let json = format!("[{}]", items.join(","));

    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, &json).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn read_rate_file(path: &Path, default_source: &str) -> Option<RateLimitInfo> {
    let content = std::fs::read_to_string(path).ok()?;
    let file: RateLimitFile = serde_json::from_str(&content).ok()?;
    rate_limit_from_file(file, default_source)
}

fn rate_limit_from_file(file: RateLimitFile, default_source: &str) -> Option<RateLimitInfo> {
    // Reject if both windows are absent
    if file.five_hour.is_none() && file.seven_day.is_none() {
        return None;
    }

    let source = if file.source.is_empty() {
        default_source.to_string()
    } else {
        file.source
    };

    Some(RateLimitInfo {
        source,
        five_hour_pct: file.five_hour.as_ref().map(|w| w.used_percentage),
        five_hour_resets_at: file
            .five_hour
            .as_ref()
            .and_then(|w| (w.resets_at > 0).then_some(w.resets_at)),
        five_hour_window_minutes: file
            .five_hour
            .as_ref()
            .and_then(|w| w.window_minutes)
            .or(file.five_hour.as_ref().map(|_| 300)),
        seven_day_pct: file.seven_day.as_ref().map(|w| w.used_percentage),
        seven_day_resets_at: file
            .seven_day
            .as_ref()
            .and_then(|w| (w.resets_at > 0).then_some(w.resets_at)),
        seven_day_window_minutes: file
            .seven_day
            .as_ref()
            .and_then(|w| w.window_minutes)
            .or(file.seven_day.as_ref().map(|_| 10_080)),
        updated_at: file.updated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_array_file_round_trips_multiple_sources() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agy-rate-limits.json");
        let input = vec![
            RateLimitInfo {
                source: "agy".to_string(),
                five_hour_pct: Some(19.5),
                five_hour_resets_at: Some(1_800_000_000),
                five_hour_window_minutes: Some(300),
                seven_day_pct: Some(72.0),
                seven_day_resets_at: Some(1_800_500_000),
                seven_day_window_minutes: Some(10_080),
                updated_at: Some(1_799_999_000),
            },
            RateLimitInfo {
                source: "agy-3p".to_string(),
                five_hour_pct: Some(0.0),
                five_hour_resets_at: None,
                five_hour_window_minutes: Some(300),
                seven_day_pct: Some(81.0),
                seven_day_resets_at: Some(1_800_600_000),
                seven_day_window_minutes: Some(10_080),
                updated_at: Some(1_799_999_000),
            },
        ];

        write_rate_array_file(&path, &input);
        let parsed = read_rate_array_file(&path);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].source, "agy");
        assert_eq!(parsed[0].five_hour_pct, Some(19.5));
        assert_eq!(parsed[0].five_hour_resets_at, Some(1_800_000_000));
        assert_eq!(parsed[1].source, "agy-3p");
        assert_eq!(parsed[1].five_hour_resets_at, None);
        assert_eq!(parsed[1].seven_day_pct, Some(81.0));
    }
}
