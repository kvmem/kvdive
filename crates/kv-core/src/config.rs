//! Unified runtime configuration snapshot & validation (`--dump-config`).
//!
//! Centralizes environment variable parsing, range validation, and safe diagnostic dumping
//! so CLI subcommands (`--dump-config`, `doctor`, `init`) and runtime modules share a single
//! source of truth instead of scattered ad-hoc `std::env::var` lookups.

use crate::types::{
    clamp_max_extended_steps, EngineConfig, FastRouteMode, ThinkingMode, DEFAULT_AGENT_BASE_STEPS,
    MAX_ALLOWED_EXTENDED_STEPS, MAX_THINKING_BUDGET,
};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeConfigSnapshot {
    pub version: String,
    pub kvmem_url: String,
    pub model: String,
    pub api_mode: String,
    pub dual_model_tiering: bool,
    pub fast_model: Option<String>,
    pub fast_url: Option<String>,
    pub fast_api_mode: Option<String>,
    pub tiered_thinking: bool,
    pub max_extended_steps: usize,
    pub allow_desktop_apps: bool,
    pub allow_system_input: bool,
    pub confirm_destructive: bool,
    pub shell_actions: bool,
    pub fast_route_mode: String,
    pub fast_dsl_mode: String,
    pub system_audio_enabled: bool,
    pub compact_enabled: bool,
    pub visual_enabled: bool,
    pub window_visual_refine: bool,
    pub visual_max_edge: u32,
    pub visual_followup_edge: u32,
    pub overlay_max_edge: u32,
    pub vision_window_max: usize,
    pub thinking_mode: String,
    pub thinking_effort: Option<String>,
    pub thinking_budget: u32,
    pub adaptive_think_budget: bool,
    pub hud_enabled: bool,
    pub hud_native: bool,
    pub sound_enabled: bool,
    pub takeover_enabled: bool,
    pub vad_threshold: f32,
    pub vad_silence_ms: u32,
    pub vad_adaptive_pause: bool,
    pub vad_adaptive_grace_ms: u32,
    pub vad_max_silence_ms: u32,
    pub vad_preroll_ms: u32,
    pub chatter_guard: bool,
    pub asr_repair: bool,
    pub voice_mode: String,
    pub echo_suppress: String,
    pub media_guard: String,
    pub voice_idle_sec: u32,
    pub stream_asr: bool,
    pub asr_backend: String,
    pub worker_configured: bool,
    pub worker_adapter: Option<String>,
    pub worker_concurrency: usize,
    pub async_worker: bool,
    pub local_tools: Vec<String>,
    pub trace_enabled: bool,
    pub trace_path: Option<String>,
    pub warnings: Vec<String>,
}

fn env_bool(key: &str, default: bool) -> bool {
    match std::env::var(key) {
        Ok(v) => {
            let t = v.trim();
            if t.is_empty() {
                default
            } else {
                t != "0" && !t.eq_ignore_ascii_case("false")
            }
        }
        Err(_) => default,
    }
}

fn env_u32_clamped(key: &str, default: u32, lo: u32, hi: u32, warnings: &mut Vec<String>) -> u32 {
    match std::env::var(key) {
        Ok(raw) if !raw.trim().is_empty() => match raw.trim().parse::<u32>() {
            Ok(v) if (lo..=hi).contains(&v) => v,
            Ok(v) => {
                let c = v.clamp(lo, hi);
                warnings.push(format!("{}={} out of range [{}..={}]; clamped to {}", key, v, lo, hi, c));
                c
            }
            Err(_) => {
                warnings.push(format!("{}={:?} invalid integer; using default {}", key, raw, default));
                default
            }
        },
        _ => default,
    }
}

fn env_f32_clamped(key: &str, default: f32, lo: f32, hi: f32, warnings: &mut Vec<String>) -> f32 {
    match std::env::var(key) {
        Ok(raw) if !raw.trim().is_empty() => match raw.trim().parse::<f32>() {
            Ok(v) if v.is_finite() && (lo..=hi).contains(&v) => v,
            Ok(v) if v.is_finite() => {
                let c = v.clamp(lo, hi);
                warnings.push(format!("{}={} out of range [{:.2}..={:.2}]; clamped to {:.2}", key, v, lo, hi, c));
                c
            }
            _ => {
                warnings.push(format!("{}={:?} invalid float; using default {:.2}", key, raw, default));
                default
            }
        },
        _ => default,
    }
}

