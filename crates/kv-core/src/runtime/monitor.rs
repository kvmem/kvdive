//! Per-turn speed metrics shared by CLI, MCP, and the privacy-safe trace.
//!
//! Rates are calculated from measured wall-clock intervals. Decode token rate uses the
//! decode-only interval (`decode_ms`), while action and end-to-end token rates use the
//! complete turn interval (`wall_time_ms`). A zero denominator produces `0.0`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SpeedMetrics {
    pub wall_time_ms: u64,
    pub ttfa_ms: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub actions: usize,
    pub llm_calls: usize,
    pub tool_calls: usize,
    pub prefill_ms: u64,
    pub decode_ms: u64,
    pub tool_ms: u64,
    pub kv_hit_pct: f64,
    pub tokens_per_second: f64,
    pub tokens_per_minute: f64,
    pub end_to_end_tokens_per_second: f64,
    pub actions_per_second: f64,
    pub actions_per_minute: f64,
    pub llm_calls_per_second: f64,
    pub tool_calls_per_second: f64,
}

impl SpeedMetrics {
    #[allow(clippy::too_many_arguments)]
    pub fn from_measurements(
        wall_time_ms: u64,
        ttfa_ms: u64,
        prompt_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
        actions: usize,
        llm_calls: usize,
        tool_calls: usize,
        prefill_ms: u64,
        decode_ms: u64,
        tool_ms: u64,
    ) -> Self {
        let kv_hit_pct = if prompt_tokens > 0 {
            ((cached_tokens as f64 / prompt_tokens as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        let tokens_per_second = rate(completion_tokens as f64, decode_ms);
        let wall_tokens_per_second = rate(completion_tokens as f64, wall_time_ms);
        let actions_per_second = rate(actions as f64, wall_time_ms);
        let llm_calls_per_second = rate(llm_calls as f64, wall_time_ms);
        let tool_calls_per_second = rate(tool_calls as f64, wall_time_ms);

        Self {
            wall_time_ms,
            ttfa_ms,
            prompt_tokens,
            cached_tokens,
            completion_tokens,
            actions,
            llm_calls,
            tool_calls,
            prefill_ms,
            decode_ms,
            tool_ms,
            kv_hit_pct,
            tokens_per_second,
            tokens_per_minute: rate_per_minute(completion_tokens as f64, decode_ms),
            end_to_end_tokens_per_second: wall_tokens_per_second,
            actions_per_second,
            actions_per_minute: rate_per_minute(actions as f64, wall_time_ms),
            llm_calls_per_second,
            tool_calls_per_second,
        }
    }
}

fn rate(count: f64, elapsed_ms: u64) -> f64 {
    if count <= 0.0 || elapsed_ms == 0 {
        0.0
    } else {
        round_one_decimal(count / (elapsed_ms as f64 / 1000.0))
    }
}

fn rate_per_minute(count: f64, elapsed_ms: u64) -> f64 {
    if count <= 0.0 || elapsed_ms == 0 {
        0.0
    } else {
        round_one_decimal(count * 60_000.0 / elapsed_ms as f64)
    }
}

fn round_one_decimal(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_decode_and_wall_clock_rates() {
        let metrics =
            SpeedMetrics::from_measurements(2_000, 350, 1_000, 850, 40, 3, 2, 4, 350, 1_000, 800);
        assert_eq!(metrics.tokens_per_second, 40.0);
        assert_eq!(metrics.tokens_per_minute, 2_400.0);
        assert_eq!(metrics.end_to_end_tokens_per_second, 20.0);
        assert_eq!(metrics.actions_per_second, 1.5);
        assert_eq!(metrics.actions_per_minute, 90.0);
        assert_eq!(metrics.llm_calls_per_second, 1.0);
        assert_eq!(metrics.tool_calls_per_second, 2.0);
        assert_eq!(metrics.kv_hit_pct, 85.0);
    }

    #[test]
    fn zero_duration_and_empty_counts_are_safe() {
        let metrics = SpeedMetrics::from_measurements(0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
        assert_eq!(metrics.tokens_per_second, 0.0);
        assert_eq!(metrics.actions_per_minute, 0.0);
        assert_eq!(metrics.kv_hit_pct, 0.0);
    }
}
