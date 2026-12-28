//! Lightweight structured per-turn JSONL trace recorder for diagnostics and performance analysis.
//!
//! Disabled when `DIVE_TRACE=0`. By default records timing, routing, KV-cache reuse, and error
//! metadata without storing raw user text or replies (set `DIVE_TRACE_INCLUDE_TEXT=1` to include
//! truncated previews for local debugging).

use crate::runtime::monitor::SpeedMetrics;
use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TRACE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct TurnTraceRecord {
    pub ts_epoch_ms: u64,
    pub version: String,
    pub route: String,
    pub turn_mode: String,
    pub elapsed_ms: u64,
    pub ttfa_ms: u64,
    pub actions: usize,
    pub kv_hit_pct: f64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub speed: SpeedMetrics,
    pub prewarm_hit: bool,
    pub cancelled: bool,
    pub spoken_chars: usize,
    pub reply_chars: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spoken_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_preview: Option<String>,
}

/// Resolve the default JSONL trace path (or `None` when `DIVE_TRACE=0`).
pub fn resolve_trace_path() -> Option<PathBuf> {
    if std::env::var("DIVE_TRACE").as_deref() == Ok("0") {
        return None;
    }
    if let Ok(explicit) = std::env::var("DIVE_TRACE_PATH") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Some(base.join("KV-Dive").join("traces").join("turns.jsonl"))
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .unwrap_or_else(std::env::temp_dir);
        Some(base.join("kv-dive").join("traces").join("turns.jsonl"))
    }
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn include_text_in_trace() -> bool {
    std::env::var("DIVE_TRACE_INCLUDE_TEXT").as_deref() == Ok("1")
}

/// Append a single JSONL record to `path`, rotating to `.1` if the file exceeds 10 MiB.
pub fn append_trace_record(path: &Path, rec: &TurnTraceRecord) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= MAX_TRACE_BYTES {
            let mut rotated = path.as_os_str().to_os_string();
            rotated.push(".1");
            let _ = fs::rename(path, PathBuf::from(rotated));
        }
    }
    let line = serde_json::to_string(rec)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{}", line)?;
    Ok(())
}

/// Best-effort recorder invoked at the end of a `DesktopEngine::run` turn.
pub fn record_turn_trace(rec: &TurnTraceRecord) {
    let Some(path) = resolve_trace_path() else {
        return;
    };
    if let Err(e) = append_trace_record(&path, rec) {
        tracing::debug!("trace append skipped ({}): {}", path.display(), e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_trace_record_writes_valid_jsonl_and_omits_text_by_default() {
        let dir = std::env::temp_dir().join(format!("kvdive-trace-{}", uuid::Uuid::new_v4()));
        let path = dir.join("turns.jsonl");
        let rec = TurnTraceRecord {
            ts_epoch_ms: 1_700_000_000_000,
            version: "0.2.0".into(),
            route: "controls".into(),
            turn_mode: "normal".into(),
            elapsed_ms: 820,
            ttfa_ms: 210,
            actions: 2,
            kv_hit_pct: 94.5,
            prompt_tokens: 1800,
            cached_tokens: 1701,
            speed: SpeedMetrics::from_measurements(
                820, 210, 1800, 1701, 64, 2, 1, 2, 210, 610, 400,
            ),
            prewarm_hit: true,
            cancelled: false,
            spoken_chars: 12,
            reply_chars: 18,
            spoken_preview: None,
            reply_preview: None,
        };
        append_trace_record(&path, &rec).expect("append should succeed");
        let raw = fs::read_to_string(&path).expect("read back");
        let parsed: serde_json::Value = serde_json::from_str(raw.trim()).expect("valid json");
        assert_eq!(parsed["route"], "controls");
        assert_eq!(parsed["kv_hit_pct"], 94.5);
        assert_eq!(parsed["speed"]["tokens_per_second"], 104.9);
        assert_eq!(parsed["speed"]["actions_per_minute"], 146.3);
        assert!(parsed.get("spoken_preview").is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