impl RuntimeConfigSnapshot {
    pub fn from_engine_config(cfg: &EngineConfig) -> Self {
        let mut warnings = Vec::new();
        let vad_threshold = env_f32_clamped("DIVE_VAD_THRESHOLD", 0.45, 0.20, 0.90, &mut warnings);
        let vad_silence_ms = env_u32_clamped("DIVE_VAD_SILENCE_MS", 750, 300, 2500, &mut warnings);
        let vad_adaptive_pause = env_bool("DIVE_VAD_ADAPTIVE_PAUSE", true);
        let vad_adaptive_grace_ms =
            env_u32_clamped("DIVE_VAD_ADAPTIVE_GRACE_MS", 450, 0, 1200, &mut warnings);
        let vad_max_silence_ms = env_u32_clamped(
            "DIVE_VAD_MAX_SILENCE_MS",
            1400,
            vad_silence_ms,
            3000,
            &mut warnings,
        );
        let vad_preroll_ms = env_u32_clamped("DIVE_VAD_PREROLL_MS", 650, 150, 2000, &mut warnings);
        let chatter_guard = env_bool("DIVE_CHATTER_GUARD", true);
        let asr_repair = env_bool("DIVE_ASR_REPAIR", true);
        let vision_window_max =
            env_u32_clamped("DIVE_VISION_WINDOW_MAX", 28, 0, 64, &mut warnings) as usize;
        let visual_followup_edge =
            env_u32_clamped("DIVE_VISUAL_FOLLOWUP_EDGE", 896, 384, 1920, &mut warnings);
        let worker_concurrency =
            env_u32_clamped("DIVE_WORKER_CONCURRENCY", 1, 1, 8, &mut warnings) as usize;
        let _ = env_u32_clamped(
            "DIVE_THINK_BUDGET",
            cfg.thinking_budget,
            0,
            MAX_THINKING_BUDGET,
            &mut warnings,
        );
        let _ = env_u32_clamped(
            "DIVE_ADAPTIVE_THINK_BUDGET",
            cfg.thinking_budget,
            0,
            MAX_THINKING_BUDGET,
            &mut warnings,
        );
        let _ = env_u32_clamped(
            "DIVE_MAX_EXTENDED_STEPS",
            cfg.max_extended_steps as u32,
            DEFAULT_AGENT_BASE_STEPS as u32,
            MAX_ALLOWED_EXTENDED_STEPS as u32,
            &mut warnings,
        );
        let _ = env_u32_clamped("DIVE_TIERED_THINK_LOW", 0, 0, 64, &mut warnings);
        let _ = env_u32_clamped("DIVE_TIERED_THINK_HIGH", 384, 128, 4096, &mut warnings);
        if let Ok(raw) = std::env::var("DIVE_FAST_API_MODE") {
            if !raw.trim().is_empty() && kv_client::LlmApiMode::parse_strict(&raw).is_none() {
                warnings.push(format!(
                    "DIVE_FAST_API_MODE={:?} invalid; falling back to primary api_mode {}",
                    raw,
                    cfg.api_mode.as_str()
                ));
            }
        }

        if let Ok(raw) = std::env::var("DIVE_FAST_MODE") {
            if !raw.trim().is_empty() && FastRouteMode::parse_env_value(&raw).is_none() {
                warnings.push(format!(
                    "DIVE_FAST_MODE={:?} invalid (expected slim|direct|full); using {}",
                    raw,
                    cfg.effective_fast_route_mode().as_str()
                ));
            }
        }
        if !cfg.kvmem_url.starts_with("http://127.0.0.1")
            && !cfg.kvmem_url.starts_with("http://localhost")
            && !cfg.kvmem_url.starts_with("https://")
        {
            warnings.push(format!(
                "KVMEM_URL ({}) is neither loopback nor HTTPS — desktop observations may leave this host unencrypted",
                cfg.kvmem_url
            ));
        }

        let thinking = cfg.thinking_settings();
        let trace_path = crate::runtime::trace::resolve_trace_path();
        let dual_model_tiering = cfg.tiered.is_dual_model_enabled();
        let fast_model = dual_model_tiering
            .then(|| cfg.tiered.effective_fast_model(&cfg.model).to_string());
        let fast_url = dual_model_tiering
            .then(|| cfg.tiered.effective_fast_url(&cfg.kvmem_url).to_string());
        let fast_api_mode = dual_model_tiering
            .then(|| cfg.tiered.effective_fast_api_mode(cfg.api_mode).as_str().to_string());
        let max_extended_steps = clamp_max_extended_steps(cfg.max_extended_steps);
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            kvmem_url: cfg.kvmem_url.clone(),
            model: cfg.model.clone(),
            api_mode: cfg.api_mode.as_str().to_string(),
            dual_model_tiering,
            fast_model,
            fast_url,
            fast_api_mode,
            tiered_thinking: cfg.tiered.tiered_thinking,
            max_extended_steps,
            allow_desktop_apps: cfg.allow_apps,
            allow_system_input: cfg.allow_system_input,
            confirm_destructive: cfg.confirm_destructive,
            shell_actions: cfg.shell_actions,
            fast_route_mode: cfg.effective_fast_route_mode().as_str().to_string(),
            fast_dsl_mode: cfg.fast_dsl_mode.as_str().to_string(),
            system_audio_enabled: cfg.system_audio_enabled,
            compact_enabled: cfg.effective_compact_enabled(),
            visual_enabled: cfg.visual_enabled,
            window_visual_refine: cfg.window_visual_refine,
            visual_max_edge: cfg.visual_max_edge,
            visual_followup_edge,
            overlay_max_edge: cfg.overlay_max_edge,
            vision_window_max,
            thinking_mode: thinking.mode.as_str().to_string(),
            thinking_effort: thinking.effort,
            thinking_budget: thinking.budget,
            adaptive_think_budget: thinking.mode == ThinkingMode::Adaptive && thinking.budget > 0,
            hud_enabled: env_bool("DIVE_HUD", true),
            hud_native: env_bool("DIVE_HUD_NATIVE", false),
            sound_enabled: env_bool("DIVE_SOUND", true),
            takeover_enabled: env_bool("DIVE_TAKEOVER", true),
            vad_threshold,
            vad_silence_ms,
            vad_adaptive_pause,
            vad_adaptive_grace_ms,
            vad_max_silence_ms,
            vad_preroll_ms,
            chatter_guard,
            asr_repair,
            voice_mode: std::env::var("DIVE_VOICE_MODE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "session".into()),
            echo_suppress: std::env::var("DIVE_ECHO_SUPPRESS")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "aec".into()),
            media_guard: std::env::var("DIVE_MEDIA_GUARD")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "auto".into()),
            voice_idle_sec: env_u32_clamped("DIVE_VOICE_IDLE_SEC", 180, 0, 3600, &mut warnings),
            stream_asr: env_bool("DIVE_STREAM_ASR", true),
            asr_backend: std::env::var("DIVE_ASR_BACKEND").unwrap_or_else(|_| "auto".into()),
            worker_configured: cfg.worker.is_some(),
            worker_adapter: cfg
                .worker
                .as_ref()
                .map(|w| crate::planner::worker_adapter::resolve_adapter_kind(w).as_str().to_string()),
            worker_concurrency,
            async_worker: cfg.async_worker,
            local_tools: crate::planner::worker_adapter::probe_local_capabilities()
                .tools
                .clone(),
            trace_enabled: trace_path.is_some(),
            trace_path: trace_path.map(|p| p.to_string_lossy().into_owned()),
            warnings,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_config_snapshot_serializes_cleanly() {
        let cfg = EngineConfig {
            kvmem_url: "http://127.0.0.1:18200".into(),
            fast_enabled: true,
            fast_route_mode: FastRouteMode::Slim,
            compact_enabled: true,
            ..Default::default()
        };
        let snap = RuntimeConfigSnapshot::from_engine_config(&cfg);
        let json = serde_json::to_value(&snap).expect("serialize");
        assert_eq!(json["kvmem_url"], "http://127.0.0.1:18200");
        assert_eq!(json["thinking_mode"], "adaptive");
        assert_eq!(json["thinking_budget"], 256);
        assert_eq!(json["fast_route_mode"], "slim");
        assert_eq!(json["compact_enabled"], false);
        assert!(json["hud_enabled"].is_boolean());
        assert!(json["vad_silence_ms"].as_u64().unwrap() >= 250);
        assert_eq!(json["dual_model_tiering"], false);
        assert_eq!(json["tiered_thinking"], false);
        assert_eq!(json["max_extended_steps"], 64);

        let mut tiered_cfg = cfg;
        tiered_cfg.model = "strong-35b".into();
        tiered_cfg.tiered.fast_model = Some("compact-7b".into());
        tiered_cfg.tiered.fast_url = Some("http://127.0.0.1:18210".into());
        tiered_cfg.tiered.tiered_thinking = true;
        tiered_cfg.max_extended_steps = 56;
        let tsnap = RuntimeConfigSnapshot::from_engine_config(&tiered_cfg);
        let tjson = serde_json::to_value(&tsnap).expect("serialize tiered");
        assert_eq!(tjson["dual_model_tiering"], true);
        assert_eq!(tjson["fast_model"], "compact-7b");
        assert_eq!(tjson["fast_url"], "http://127.0.0.1:18210");
        assert_eq!(tjson["tiered_thinking"], true);
        assert_eq!(tjson["max_extended_steps"], 56);
    }
}
