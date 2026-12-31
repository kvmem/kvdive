//! Lightweight structured per-turn JSONL trace recorder, loader, and PII scrubber
//! for offline diagnostics (`kv-dive replay`) and regression fixture export.
//!
//! Disabled when `DIVE_TRACE=0`. By default records timing, routing, KV-cache reuse,
//! LLM/tool latency breakdown, and anomaly flags without storing raw user text or replies
//! (set `DIVE_TRACE_INCLUDE_TEXT=1` to include truncated previews for local debugging).

use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TRACE_BYTES: u64 = 10 * 1024 * 1024;

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolStepTrace {
    pub name: String,
    pub duration_ms: u64,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub prewarm_hit: bool,
    pub cancelled: bool,
    pub spoken_chars: usize,
    pub reply_chars: usize,
    #[serde(default)]
    pub llm_calls: usize,
    #[serde(default)]
    pub llm_ms: u64,
    #[serde(default)]
    pub prefill_ms: u64,
    #[serde(default)]
    pub decode_ms: u64,
    #[serde(default)]
    pub tool_ms: u64,
    #[serde(default)]
    pub decode_tok_s: f64,
    #[serde(default)]
    pub kv_evictions: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub tier_fast_calls: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub tier_strong_calls: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub tier_escalations: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub recovery_interventions: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub extended_steps_used: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_steps: Vec<ToolStepTrace>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anomaly_flags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spoken_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_preview: Option<String>,
}

/// Compute standardized diagnostic anomaly flags for a completed turn.
///
/// Works identically for newly recorded turns and legacy v0.2.0 traces loaded offline.
#[allow(clippy::too_many_arguments)]
pub fn compute_anomaly_flags(
    elapsed_ms: u64,
    ttfa_ms: u64,
    actions: usize,
    prompt_tokens: u64,
    kv_hit_pct: f64,
    prewarm_hit: bool,
    cancelled: bool,
    kv_evictions: usize,
    tool_steps: &[ToolStepTrace],
) -> Vec<String> {
    let mut flags = Vec::new();
    if cancelled {
        flags.push("CANCELLED".to_string());
    }
    if prompt_tokens >= 1000 && kv_hit_pct < 70.0 {
        flags.push("LOW_KV_HIT".to_string());
    }
    if ttfa_ms >= 3_000 {
        flags.push("SLOW_TTFA".to_string());
    }
    if elapsed_ms >= 30_000 {
        flags.push("SLOW_TURN".to_string());
    }
    if kv_evictions > 0 {
        flags.push("KV_EVICTION".to_string());
    }
    if tool_steps.iter().any(|s| !s.ok) {
        flags.push("TOOL_ERROR".to_string());
    }
    if !prewarm_hit && actions > 0 && ttfa_ms >= 1_500 {
        flags.push("NO_PREWARM".to_string());
    }
    flags
}

impl TurnTraceRecord {
    /// Return persisted anomaly flags, or recompute them for legacy pre-v0.2.1 records.
    pub fn effective_anomalies(&self) -> Vec<String> {
        if !self.anomaly_flags.is_empty() {
            return self.anomaly_flags.clone();
        }
        compute_anomaly_flags(
            self.elapsed_ms,
            self.ttfa_ms,
            self.actions,
            self.prompt_tokens,
            self.kv_hit_pct,
            self.prewarm_hit,
            self.cancelled,
            self.kv_evictions,
            &self.tool_steps,
        )
    }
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
    default_trace_path_ignoring_disable()
}

