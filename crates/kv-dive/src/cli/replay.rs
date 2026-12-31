//! Offline trace analyzer and PII-scrubbed regression fixture exporter (`kv-dive replay`).
//!
//! Reads per-turn JSONL records from `turns.jsonl` (supporting both rich v0.2.1+ traces and
//! legacy v0.2.0 traces), prints fleet latency/KV-cache diagnostics and per-turn timelines,
//! and optionally exports anonymized regression fixtures safe for bug reports or CI.

use anyhow::{Context, Result};
use kv_core::runtime::trace::{
    default_trace_path_ignoring_disable, load_trace_records, scrub_pii_text, ToolStepTrace,
    TurnTraceRecord,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ReplayOptions {
    pub last: usize,
    pub file: Option<PathBuf>,
    pub slowest: bool,
    pub anomalies_only: bool,
    pub json: bool,
    pub export_fixture: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FleetSummary {
    pub total_turns: usize,
    pub displayed_turns: usize,
    pub skipped_malformed_lines: usize,
    pub elapsed_p50_ms: u64,
    pub elapsed_p90_ms: u64,
    pub ttfa_p50_ms: u64,
    pub ttfa_p90_ms: u64,
    pub mean_kv_hit_pct: f64,
    pub prewarm_hit_pct: f64,
    pub mean_decode_tok_s: f64,
    pub total_kv_evictions: usize,
    pub routes: BTreeMap<String, usize>,
    pub anomalies: BTreeMap<String, usize>,
    pub hints: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplayTurnView {
    pub index: usize,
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
    pub llm_calls: usize,
    pub llm_ms: u64,
    pub prefill_ms: u64,
    pub decode_ms: u64,
    pub tool_ms: u64,
    pub decode_tok_s: f64,
    pub kv_evictions: usize,
    pub tool_steps: Vec<ToolStepTrace>,
    pub anomaly_flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplayReport {
    pub schema_version: u32,
    pub trace_path: String,
    pub summary: FleetSummary,
    pub turns: Vec<ReplayTurnView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AnonymizedFixture {
    pub schema_version: u32,
    pub generator: String,
    pub summary: FleetSummary,
    pub cases: Vec<AnonymizedFixtureCase>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AnonymizedFixtureCase {
    pub case_id: String,
    pub ts_offset_ms: u64,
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
    pub llm_calls: usize,
    pub llm_ms: u64,
    pub prefill_ms: u64,
    pub decode_ms: u64,
    pub tool_ms: u64,
    pub decode_tok_s: f64,
    pub kv_evictions: usize,
    pub tool_steps: Vec<ToolStepTrace>,
    pub anomaly_flags: Vec<String>,
}

pub fn run_replay(opts: ReplayOptions) -> Result<()> {
    let path = opts
        .file
        .clone()
        .or_else(default_trace_path_ignoring_disable)
        .context("could not resolve default trace path")?;

    if !path.exists() {
        if opts.json {
            let empty = build_report(&path, &[], 0, &opts);
            println!("{}", serde_json::to_string_pretty(&empty)?);
        } else {
            println!("No trace file found at {}.", path.display());
            println!("Run a turn with DIVE_TRACE enabled (default) to record turns.jsonl.");
        }
        return Ok(());
    }

    let (records, skipped) = load_trace_records(&path)
        .with_context(|| format!("failed to read trace file {}", path.display()))?;
    let report = build_report(&path, &records, skipped, &opts);

    if let Some(ref out_path) = opts.export_fixture {
        let fixture = build_anonymized_fixture(&records, &report.summary, &opts);
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let body = serde_json::to_string_pretty(&fixture)?;
        fs::write(out_path, body)
            .with_context(|| format!("failed to write fixture {}", out_path.display()))?;
        if !opts.json {
            println!(
                "Exported {} PII-scrubbed fixture case(s) to {}",
                fixture.cases.len(),
                out_path.display()
            );
        }
    }

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human_report(&report);
    }
    Ok(())
}

pub fn build_report(
    path: &Path,
    records: &[TurnTraceRecord],
    skipped_malformed_lines: usize,
    opts: &ReplayOptions,
) -> ReplayReport {
    let selected = select_records(records, opts);
    let summary = summarize_records(records, selected.len(), skipped_malformed_lines);
    let turns = selected
        .into_iter()
        .map(|(idx, r)| ReplayTurnView {
            index: idx + 1,
            ts_epoch_ms: r.ts_epoch_ms,
            version: r.version.clone(),
            route: r.route.clone(),
            turn_mode: r.turn_mode.clone(),
            elapsed_ms: r.elapsed_ms,
            ttfa_ms: r.ttfa_ms,
            actions: r.actions,
            kv_hit_pct: r.kv_hit_pct,
            prompt_tokens: r.prompt_tokens,
            cached_tokens: r.cached_tokens,
            prewarm_hit: r.prewarm_hit,
            cancelled: r.cancelled,
            llm_calls: r.llm_calls,
            llm_ms: r.llm_ms,
            prefill_ms: r.prefill_ms,
            decode_ms: r.decode_ms,
            tool_ms: r.tool_ms,
            decode_tok_s: r.decode_tok_s,
            kv_evictions: r.kv_evictions,
            tool_steps: r.tool_steps.clone(),
            anomaly_flags: r.effective_anomalies(),
        })
        .collect();
    ReplayReport {
        schema_version: 1,
        trace_path: path.display().to_string(),
        summary,
        turns,
    }
}

pub fn build_anonymized_fixture(
    records: &[TurnTraceRecord],
    summary: &FleetSummary,
    opts: &ReplayOptions,
) -> AnonymizedFixture {
    let selected = select_records(records, opts);
    let base_ts = selected
        .iter()
        .map(|(_, r)| r.ts_epoch_ms)
        .min()
        .unwrap_or(0);
    let cases = selected
        .into_iter()
        .enumerate()
        .map(|(i, (_, r))| AnonymizedFixtureCase {
            case_id: format!("turn-{:03}", i + 1),
            ts_offset_ms: r.ts_epoch_ms.saturating_sub(base_ts),
            version: scrub_pii_text(&r.version),
            route: scrub_pii_text(&r.route),
            turn_mode: scrub_pii_text(&r.turn_mode),
            elapsed_ms: r.elapsed_ms,
            ttfa_ms: r.ttfa_ms,
            actions: r.actions,
            kv_hit_pct: r.kv_hit_pct,
            prompt_tokens: r.prompt_tokens,
            cached_tokens: r.cached_tokens,
            prewarm_hit: r.prewarm_hit,
            cancelled: r.cancelled,
            spoken_chars: r.spoken_chars,
            reply_chars: r.reply_chars,
            llm_calls: r.llm_calls,
            llm_ms: r.llm_ms,
            prefill_ms: r.prefill_ms,
            decode_ms: r.decode_ms,
            tool_ms: r.tool_ms,
            decode_tok_s: r.decode_tok_s,
            kv_evictions: r.kv_evictions,
            tool_steps: r
                .tool_steps
                .iter()
                .map(|s| ToolStepTrace {
                    name: scrub_pii_text(&s.name),
                    duration_ms: s.duration_ms,
                    ok: s.ok,
                })
                .collect(),
            anomaly_flags: r
                .effective_anomalies()
                .into_iter()
                .map(|f| scrub_pii_text(&f))
                .collect(),
        })
        .collect();
    AnonymizedFixture {
        schema_version: 1,
        generator: format!("kv-dive-replay/{}", env!("CARGO_PKG_VERSION")),
        summary: summary.clone(),
        cases,
    }
}

fn select_records<'a>(
    records: &'a [TurnTraceRecord],
    opts: &ReplayOptions,
) -> Vec<(usize, &'a TurnTraceRecord)> {
    let mut indexed: Vec<(usize, &TurnTraceRecord)> = records.iter().enumerate().collect();
    if opts.anomalies_only {
        indexed.retain(|(_, r)| !r.effective_anomalies().is_empty());
    }
    if opts.slowest {
        indexed.sort_by(|a, b| b.1.elapsed_ms.cmp(&a.1.elapsed_ms).then(b.0.cmp(&a.0)));
        indexed.truncate(opts.last.max(1));
    } else {
        let limit = opts.last.max(1);
        if indexed.len() > limit {
            indexed = indexed.split_off(indexed.len() - limit);
        }
    }
    indexed
}

fn summarize_records(
    records: &[TurnTraceRecord],
    displayed_turns: usize,
    skipped_malformed_lines: usize,
) -> FleetSummary {
    let mut elapsed: Vec<u64> = records.iter().map(|r| r.elapsed_ms).collect();
    let mut ttfa: Vec<u64> = records
        .iter()
        .filter(|r| r.ttfa_ms > 0)
        .map(|r| r.ttfa_ms)
        .collect();
    elapsed.sort_unstable();
    ttfa.sort_unstable();

    let kv_samples: Vec<f64> = records
        .iter()
        .filter(|r| r.prompt_tokens > 0)
        .map(|r| r.kv_hit_pct)
        .collect();
    let mean_kv_hit_pct = if kv_samples.is_empty() {
        0.0
    } else {
        round1(kv_samples.iter().sum::<f64>() / kv_samples.len() as f64)
    };

    let prewarm_hits = records.iter().filter(|r| r.prewarm_hit).count();
    let prewarm_hit_pct = if records.is_empty() {
        0.0
    } else {
        round1((prewarm_hits as f64 / records.len() as f64) * 100.0)
    };

    let tok_s_samples: Vec<f64> = records
        .iter()
        .filter(|r| r.decode_tok_s > 0.0)
        .map(|r| r.decode_tok_s)
        .collect();
    let mean_decode_tok_s = if tok_s_samples.is_empty() {
        0.0
    } else {
        round1(tok_s_samples.iter().sum::<f64>() / tok_s_samples.len() as f64)
    };

    let total_kv_evictions: usize = records.iter().map(|r| r.kv_evictions).sum();
    let mut routes: BTreeMap<String, usize> = BTreeMap::new();
    let mut anomalies: BTreeMap<String, usize> = BTreeMap::new();
    let mut failing_tools: BTreeMap<String, usize> = BTreeMap::new();

    for r in records {
        *routes.entry(r.route.clone()).or_insert(0) += 1;
        for f in r.effective_anomalies() {
            *anomalies.entry(f).or_insert(0) += 1;
        }
        for s in &r.tool_steps {
            if !s.ok {
                *failing_tools.entry(s.name.clone()).or_insert(0) += 1;
            }
        }
    }

    let mut hints = Vec::new();
    let n = records.len();
    if n > 0 {
        let low_kv = anomalies.get("LOW_KV_HIT").copied().unwrap_or(0);
        if low_kv > 0 && low_kv * 5 >= n {
            hints.push(format!(
                "LOW_KV_HIT on {}/{} turns: verify KVMem --history-reuse and DIVE_KVCACHE=1.",
                low_kv, n
            ));
        }
        let slow_ttfa = anomalies.get("SLOW_TTFA").copied().unwrap_or(0);
        if slow_ttfa > 0 && slow_ttfa * 4 >= n {
            hints.push(format!(
                "SLOW_TTFA (>=3s) on {}/{} turns: check vision_preencode and tight-VRAM expert cache ratio.",
                slow_ttfa, n
            ));
        }
        if total_kv_evictions > 0 {
            hints.push(format!(
                "Observed {} KV eviction(s): consider raising KVMem --budget or enabling KVMEM_STALE_VISION_KEEP_RECENT=2.",
                total_kv_evictions
            ));
        }
        if !failing_tools.is_empty() {
            let list: Vec<String> = failing_tools
                .iter()
                .map(|(k, v)| format!("{}({})", k, v))
                .collect();
            hints.push(format!("Tool errors recorded: {}.", list.join(", ")));
        }
    }

    FleetSummary {
        total_turns: n,
        displayed_turns,
        skipped_malformed_lines,
        elapsed_p50_ms: percentile(&elapsed, 50),
        elapsed_p90_ms: percentile(&elapsed, 90),
        ttfa_p50_ms: percentile(&ttfa, 50),
        ttfa_p90_ms: percentile(&ttfa, 90),
        mean_kv_hit_pct,
        prewarm_hit_pct,
        mean_decode_tok_s,
        total_kv_evictions,
        routes,
        anomalies,
        hints,
    }
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn print_human_report(report: &ReplayReport) {
    let s = &report.summary;
    println!("KV-Dive Trace Replay  ({})", report.trace_path);
    println!(
        "Turns: {} total (showing {}){}",
        s.total_turns,
        s.displayed_turns,
        if s.skipped_malformed_lines > 0 {
            format!(", skipped {} malformed line(s)", s.skipped_malformed_lines)
        } else {
            String::new()
        }
    );
    if s.total_turns == 0 {
        println!("No valid turn records found.");
        return;
    }
    println!(
        "Latency: wall P50={}ms P90={}ms | TTFA P50={}ms P90={}ms | mean KV hit={:.1}% | prewarm={:.1}%{}",
        s.elapsed_p50_ms,
        s.elapsed_p90_ms,
        s.ttfa_p50_ms,
        s.ttfa_p90_ms,
        s.mean_kv_hit_pct,
        s.prewarm_hit_pct,
        if s.mean_decode_tok_s > 0.0 {
            format!(" | decode={:.1} tok/s", s.mean_decode_tok_s)
        } else {
            String::new()
        }
    );
    if !s.routes.is_empty() {
        let routes_str: Vec<String> = s
            .routes
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect();
        println!("Routes:  {}", routes_str.join("  "));
    }
    if !s.anomalies.is_empty() {
        let anom_str: Vec<String> = s
            .anomalies
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect();
        println!("Flags:   {}", anom_str.join("  "));
    }
    for hint in &s.hints {
        println!("Hint:    {}", hint);
    }
    println!();
    if report.turns.is_empty() {
        println!("(No turns matched the active filter.)");
        return;
    }
    println!(
        "{:>4}  {:<10} {:>8} {:>7} {:>6} {:>4}  {:<28} FLAGS",
        "#", "ROUTE", "WALL", "TTFA", "KV%", "ACT", "BREAKDOWN"
    );
    for t in &report.turns {
        let breakdown = if t.llm_calls > 0 || !t.tool_steps.is_empty() {
            format!(
                "llm={}ms(pf={},dc={}) tool={}ms",
                t.llm_ms, t.prefill_ms, t.decode_ms, t.tool_ms
            )
        } else {
            format!("tok={} cached={}", t.prompt_tokens, t.cached_tokens)
        };
        let flags = if t.anomaly_flags.is_empty() {
            "OK".to_string()
        } else {
            t.anomaly_flags.join(",")
        };
        println!(
            "{:>4}  {:<10} {:>6}ms {:>5}ms {:>5.1}% {:>4}  {:<28} {}",
            t.index,
            truncate(&t.route, 10),
            t.elapsed_ms,
            t.ttfa_ms,
            t.kv_hit_pct,
            t.actions,
            truncate(&breakdown, 28),
            flags
        );
        if !t.tool_steps.is_empty() {
            let chain: Vec<String> = t
                .tool_steps
                .iter()
                .take(8)
                .map(|st| {
                    if st.ok {
                        format!("{}({}ms)", st.name, st.duration_ms)
                    } else {
                        format!("{}({}ms,ERR)", st.name, st.duration_ms)
                    }
                })
                .collect();
            let more = if t.tool_steps.len() > 8 {
                format!(" +{} more", t.tool_steps.len() - 8)
            } else {
                String::new()
            };
            println!("      tools: {}{}", chain.join(" -> "), more);
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(
        ts: u64,
        route: &str,
        elapsed_ms: u64,
        ttfa_ms: u64,
        kv_hit_pct: f64,
        tool_ok: bool,
    ) -> TurnTraceRecord {
        TurnTraceRecord {
            ts_epoch_ms: ts,
            version: "0.2.0".into(),
            route: route.into(),
            turn_mode: "normal".into(),
            elapsed_ms,
            ttfa_ms,
            actions: 2,
            kv_hit_pct,
            prompt_tokens: 2400,
            cached_tokens: ((2400.0 * kv_hit_pct) / 100.0) as u64,
            prewarm_hit: kv_hit_pct >= 80.0,
            cancelled: false,
            spoken_chars: 14,
            reply_chars: 22,
            llm_calls: 2,
            llm_ms: elapsed_ms.saturating_sub(150),
            prefill_ms: ttfa_ms,
            decode_ms: elapsed_ms.saturating_sub(ttfa_ms + 150),
            tool_ms: 150,
            decode_tok_s: 38.5,
            kv_evictions: 0,
            tier_fast_calls: 0,
            tier_strong_calls: 0,
            tier_escalations: 0,
            recovery_interventions: 0,
            extended_steps_used: 0,
            tool_steps: vec![ToolStepTrace {
                name: "click_point".into(),
                duration_ms: 90,
                ok: tool_ok,
            }],
            anomaly_flags: vec![],
            spoken_preview: Some(format!("open {}{}secret\\notes.txt", "C:\\", "Users\\")),
            reply_preview: Some("sent to user@private.example.org".into()),
        }
    }

    #[test]
    fn replay_filters_slowest_and_anomalies_and_scrubs_fixture_pii() {
        let recs = vec![
            sample_record(1000, "controls", 900, 220, 96.0, true),
            sample_record(2000, "agent", 5200, 3400, 58.0, false),
            sample_record(3500, "agent", 1800, 450, 92.0, true),
        ];

        let opts_slow = ReplayOptions {
            last: 2,
            file: None,
            slowest: true,
            anomalies_only: false,
            json: false,
            export_fixture: None,
        };
        let rep = build_report(Path::new("/tmp/turns.jsonl"), &recs, 0, &opts_slow);
        assert_eq!(rep.summary.total_turns, 3);
        assert_eq!(rep.turns.len(), 2);
        assert_eq!(rep.turns[0].elapsed_ms, 5200);
        assert_eq!(rep.turns[1].elapsed_ms, 1800);

        let opts_anom = ReplayOptions {
            last: 10,
            file: None,
            slowest: false,
            anomalies_only: true,
            json: false,
            export_fixture: None,
        };
        let rep_anom = build_report(Path::new("/tmp/turns.jsonl"), &recs, 0, &opts_anom);
        assert_eq!(rep_anom.turns.len(), 1);
        assert!(rep_anom.turns[0].anomaly_flags.contains(&"TOOL_ERROR".to_string()));
        assert!(rep_anom.turns[0].anomaly_flags.contains(&"LOW_KV_HIT".to_string()));

        let fixture = build_anonymized_fixture(&recs, &rep.summary, &opts_anom);
        let serialized = serde_json::to_string(&fixture).unwrap();
        assert_eq!(fixture.cases.len(), 1);
        assert_eq!(fixture.cases[0].ts_offset_ms, 0);
        // Raw spoken/reply previews must NEVER appear in exported fixtures!
        assert!(!serialized.contains("secret"));
        assert!(!serialized.contains("private.example.org"));
        assert!(!serialized.contains("spoken_preview"));
    }
}