/// Resolve the default platform JSONL trace path even if `DIVE_TRACE=0` is set
/// (used by offline `kv-dive replay`).
pub fn default_trace_path_ignoring_disable() -> Option<PathBuf> {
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

/// Load JSONL trace records from `path`, gracefully skipping blank or corrupted lines.
/// Returns `(records, skipped_malformed_lines)`.
pub fn load_trace_records(path: &Path) -> std::io::Result<(Vec<TurnTraceRecord>, usize)> {
    let f = fs::File::open(path)?;
    let reader = BufReader::new(f);
    let mut records = Vec::new();
    let mut skipped = 0usize;
    for line_res in reader.lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<TurnTraceRecord>(trimmed) {
            Ok(rec) => records.push(rec),
            Err(_) => skipped += 1,
        }
    }
    Ok((records, skipped))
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

/// Strip URLs, emails, filesystem user paths, API tokens, and long digit identifiers
/// so exported diagnostic/regression fixtures never leak PII.
pub fn scrub_pii_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    let bytes = input.as_bytes();
    while idx < input.len() {
        let rest = &input[idx..];
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let len = scan_token_end(rest);
            out.push_str("<URL>");
            idx += len;
            continue;
        }
        if rest.starts_with(concat!("/", "Users", "/")) || rest.starts_with("/home/") {
            let len = scan_token_end(rest);
            out.push_str("<UNIX_PATH>");
            idx += len;
            continue;
        }
        if bytes.len() >= idx + 9
            && bytes[idx].is_ascii_alphabetic()
            && bytes[idx + 1] == b':'
            && (rest[2..].starts_with(concat!("\\", "Users", "\\"))
                || rest[2..].starts_with(concat!("/", "Users", "/")))
        {
            let len = scan_token_end(rest);
            out.push_str("<WIN_PATH>");
            idx += len;
            continue;
        }
        if is_secret_prefix(rest) {
            let len = scan_secret_len(rest);
            if len >= 12 {
                out.push_str("<SECRET>");
                idx += len;
                continue;
            }
        }
        if let Some(email_len) = match_email_at_start(rest) {
            out.push_str("<EMAIL>");
            idx += email_len;
            continue;
        }
        if bytes[idx].is_ascii_digit() {
            let dlen = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if dlen >= 11 {
                out.push_str("<NUMBER>");
                idx += dlen;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

fn scan_token_end(s: &str) -> usize {
    s.find(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '}' | ',')
    })
    .unwrap_or(s.len())
}

fn is_secret_prefix(s: &str) -> bool {
    s.starts_with("sk-")
        || s.starts_with("ghp_")
        || s.starts_with("gho_")
        || s.starts_with("AIza")
        || s.starts_with("xoxb-")
}

fn scan_secret_len(s: &str) -> usize {
    s.bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        .count()
}

fn match_email_at_start(s: &str) -> Option<usize> {
    let tok_len = scan_token_end(s);
    if tok_len < 5 {
        return None;
    }
    let tok = &s[..tok_len];
    let at = tok.find('@')?;
    if at == 0 || at + 3 >= tok.len() {
        return None;
    }
    let local = &tok[..at];
    let domain = &tok[at + 1..];
    let local_ok = local
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'));
    let dot = domain.rfind('.')?;
    let domain_ok = dot > 0
        && dot + 2 < domain.len()
        && domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    if local_ok && domain_ok {
        Some(tok_len)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_and_reload_rich_and_legacy_jsonl_records() {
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
            prewarm_hit: true,
            cancelled: false,
            spoken_chars: 12,
            reply_chars: 18,
            llm_calls: 2,
            llm_ms: 610,
            prefill_ms: 180,
            decode_ms: 430,
            tool_ms: 145,
            decode_tok_s: 42.3,
            kv_evictions: 0,
            tier_fast_calls: 0,
            tier_strong_calls: 0,
            tier_escalations: 0,
            recovery_interventions: 0,
            extended_steps_used: 0,
            tool_steps: vec![
                ToolStepTrace {
                    name: "click_point".into(),
                    duration_ms: 95,
                    ok: true,
                },
                ToolStepTrace {
                    name: "paste_text".into(),
                    duration_ms: 50,
                    ok: true,
                },
            ],
            anomaly_flags: vec![],
            spoken_preview: None,
            reply_preview: None,
        };
        append_trace_record(&path, &rec).expect("append should succeed");
        // Append a legacy v0.2.0 record lacking the new breakdown fields plus a malformed line.
        let legacy = r#"{"ts_epoch_ms":1700000005000,"version":"0.2.0","route":"agent","turn_mode":"normal","elapsed_ms":4200,"ttfa_ms":3400,"actions":3,"kv_hit_pct":52.0,"prompt_tokens":3200,"cached_tokens":1664,"prewarm_hit":false,"cancelled":false,"spoken_chars":9,"reply_chars":14}"#;
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{}", legacy).unwrap();
        writeln!(f, "{{corrupted json line").unwrap();
        drop(f);

        let (loaded, skipped) = load_trace_records(&path).expect("load should succeed");
        assert_eq!(loaded.len(), 2);
        assert_eq!(skipped, 1);
        assert_eq!(loaded[0].llm_calls, 2);
        assert_eq!(loaded[0].tool_steps.len(), 2);
        assert!(loaded[0].spoken_preview.is_none());
        assert_eq!(loaded[1].route, "agent");
        assert_eq!(loaded[1].llm_calls, 0);
        let flags = loaded[1].effective_anomalies();
        assert!(flags.contains(&"LOW_KV_HIT".to_string()));
        assert!(flags.contains(&"SLOW_TTFA".to_string()));
        assert!(flags.contains(&"NO_PREWARM".to_string()));
        assert_eq!(loaded[1].tier_fast_calls, 0);
        assert_eq!(loaded[1].tier_strong_calls, 0);
        assert_eq!(loaded[1].tier_escalations, 0);
        assert_eq!(loaded[1].recovery_interventions, 0);
        assert_eq!(loaded[1].extended_steps_used, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tier_and_recovery_trace_fields_omit_when_zero_and_roundtrip_when_nonzero() {
        let zero_rec = TurnTraceRecord {
            ts_epoch_ms: 1_700_000_001_000,
            version: "0.2.1".into(),
            route: "agent".into(),
            turn_mode: "normal".into(),
            elapsed_ms: 500,
            ttfa_ms: 120,
            actions: 1,
            kv_hit_pct: 90.0,
            prompt_tokens: 1000,
            cached_tokens: 900,
            prewarm_hit: true,
            cancelled: false,
            spoken_chars: 6,
            reply_chars: 10,
            llm_calls: 1,
            llm_ms: 300,
            prefill_ms: 100,
            decode_ms: 200,
            tool_ms: 80,
            decode_tok_s: 40.0,
            kv_evictions: 0,
            tier_fast_calls: 0,
            tier_strong_calls: 0,
            tier_escalations: 0,
            recovery_interventions: 0,
            extended_steps_used: 0,
            tool_steps: vec![],
            anomaly_flags: vec![],
            spoken_preview: None,
            reply_preview: None,
        };
        let zero_json = serde_json::to_string(&zero_rec).unwrap();
        assert!(!zero_json.contains("tier_fast_calls"));
        assert!(!zero_json.contains("tier_strong_calls"));
        assert!(!zero_json.contains("tier_escalations"));
        assert!(!zero_json.contains("recovery_interventions"));
        assert!(!zero_json.contains("extended_steps_used"));

        let mut rich_rec = zero_rec;
        rich_rec.tier_fast_calls = 5;
        rich_rec.tier_strong_calls = 2;
        rich_rec.tier_escalations = 1;
        rich_rec.recovery_interventions = 2;
        rich_rec.extended_steps_used = 6;
        let rich_json = serde_json::to_string(&rich_rec).unwrap();
        let parsed: TurnTraceRecord = serde_json::from_str(&rich_json).unwrap();
        assert_eq!(parsed.tier_fast_calls, 5);
        assert_eq!(parsed.tier_strong_calls, 2);
        assert_eq!(parsed.tier_escalations, 1);
        assert_eq!(parsed.recovery_interventions, 2);
        assert_eq!(parsed.extended_steps_used, 6);
    }

    #[test]
    fn scrub_pii_text_redacts_paths_urls_emails_secrets_and_long_numbers() {
        let win_path = format!("{}{}alice\\docs\\plan.txt", "C:\\", "Users\\");
        let unix_path = format!("{}/bob/notes.md", "/home");
        let api_key = format!("{}{}", "sk-", "abcdef1234567890");
        let raw = format!(
            "Open {} and {} then visit https://internal.example.org/token=123 or mail alice.smith@corp.example.com using {} and phone 13800138000",
            win_path, unix_path, api_key
        );
        let scrubbed = scrub_pii_text(&raw);
        assert!(!scrubbed.contains("alice"));
        assert!(!scrubbed.contains("bob"));
        assert!(!scrubbed.contains("internal.example.org"));
        assert!(!scrubbed.contains("abcdef1234567890"));
        assert!(!scrubbed.contains("13800138000"));
        assert!(scrubbed.contains("<WIN_PATH>"));
        assert!(scrubbed.contains("<UNIX_PATH>"));
        assert!(scrubbed.contains("<URL>"));
        assert!(scrubbed.contains("<EMAIL>"));
        assert!(scrubbed.contains("<SECRET>"));
        assert!(scrubbed.contains("<NUMBER>"));
    }
}
