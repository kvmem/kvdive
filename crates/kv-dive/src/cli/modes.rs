//! Runtime modes (`--mic`, `--chat`, `--mcp`, `--check`, `--test-audio`) and HUD/worker bridges.

use anyhow::Result;
use kv_audio::asr::{find_sensevoice_assets, has_qwen_asr_assets};
use kv_audio::capture::list_inputs;
use kv_audio::vad::{find_sherpa_lib, SherpaLib};
use kv_audio::{
    resolve_audio_guard_policy, AsrBackendKind, AsrRuntimeConfig, AudioGuardInput, AudioGuardMode,
    EchoSuppressMode, ResolvedAudioGuard, VoiceEvent, VoiceMode, VoicePipeline,
};
use kv_client::{KvMemClient, LlmApiMode};
use kv_core::audit::{AuditActionKind, AuditLogger, AuditOutcome, SnapshotStore};
use kv_core::hud_hub::{
    HudAuditEntryView, HudDetectedWorkerView, HudEndpointProfileView, HudRoutineParamView,
    HudRoutineView, HudSettingsPatch, HudSettingsState, HudUndoFeedback, HudUndoSnapshotView,
    HudVoiceTestState, HudWorkerSessionView,
};
use kv_core::mcp::McpServer;
use kv_core::planner::worker_adapter::{
    adapter_capabilities, detect_installed_workers, resolve_adapter_kind, worker_preset_config,
};
use kv_core::prefs::{
    default_settings_write_path, load_preferences, normalize_asr_backend, normalize_asr_lang,
    normalize_dock_corner, normalize_saved_endpoints, parse_hotwords_str, parse_user_habits_str,
    save_preferences_patch, Preferences, PreferencesPatch, SavedEndpointProfile,
};
use kv_core::routine::{
    expand_user_path, list_all_routines, resolve_routine, resolve_routine_by_id_or_path,
    ResolvedStep,
};
use kv_core::runtime::engine::{DesktopEngine, PreviewAction, VisualDirtyReason};
use kv_core::runtime::intent::{TurnMode, TurnTracker};
use kv_core::types::{
    clamp_thinking_budget, normalize_thinking_effort, ActivityEvent, ActivityKind, ConfirmDecision,
    ConfirmRequest, DesktopBackend, EngineConfig, FastRouteMode, HudEvent, HudKvMetrics,
    ThinkingMode, WorkerHudStatus,
};
#[cfg(target_os = "macos")]
use crate::mac::{HudHandle, HudSignal};
#[cfg(target_os = "linux")]
use kv_linux::{HudHandle, HudSignal};
#[cfg(target_os = "windows")]
use kv_win::{HudHandle, HudSignal};

#[cfg(target_os = "windows")]
mod platform_audio {
    pub use kv_win::{
        probe_default_render_endpoint, MediaGuardMode, PlaybackGateEvent, SpeakerPlaybackMonitor,
    };
}
#[cfg(target_os = "linux")]
mod platform_audio {
    pub use kv_linux::{
        probe_default_render_endpoint, MediaGuardMode, PlaybackGateEvent, SpeakerPlaybackMonitor,
    };
}
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

pub fn find_audio_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("DIVE_AUDIO_DIR") {
        let p = PathBuf::from(env_dir);
        if p.is_dir() {
            return p;
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let p = cwd.join("audio");
        if p.is_dir() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().skip(1).take(4) {
            let p = anc.join("audio");
            if p.is_dir() {
                return p;
            }
        }
    }
    PathBuf::from("audio")
}

#[cfg(target_os = "linux")]
pub fn emergency_release_os_inputs() {
    let _ = kv_linux::cancel_and_release_inputs_now();
}

#[cfg(target_os = "macos")]
pub fn emergency_release_os_inputs() {
    crate::mac::cancel_and_release_inputs_now();
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn emergency_release_os_inputs() {}

#[cfg(target_os = "linux")]
pub fn clear_os_input_cancel() {
    kv_linux::clear_input_cancel();
}

#[cfg(target_os = "macos")]
pub fn clear_os_input_cancel() {
    crate::mac::clear_input_cancel();
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn clear_os_input_cancel() {}

pub fn hud_state(hud: &HudHandle, state: &str, label: &str, detail: &str) {
    let clean: String = detail
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(140)
        .collect();
    hud.update(&HudEvent {
        state: state.into(),
        label: label.into(),
        detail: clean,
        sound: false,
        tts: String::new(),
    });
}

pub async fn run_test_audio(wav_path: &PathBuf) -> Result<()> {
    let audio_dir = find_audio_dir();
    let bytes = std::fs::read(wav_path)?;
    let decoded = kv_audio::decode_wav_to_pcm16_16k(&bytes)?;
    let pcm = &decoded.pcm16_16k;

    let lib_path = find_sherpa_lib(&audio_dir).ok_or_else(|| {
        anyhow::anyhow!(
            "sherpa-onnx C-API shared library not found under {}",
            audio_dir.display()
        )
    })?;
    let sherpa_lib = SherpaLib::load(&lib_path)?;
    let mut det =
        kv_audio::vad::UtteranceDetector::from_sherpa_lib(sherpa_lib.clone(), &audio_dir)?;
    let mut padded = vec![0u8; 16000];
    padded.extend_from_slice(pcm);
    padded.extend_from_slice(&vec![0u8; 80000]);

    let mut finals = Vec::new();
    let mut candidates = 0usize;
    for chunk in padded.chunks(1024) {
        for ev in det.feed(chunk) {
            match ev {
                kv_audio::vad::VadOutput::Candidate(_) => candidates += 1,
                kv_audio::vad::VadOutput::Final(seg) => finals.push(seg),
                _ => {}
            }
        }
    }
    if let Some(rem) = det.flush_pending() {
        finals.push(rem);
    }
    println!(
        "VAD OK: candidates={} finals={} first_ms={}",
        candidates,
        finals.len(),
        finals.first().map(|s| s.len() / 32).unwrap_or(0)
    );
    let seg = finals
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("VAD produced 0 final segments"))?;

    let asr = kv_audio::asr::AsrServer::from_audio_dir(audio_dir, Some(sherpa_lib));
    let load_ms = asr.ensure_started(false).await?;
    let res = asr
        .transcribe(&seg, false, tokio_util::sync::CancellationToken::new())
        .await?;
    println!(
        "ASR OK ({}): load_ms={} infer_ms={} audio_ms={} text={}",
        asr.backend_name(),
        load_ms,
        res.ms,
        res.audio_ms,
        res.text
    );
    asr.shutdown().await;
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize)]
struct ReplayWavVadConfigReport {
    silence_ms: u64,
    adaptive_pause: bool,
    adaptive_grace_ms: u64,
    effective_grace_ms: u64,
    short_utterance_ms: u64,
    max_silence_ms: u64,
    chatter_guard: bool,
    asr_repair: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ReplayWavSummary {
    total_vad_segments: usize,
    accepted_commands: usize,
    filtered_chatter_count: usize,
    empty_asr_count: usize,
    repaired_count: usize,
    hints_count: usize,
    merged_pause_extensions: usize,
    total_asr_ms: u64,
    mean_asr_ms: f64,
    p50_asr_ms: u64,
    p90_asr_ms: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ReplayWavSegmentReport {
    index: usize,
    start_ms: u64,
    end_ms: u64,
    duration_ms: u64,
    rms: f32,
    raw_asr: String,
    repaired_asr: String,
    planner_text: String,
    chatter_filtered: bool,
    filter_reason: Option<String>,
    asr_ms: u64,
    reused_preview: bool,
    adaptive_merges: usize,
    token_repairs: Vec<(String, String)>,
    context_hints: Vec<kv_core::asr_repair::RepairHint>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ReplayWavReport {
    wav_path: String,
    input_sample_rate: u32,
    input_channels: u16,
    input_duration_ms: u64,
    asr_backend: String,
    vad_backend: String,
    vad_config: ReplayWavVadConfigReport,
    summary: ReplayWavSummary,
    segments: Vec<ReplayWavSegmentReport>,
}

fn is_silent_tail_for_replay(cand: &[u8], full: &[u8]) -> bool {
    if full.len() < cand.len() || &full[..cand.len()] != cand {
        return false;
    }
    let tail = &full[cand.len()..];
    if tail.len() < 2 {
        return true;
    }
    kv_audio::pcm_s16le_rms(tail) < 0.015
}

fn percentile_u64(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

#[allow(clippy::too_many_arguments)]
async fn finalize_replay_segment(
    index: usize,
    seg_pcm: Vec<u8>,
    span_samples: (usize, usize),
    lead_pad_samples: usize,
    merges: usize,
    cached: &mut Option<(Vec<u8>, kv_audio::asr::AsrResult)>,
    asr: &kv_audio::asr::AsrServer,
    cancel: &tokio_util::sync::CancellationToken,
    prompt_hint: Option<&str>,
    chatter_guard_on: bool,
    repair_on: bool,
    vocab: &kv_core::asr_repair::ScreenVocab,
) -> Result<ReplayWavSegmentReport> {
    let reused_cand = if asr.is_remote() {
        let _ = cached.take();
        None
    } else {
        cached.take().and_then(|(cand_pcm, res)| {
            is_silent_tail_for_replay(&cand_pcm, &seg_pcm).then_some(res)
        })
    };
    let seg_rms = kv_audio::pcm_s16le_rms(&seg_pcm);
    let duration_ms = (seg_pcm.len() / 32) as u64;
    let start_ms = span_samples.0.saturating_sub(lead_pad_samples) as u64 / 16;
    let end_ms = span_samples.1.saturating_sub(lead_pad_samples) as u64 / 16;
    let (res, reused_preview) = match reused_cand {
        Some(r) => (r, true),
        None => {
            let r = asr
                .transcribe_with_prompt(&seg_pcm, false, prompt_hint, cancel.clone())
                .await?;
            (r, false)
        }
    };

    let filter_decision = if chatter_guard_on {
        kv_audio::evaluate_chatter_guard(&res.text, duration_ms, seg_rms)
    } else {
        kv_audio::ChatterDecision::Allow
    };
    let chatter_filtered = filter_decision.is_filtered();
    let filter_reason = filter_decision.reason().map(|r| r.as_str().to_string());

    let repair_out = if repair_on && !chatter_filtered && !res.text.trim().is_empty() {
        kv_core::asr_repair::repair_transcript(&res.text, vocab)
    } else {
        let t = res.text.trim().to_string();
        kv_core::asr_repair::AsrRepairOutcome {
            raw: t.clone(),
            repaired: t.clone(),
            planner_text: t,
            stripped_fillers: Vec::new(),
            token_repairs: Vec::new(),
            context_hints: Vec::new(),
        }
    };

    Ok(ReplayWavSegmentReport {
        index,
        start_ms,
        end_ms,
        duration_ms,
        rms: (seg_rms * 10000.0).round() / 10000.0,
        raw_asr: res.text,
        repaired_asr: repair_out.repaired,
        planner_text: repair_out.planner_text,
        chatter_filtered,
        filter_reason,
        asr_ms: res.ms,
        reused_preview,
        adaptive_merges: merges,
        token_repairs: repair_out.token_repairs,
        context_hints: repair_out.context_hints,
    })
}

/// Replay a 16 kHz / 48 kHz mono/stereo WAV through the real `kv-audio` VAD + ASR +
/// chatter guard + `kv-core::asr_repair` pipeline and print a structured JSON report.
pub async fn run_replay_wav(
    wav_path: &std::path::Path,
    context_vocab_raw: Option<&str>,
) -> Result<()> {
    let audio_dir = find_audio_dir();
    let bytes = std::fs::read(wav_path)
        .map_err(|e| anyhow::anyhow!("Failed to read WAV {}: {}", wav_path.display(), e))?;
    let decoded = kv_audio::decode_wav_to_pcm16_16k(&bytes)?;

    let vad_cfg = kv_audio::VadConfig::from_env();
    let chatter_guard_on = kv_audio::chatter_guard_enabled_from_env();
    let repair_on = kv_core::asr_repair::asr_repair_enabled_from_env();
    let vocab = context_vocab_raw
        .map(kv_core::asr_repair::ScreenVocab::from_comma_separated)
        .unwrap_or_default();
    let prompt_bias = vocab.to_asr_prompt_bias(240);

    let requested_asr = kv_audio::AsrBackendKind::from_env();
    let allow_energy_vad = matches!(
        requested_asr,
        kv_audio::AsrBackendKind::OpenAiAudio | kv_audio::AsrBackendKind::OmniChat
    );
    let (sherpa_lib, mut det, vad_backend_name): (
        Option<std::sync::Arc<SherpaLib>>,
        kv_audio::vad::UtteranceDetector,
        &'static str,
    ) = match find_sherpa_lib(&audio_dir).and_then(|p| SherpaLib::load(&p).ok()) {
        Some(lib) => {
            match kv_audio::vad::UtteranceDetector::from_sherpa_lib_with_config(
                lib.clone(),
                &audio_dir,
                vad_cfg,
            ) {
                Ok(d) => (Some(lib), d, "silero"),
                Err(_) if allow_energy_vad => (
                    Some(lib),
                    kv_audio::vad::UtteranceDetector::energy_fallback_with_config(vad_cfg),
                    "energy_fallback",
                ),
                Err(e) => return Err(e),
            }
        }
        None if allow_energy_vad => (
            None,
            kv_audio::vad::UtteranceDetector::energy_fallback_with_config(vad_cfg),
            "energy_fallback",
        ),
        None => {
            return Err(anyhow::anyhow!(
                "sherpa-onnx C-API shared library not found under {}",
                audio_dir.display()
            ));
        }
    };
    let asr = kv_audio::asr::AsrServer::from_audio_dir(audio_dir, sherpa_lib);
    let _load_ms = asr.ensure_started(false).await?;
    let cancel = tokio_util::sync::CancellationToken::new();

    // Pad 0.5 s leading silence and 3.0 s trailing silence so final adaptive grace always settles.
    let lead_pad_samples = 8_000usize;
    let lead_pad_bytes = lead_pad_samples * 2;
    let mut padded = vec![0u8; lead_pad_bytes];
    padded.extend_from_slice(&decoded.pcm16_16k);
    padded.extend_from_slice(&vec![0u8; 16_000 * 2 * 3]);

    let mut cached_preview: Option<(Vec<u8>, kv_audio::asr::AsrResult)> = None;
    let mut segments: Vec<ReplayWavSegmentReport> = Vec::new();
    let mut asr_latencies: Vec<u64> = Vec::new();

    for chunk in padded.chunks(1024) {
        let events = det.feed(chunk);
        for ev in events {
            match ev {
                kv_audio::vad::VadOutput::SpeechStart => {
                    cached_preview = None;
                }
                kv_audio::vad::VadOutput::Candidate(cand_pcm) => {
                    if let Ok(r) = asr
                        .transcribe_with_prompt(
                            &cand_pcm,
                            true,
                            prompt_bias.as_deref(),
                            cancel.clone(),
                        )
                        .await
                    {
                        if !r.text.is_empty() {
                            det.set_last_preview_text(Some(r.text.clone()));
                        }
                        cached_preview = Some((cand_pcm, r));
                    }
                }
                kv_audio::vad::VadOutput::Final(seg_pcm) => {
                    let span = det.last_final_span_samples();
                    let merges = det.last_final_merge_count();
                    let rep = finalize_replay_segment(
                        segments.len() + 1,
                        seg_pcm,
                        span,
                        lead_pad_samples,
                        merges,
                        &mut cached_preview,
                        &asr,
                        &cancel,
                        prompt_bias.as_deref(),
                        chatter_guard_on,
                        repair_on,
                        &vocab,
                    )
                    .await?;
                    asr_latencies.push(rep.asr_ms);
                    segments.push(rep);
                }
                kv_audio::vad::VadOutput::Rolling(_) => {}
            }
        }
    }

    if let Some(rem_pcm) = det.flush_pending() {
        let span = det.last_final_span_samples();
        let merges = det.last_final_merge_count();
        let rep = finalize_replay_segment(
            segments.len() + 1,
            rem_pcm,
            span,
            lead_pad_samples,
            merges,
            &mut cached_preview,
            &asr,
            &cancel,
            prompt_bias.as_deref(),
            chatter_guard_on,
            repair_on,
            &vocab,
        )
        .await?;
        asr_latencies.push(rep.asr_ms);
        segments.push(rep);
    }

    let backend_name = asr.backend_name().to_string();
    asr.shutdown().await;

    let total_vad_segments = segments.len();
    let filtered_chatter_count = segments.iter().filter(|s| s.chatter_filtered).count();
    let empty_asr_count = segments
        .iter()
        .filter(|s| s.raw_asr.trim().is_empty())
        .count();
    let accepted_commands = segments
        .iter()
        .filter(|s| !s.chatter_filtered && !s.repaired_asr.trim().is_empty())
        .count();
    let repaired_count = segments
        .iter()
        .filter(|s| !s.chatter_filtered && s.repaired_asr != s.raw_asr.trim())
        .count();
    let hints_count: usize = segments.iter().map(|s| s.context_hints.len()).sum();
    let total_asr_ms: u64 = asr_latencies.iter().sum();
    let mean_asr_ms = if asr_latencies.is_empty() {
        0.0
    } else {
        ((total_asr_ms as f64 / asr_latencies.len() as f64) * 10.0).round() / 10.0
    };
    asr_latencies.sort_unstable();

    let report = ReplayWavReport {
        wav_path: wav_path.display().to_string(),
        input_sample_rate: decoded.input_sample_rate,
        input_channels: decoded.input_channels,
        input_duration_ms: decoded.input_duration_ms,
        asr_backend: backend_name,
        vad_backend: vad_backend_name.to_string(),
        vad_config: ReplayWavVadConfigReport {
            silence_ms: vad_cfg.silence_ms,
            adaptive_pause: vad_cfg.adaptive.enabled,
            adaptive_grace_ms: vad_cfg.adaptive.grace_ms,
            effective_grace_ms: vad_cfg.adaptive.effective_grace_ms(),
            short_utterance_ms: vad_cfg.adaptive.short_utterance_ms,
            max_silence_ms: vad_cfg.adaptive.max_silence_ms,
            chatter_guard: chatter_guard_on,
            asr_repair: repair_on,
        },
        summary: ReplayWavSummary {
            total_vad_segments,
            accepted_commands,
            filtered_chatter_count,
            empty_asr_count,
            repaired_count,
            hints_count,
            merged_pause_extensions: det.total_adaptive_merges(),
            total_asr_ms,
            mean_asr_ms,
            p50_asr_ms: percentile_u64(&asr_latencies, 50),
            p90_asr_ms: percentile_u64(&asr_latencies, 90),
        },
        segments,
    };

    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

pub async fn run_check(cfg: &EngineConfig) -> Result<()> {
    let audio_dir = find_audio_dir();
    let kv = KvMemClient::new_with_api_mode(&cfg.kvmem_url, true, false, cfg.api_mode)
        .with_api_key(cfg.api_key.clone());
    let probe_res = kv.probe_health(Duration::from_secs(3)).await;
    let kv_ok = matches!(probe_res, Ok(true));
    let kv_status_label = match &probe_res {
        Ok(true) => "OK".to_string(),
        Ok(false) => "UNREACHABLE".to_string(),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("401") || msg.contains("403") {
                format!("AUTH FAILED ({})", msg)
            } else {
                "UNREACHABLE".to_string()
            }
        }
    };
    let caps = if kv_ok {
        kv.probe_capabilities().await
    } else {
        Default::default()
    };
    let silero_ok = audio_dir.join("silero_vad.onnx").is_file();
    let lib_path = find_sherpa_lib(&audio_dir);
    let sherpa_ver = lib_path
        .as_deref()
        .and_then(|p| SherpaLib::load(p).ok())
        .map(|l| l.version().to_string());
    let sv_ok = find_sensevoice_assets(&audio_dir).is_some();
    let qwen_ok = has_qwen_asr_assets(&audio_dir);
    let inputs = list_inputs().unwrap_or_default();

    println!("KV-Dive Rust Engine Check (v{})", env!("CARGO_PKG_VERSION"));
    #[cfg(target_os = "linux")]
    println!(
        "  Platform: Linux (X11: {})",
        if kv_linux::x11_available() {
            "OK"
        } else {
            "UNAVAILABLE"
        }
    );
    #[cfg(windows)]
    println!("  Platform: Windows (Win32/COM/UIA)");
    #[cfg(target_os = "macos")]
    {
        let (_, _, dw, dh) = crate::mac::main_display_bounds();
        println!(
            "  Platform: macOS (CoreGraphics {}x{} pt · ScreenRecording: {} · Accessibility: {})",
            dw,
            dh,
            if crate::mac::screen_recording_granted() {
                "OK"
            } else {
                "MISSING"
            },
            if crate::mac::accessibility_trusted() {
                "OK"
            } else {
                "MISSING"
            }
        );
    }
    println!(
        "  LLM Endpoint ({} · {}): {}",
        cfg.kvmem_url,
        cfg.api_mode.display_label(),
        kv_status_label
    );
    println!(
        "  KVMem Co-Design: {}",
        if caps.has_codesign() {
            format!(
                "ACTIVE (v{}, prefill_only={}, interrupt={}, priority={}, vision_preencode={})",
                caps.codesign_version,
                caps.prefill_only,
                caps.server_interrupt,
                caps.priority_preempt,
                caps.vision_preencode
            )
        } else {
            "STOCK (standard OpenAI fallback)".to_string()
        }
    );
    println!(
        "  Vision Encoder: {}",
        match caps.vision_available {
            Some(true) => "ENABLED (multimodal screenshots active)",
            Some(false) => "DISABLED (text-only fallback; configure --vision-worker + --mmproj)",
            None => "UNKNOWN (assuming multimodal enabled)",
        }
    );
    println!("  Audio dir: {}", audio_dir.display());
    println!(
        "  Silero VAD model: {}",
        if silero_ok { "OK" } else { "MISSING" }
    );
    println!(
        "  Sherpa C-API lib: {}",
        match (&lib_path, &sherpa_ver) {
            (Some(_), Some(v)) if !v.is_empty() => format!("OK (v{})", v),
            (Some(_), _) => "OK".to_string(),
            (None, _) => "MISSING".to_string(),
        }
    );
    println!(
        "  SenseVoice-Small ONNX: {}",
        if sv_ok { "OK" } else { "MISSING" }
    );
    println!(
        "  Qwen3-ASR GGUF + llama-server: {}",
        if qwen_ok { "OK" } else { "MISSING" }
    );
    println!("  Audio input devices: {}", inputs.len());
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        let mg_mode = platform_audio::MediaGuardMode::from_env();
        match platform_audio::probe_default_render_endpoint() {
            Some(ep) => println!(
                "  Audio output endpoint: {} (form_factor={}, headphones={}, media_guard={}, peak={:.4})",
                ep.name,
                ep.form_factor,
                ep.is_headphones,
                mg_mode.as_str(),
                ep.peak
            ),
            None => println!(
                "  Audio output endpoint: NONE (media_guard={})",
                mg_mode.as_str()
            ),
        }
    }
    println!(
        "  Fast Route Mode: {}",
        cfg.effective_fast_route_mode().as_str()
    );
    println!(
        "  Guarded Local Shell: {}",
        if cfg.shell_actions {
            "ENABLED (DIVE_SHELL=1)"
        } else {
            "DISABLED"
        }
    );
    println!(
        "  Slow-Brain Worker: {}",
        match &cfg.worker {
            Some(w) => format!(
                "ENABLED ({}, timeout={}s, showTerminal={}, proxyPort={})",
                w.cmd,
                w.timeout_sec,
                w.show_terminal,
                w.proxy_port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "auto".into())
            ),
            None => "DISABLED (configure \"worker\" in settings.json)".to_string(),
        }
    );
    println!(
        "  Permissions: allowDesktopApps={} allowSystemInput={}",
        cfg.allow_apps, cfg.allow_system_input
    );
    println!(
        "  Thinking Control: mode={}, effort={}, budget={}",
        cfg.thinking_mode.as_str(),
        cfg.thinking_effort.as_deref().unwrap_or("default"),
        cfg.thinking_budget
    );
    let prefs_diag = load_preferences(None);
    if let Some((ref bad_path, ref err)) = prefs_diag.parse_error {
        println!(
            "  Settings JSON ERROR ({}): {} (fix JSON or run `kv-dive init --yes --force`)",
            bad_path.display(),
            err
        );
    }

    if !kv_ok {
        std::process::exit(1);
    }
    Ok(())
}

async fn drain_or_abort(mut handle: tokio::task::JoinHandle<()>, wait_ms: u64) {
    if tokio::time::timeout(Duration::from_millis(wait_ms), &mut handle)
        .await
        .is_err()
    {
        handle.abort();
    }
}

fn format_turn_banner(res: &kv_core::runtime::engine::TurnOutcome) -> String {
    let hit = if res.prompt_tokens > 0 {
        format!(
            " | kv={}%",
            (res.cached_tokens * 100) / res.prompt_tokens.max(1)
        )
    } else {
        String::new()
    };
    let spec = if res.speculative_hit {
        " | spec-hit"
    } else {
        ""
    };
    format!(
        "[完成 {} {:.2}s | ttfa={}ms{}{}] {}",
        res.route,
        res.elapsed_ms as f64 / 1000.0,
        res.ttfa_ms,
        hit,
        spec,
        res.reply
    )
}

#[cfg(windows)]
fn platform_autostart_supported() -> bool {
    true
}
#[cfg(not(windows))]
fn platform_autostart_supported() -> bool {
    false
}

#[cfg(windows)]
fn platform_is_autostart_enabled() -> bool {
    kv_win::is_autostart_enabled()
}
#[cfg(not(windows))]
fn platform_is_autostart_enabled() -> bool {
    false
}

#[cfg(windows)]
fn platform_set_autostart_enabled(enabled: bool) -> Result<()> {
    kv_win::set_autostart_enabled(enabled)
}
#[cfg(not(windows))]
fn platform_set_autostart_enabled(_enabled: bool) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
pub(crate) fn platform_protect_secret(plain: &str) -> Result<String> {
    kv_win::protect_secret_dpapi(plain)
}
#[cfg(not(windows))]
pub(crate) fn platform_protect_secret(plain: &str) -> Result<String> {
    Ok(plain.trim().to_string())
}

#[cfg(windows)]
fn platform_unprotect_secret(stored: &str) -> Option<String> {
    kv_win::unprotect_secret_dpapi(stored)
}
#[cfg(not(windows))]
fn platform_unprotect_secret(stored: &str) -> Option<String> {
    let t = stored.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

pub fn env_is_set(keys: &[&str]) -> bool {
    keys.iter().any(|k| {
        std::env::var(k)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
    })
}

pub fn apply_prefs_to_config(mut cfg: EngineConfig, prefs: &Preferences) -> EngineConfig {
    if !env_is_set(&[
        "DIVE_API_MODE",
        "DIVE_LLM_API_MODE",
        "KVMEM_API_MODE",
        "KVDIVE_API_MODE",
    ]) {
        if let Some(ref mode_str) = prefs.api_mode {
            if let Some(parsed) = LlmApiMode::parse_strict(mode_str) {
                cfg.api_mode = parsed;
            }
        }
    }
    if !env_is_set(&["KVMEM_URL", "DIVE_KVMEM_URL"]) {
        if let Some(ref url) = prefs.kvmem_url {
            cfg.kvmem_url = url.clone();
        }
    }
    if !env_is_set(&["KVMEM_MODEL", "DIVE_MODEL"]) {
        if let Some(ref model) = prefs.model {
            cfg.model = model.clone();
        }
    }
    // Re-evaluate endpoint/mode-scoped API key env vars in case `kvmemUrl` or `apiMode`
    // came from settings.json, falling back to persisted `prefs.api_key` only when unset.
    let mode_key_vars = kv_client::api_key_env_vars_for_endpoint(&cfg.kvmem_url, cfg.api_mode);
    if let Some(env_key) = mode_key_vars.iter().find_map(|k| {
        std::env::var(k)
            .ok()
            .filter(|v| !v.trim().is_empty() && !kv_client::is_unexpanded_env_placeholder(v))
    }) {
        cfg.api_key = Some(env_key);
    } else if let Some(ref raw_key) = prefs.api_key {
        if let Some(plain) = platform_unprotect_secret(raw_key) {
            cfg.api_key = Some(plain);
        }
    } else {
        cfg.api_key = None;
    }
    if !env_is_set(&["DIVE_CONFIRM_GATE"]) {
        if let Some(confirm) = prefs.confirm_destructive {
            cfg.confirm_destructive = confirm;
        }
    }
    if !env_is_set(&["DIVE_THINK_MODE"]) {
        if let Some(ref mode_str) = prefs.thinking_mode {
            if let Some(parsed) = ThinkingMode::parse_strict(mode_str) {
                cfg.thinking_mode = parsed;
            }
        }
    }
    if !env_is_set(&["DIVE_THINK_EFFORT"]) {
        if let Some(ref effort) = prefs.thinking_effort {
            cfg.thinking_effort = normalize_thinking_effort(Some(effort));
        }
    }
    if !env_is_set(&["DIVE_THINK_BUDGET", "DIVE_ADAPTIVE_THINK_BUDGET"]) {
        if let Some(budget) = prefs.thinking_budget {
            cfg.thinking_budget = clamp_thinking_budget(budget);
        }
    }
    if !env_is_set(&["DIVE_FAST_MODE", "DIVE_FAST"]) {
        if let Some(ref mode_str) = prefs.fast_route_mode {
            if let Some(parsed) = FastRouteMode::parse_strict(mode_str) {
                cfg.fast_route_mode = parsed;
                cfg.fast_enabled = parsed.uses_fast_router();
            }
        }
    }
    if !env_is_set(&["DIVE_FAST_MODEL"]) {
        if let Some(ref fm) = prefs.fast_model {
            cfg.tiered.fast_model = Some(fm.clone());
        }
    }
    if !env_is_set(&["DIVE_FAST_URL"]) {
        if let Some(ref fu) = prefs.fast_url {
            cfg.tiered.fast_url = Some(fu.clone());
        }
    }
    if !env_is_set(&["DIVE_FAST_API_MODE"]) {
        if let Some(ref mode_str) = prefs.fast_api_mode {
            if let Some(parsed) = LlmApiMode::parse_strict(mode_str) {
                cfg.tiered.fast_api_mode = Some(parsed);
            }
        }
    }
    if !env_is_set(&["DIVE_FAST_API_KEY"]) {
        if let Some(ref raw_key) = prefs.fast_api_key {
            if let Some(plain) = platform_unprotect_secret(raw_key) {
                cfg.tiered.fast_api_key = Some(plain);
            }
        }
    }
    if !env_is_set(&["DIVE_TIERED_THINKING"]) {
        if let Some(tt) = prefs.tiered_thinking {
            cfg.tiered.tiered_thinking = tt;
        }
    }
    if !prefs.user_habits.is_empty() {
        cfg.user_habits = prefs.user_habits.clone();
    }
    cfg
}

struct RuntimeSettingsCtx {
    settings_path: PathBuf,
    voice_available: bool,
    voice_backend: String,
    voice_mode: String,
    ptt_key_label: Option<String>,
    echo_suppress: String,
    echo_bypass_headphones: bool,
    media_paused: bool,
    voice_idle_sec: u64,
    input_device: Option<String>,
    active_mic_name: String,
    available_mics: Vec<String>,
    asr_backend: String,
    asr_url: String,
    asr_model: String,
    asr_api_key: Option<String>,
    asr_lang: String,
    asr_hotwords: Vec<String>,
    asr_sensevoice_available: bool,
    asr_qwen3_available: bool,
    dock_corner: String,
    endpoint_ok: bool,
    endpoint_detail: String,
    saved_endpoints: Vec<SavedEndpointProfile>,
    user_habits: Vec<String>,
    onboarding_done: bool,
}

fn should_ptt_drive_listening_hud(
    mode: VoiceMode,
    session_active: bool,
    media_paused: bool,
) -> bool {
    mode == VoiceMode::Ptt
        || (mode == VoiceMode::Session && !session_active)
        || media_paused
}

impl RuntimeSettingsCtx {
    fn new(prefs: &Preferences) -> Self {
        let mics = list_inputs()
            .unwrap_or_default()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let voice_mode = std::env::var("DIVE_VOICE_MODE")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|m| m == "session" || m == "ptt" || m == "continuous")
            .or_else(|| {
                prefs
                    .voice_mode
                    .clone()
                    .filter(|m| m == "session" || m == "ptt" || m == "continuous")
            })
            .unwrap_or_else(|| "session".into());
        let echo_suppress = std::env::var("DIVE_ECHO_SUPPRESS")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| EchoSuppressMode::from_str_lossy(&s).as_str().to_string())
            .or_else(|| {
                prefs
                    .echo_suppress
                    .clone()
                    .filter(|m| m == "aec" || m == "gate" || m == "off")
            })
            .unwrap_or_else(|| "aec".into());
        let voice_idle_sec = std::env::var("DIVE_VOICE_IDLE_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .or(prefs.voice_idle_sec)
            .unwrap_or(180);
        let dock_corner = prefs
            .dock_corner
            .as_deref()
            .and_then(normalize_dock_corner)
            .unwrap_or("top-right")
            .to_string();
        let audio_dir = find_audio_dir();
        let asr_sensevoice_available = find_sensevoice_assets(&audio_dir).is_some();
        let asr_qwen3_available = has_qwen_asr_assets(&audio_dir);
        let asr_backend = std::env::var("DIVE_ASR_BACKEND")
            .ok()
            .as_deref()
            .and_then(normalize_asr_backend)
            .or_else(|| {
                prefs
                    .asr_backend
                    .as_deref()
                    .and_then(normalize_asr_backend)
            })
            .unwrap_or("auto")
            .to_string();
        let asr_url = std::env::var("DIVE_ASR_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| prefs.asr_url.clone())
            .unwrap_or_default();
        let asr_model = std::env::var("DIVE_ASR_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| prefs.asr_model.clone())
            .unwrap_or_default();
        let asr_api_key = std::env::var("DIVE_ASR_API_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                prefs
                    .asr_api_key
                    .as_deref()
                    .and_then(platform_unprotect_secret)
            });
        let asr_lang = std::env::var("DIVE_ASR_LANG")
            .ok()
            .as_deref()
            .and_then(normalize_asr_lang)
            .or_else(|| prefs.asr_lang.as_deref().and_then(normalize_asr_lang))
            .unwrap_or_else(|| "auto".into());
        let asr_hotwords = prefs.asr_hotwords.clone();
        Self {
            settings_path: default_settings_write_path(prefs.source_path.as_deref()),
            voice_available: false,
            voice_backend: "文字模式".into(),
            voice_mode,
            ptt_key_label: None,
            echo_suppress,
            echo_bypass_headphones: false,
            media_paused: false,
            voice_idle_sec,
            input_device: prefs.input_device.clone(),
            active_mic_name: String::new(),
            available_mics: mics,
            asr_backend,
            asr_url,
            asr_model,
            asr_api_key,
            asr_lang,
            asr_hotwords,
            asr_sensevoice_available,
            asr_qwen3_available,
            dock_corner,
            endpoint_ok: false,
            endpoint_detail: "检测中…".into(),
            saved_endpoints: prefs.saved_endpoints.clone(),
            user_habits: prefs.user_habits.clone(),
            onboarding_done: prefs.onboarding_done.unwrap_or(false),
        }
    }

    fn to_asr_runtime_config(&self) -> AsrRuntimeConfig {
        let prompt = if self.asr_hotwords.is_empty() {
            None
        } else {
            Some(self.asr_hotwords.join(", "))
        };
        AsrRuntimeConfig {
            backend: Some(AsrBackendKind::parse_str(&self.asr_backend)),
            url: (!self.asr_url.trim().is_empty()).then(|| self.asr_url.clone()),
            model: (!self.asr_model.trim().is_empty()).then(|| self.asr_model.clone()),
            api_key: self.asr_api_key.clone(),
            language: Some(self.asr_lang.clone()),
            prompt,
        }
    }

    fn hud_ptt_shortcut(&self) -> String {
        self.ptt_key_label
            .clone()
            .unwrap_or_else(|| "Alt+V".into())
    }

    fn ptt_release_hint(&self) -> String {
        match self.ptt_key_label.as_deref() {
            Some(k) if self.voice_mode == "ptt" => format!("{}（或 Alt+V）", k),
            Some(k) => k.to_string(),
            None => "Alt+V".into(),
        }
    }

    fn standby_detail(&self) -> String {
        match self.ptt_key_label.as_deref() {
            Some(k) => format!("按住 {} 说话 · 轻按 Alt+V 连续对话", k),
            None => "按 Alt+V 或点麦克风开启语音".into(),
        }
    }

    fn refresh_mics(&mut self) {
        if let Ok(list) = list_inputs() {
            self.available_mics = list.into_iter().map(|(name, _)| name).collect();
        }
    }

    async fn probe_endpoint(&mut self, engine: &DesktopEngine) -> bool {
        match engine.kv().probe_health(Duration::from_secs(3)).await {
            Ok(true) => {
                let caps = engine.capabilities().await;
                let mode = engine.current_api_mode();
                self.endpoint_ok = true;
                self.endpoint_detail = match mode {
                    LlmApiMode::OpenAiResponses => "已连接 · OpenAI Responses API".into(),
                    LlmApiMode::AnthropicMessages => "已连接 · Anthropic Messages API".into(),
                    LlmApiMode::OpenAiCompatible => {
                        if caps.has_codesign() {
                            if caps.vision_supported() {
                                "已连接 · KVMem 全双工协同".into()
                            } else {
                                "已连接 · KVMem 协同（纯文本）".into()
                            }
                        } else if caps.vision_supported() {
                            "已连接 · 标准多模态端点".into()
                        } else {
                            "已连接 · 纯文本模式".into()
                        }
                    }
                };
                true
            }
            Ok(false) => {
                self.endpoint_ok = false;
                self.endpoint_detail = "端点无响应（点开 ⚙ 可重连或切换远端）".into();
                false
            }
            Err(e) => {
                self.endpoint_ok = false;
                let msg = e.to_string();
                if msg.contains("401") || msg.contains("403") {
                    self.endpoint_detail = "API Key 无效或无权限（请在 ⚙ 中检查）".into();
                } else {
                    self.endpoint_detail = "未连接（请启动本地推理或在 ⚙ 中配置端点）".into();
                }
                false
            }
        }
    }

    fn to_hud_state(&self, engine: &DesktopEngine, voice: Option<&VoicePipeline>) -> HudSettingsState {
        let thinking = engine.thinking_settings();
        let active_url = engine.current_kvmem_url();
        let active_mode = engine.current_api_mode().as_str().to_string();
        let active_model = engine.current_model();
        let saved_endpoints = self
            .saved_endpoints
            .iter()
            .map(|p| HudEndpointProfileView {
                name: p.name.clone(),
                url: p.url.clone(),
                api_mode: p.api_mode.clone(),
                model: p.model.clone(),
                has_api_key: p
                    .api_key
                    .as_deref()
                    .is_some_and(|k| !k.trim().is_empty()),
                active: p.url.eq_ignore_ascii_case(&active_url)
                    && p.api_mode == active_mode
                    && p.model == active_model,
            })
            .collect();
        HudSettingsState {
            kvmem_url: active_url,
            api_mode: active_mode,
            model: active_model,
            has_api_key: engine.has_api_key(),
            endpoint_ok: self.endpoint_ok,
            endpoint_detail: self.endpoint_detail.clone(),
            thinking_mode: thinking.mode.as_str().into(),
            thinking_effort: thinking.effort.unwrap_or_default(),
            thinking_budget: thinking.budget,
            voice_available: self.voice_available,
            voice_backend: self.voice_backend.clone(),
            voice_mode: self.voice_mode.clone(),
            voice_session_active: voice.is_some_and(|v| v.is_session_active()),
            ptt_shortcut: self.hud_ptt_shortcut(),
            echo_suppress: self.echo_suppress.clone(),
            loopback_active: voice.is_some_and(|v| v.is_loopback_active()),
            echo_bypass_headphones: self.echo_bypass_headphones,
            media_paused: self.media_paused,
            voice_idle_sec: self.voice_idle_sec,
            input_device: self.input_device.clone().unwrap_or_default(),
            active_mic_name: self.active_mic_name.clone(),
            available_mics: self.available_mics.clone(),
            asr_backend: self.asr_backend.clone(),
            asr_url: self.asr_url.clone(),
            asr_model: self.asr_model.clone(),
            has_asr_api_key: self
                .asr_api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
            asr_lang: self.asr_lang.clone(),
            asr_hotwords: self.asr_hotwords.join(", "),
            asr_sensevoice_available: self.asr_sensevoice_available,
            asr_qwen3_available: self.asr_qwen3_available,
            confirm_destructive: engine.confirm_destructive(),
            fast_route_mode: engine.fast_route_mode().as_str().into(),
            sound_enabled: kv_audio::is_sound_enabled(),
            dock_corner: self.dock_corner.clone(),
            autostart_supported: platform_autostart_supported(),
            autostart_enabled: platform_is_autostart_enabled(),
            saved_endpoints,
            user_habits: self.user_habits.join("\n"),
            onboarding_done: self.onboarding_done,
            worker_enabled: engine.current_worker_config().is_some(),
            worker_adapter: engine
                .current_worker_config()
                .as_ref()
                .map(|w| resolve_adapter_kind(w).as_str().to_string())
                .unwrap_or_else(|| "off".into()),
            worker_display_name: engine
                .current_worker_config()
                .as_ref()
                .map(|w| {
                    adapter_capabilities(resolve_adapter_kind(w))
                        .display_name
                        .to_string()
                })
                .unwrap_or_else(|| "未启用".into()),
            worker_cmd: engine
                .current_worker_config()
                .as_ref()
                .map(|w| w.cmd.clone())
                .unwrap_or_default(),
            worker_workdir: engine
                .current_worker_config()
                .as_ref()
                .and_then(|w| w.workdir.clone())
                .unwrap_or_else(|| "~/KV-Dive-Workspace".into()),
            worker_persist_session: engine
                .current_worker_config()
                .as_ref()
                .map(|w| w.persist_session_enabled())
                .unwrap_or(true),
            worker_mcp_mode: engine
                .current_worker_config()
                .as_ref()
                .map(|w| {
                    adapter_capabilities(resolve_adapter_kind(w))
                        .mcp_bridge_mode
                        .as_str()
                        .to_string()
                })
                .unwrap_or_default(),
            worker_session_scope: engine
                .current_worker_config()
                .as_ref()
                .map(|w| {
                    adapter_capabilities(resolve_adapter_kind(w))
                        .session_scope
                        .as_str()
                        .to_string()
                })
                .unwrap_or_default(),
            detected_workers: {
                let installed = detect_installed_workers();
                [
                    kv_core::types::WorkerAdapterKind::Dsh,
                    kv_core::types::WorkerAdapterKind::ClaudeCode,
                    kv_core::types::WorkerAdapterKind::Codex,
                    kv_core::types::WorkerAdapterKind::Antigravity,
                    kv_core::types::WorkerAdapterKind::OpenCode,
                ]
                .into_iter()
                .map(|kind| {
                    let caps = adapter_capabilities(kind);
                    let found = installed.iter().find(|d| d.adapter == kind);
                    HudDetectedWorkerView {
                        adapter: kind.as_str().to_string(),
                        display_name: caps.display_name.to_string(),
                        binary: found
                            .map(|f| f.binary.clone())
                            .unwrap_or_else(|| caps.default_binary.to_string()),
                        available: found.is_some(),
                        mcp_mode: caps.mcp_bridge_mode.as_str().to_string(),
                    }
                })
                .collect()
            },
            worker_sessions: engine
                .worker_sessions()
                .into_iter()
                .take(12)
                .map(|s| HudWorkerSessionView {
                    scope_key: s.scope_key,
                    session_id: s.session_id,
                    adapter: s.adapter,
                    cmd: s.cmd,
                    workdir: s.workdir,
                    turns: s.turns,
                    last_summary: s.last_summary,
                    updated_at_epoch_sec: s.updated_at_epoch_sec,
                })
                .collect(),
        }
    }

    fn sync_to_hud(&self, engine: &DesktopEngine, hud: &HudHandle, voice: Option<&VoicePipeline>) {
        hud.set_settings(self.to_hud_state(engine, voice));
    }

    fn ready_detail(&self) -> String {
        if !self.voice_available {
            "按 Alt+Space 输入指令（文字模式）".into()
        } else if self.voice_mode == "session" {
            "直接说话即可 · 说「结束语音」或按 Alt+V 待命".into()
        } else if self.voice_mode == "ptt" {
            format!(
                "按住 {} 说话 · Alt+Space 文字输入",
                self.ptt_release_hint()
            )
        } else {
            "等待语音指令…".into()
        }
    }

    fn sync_idle_hud(&self, hud: &HudHandle, voice: Option<&VoicePipeline>) {
        if !self.endpoint_ok {
            hud_state(hud, "error", "模型端点未连接", &self.endpoint_detail);
            return;
        }
        if let Some(v) = voice {
            if v.is_muted() {
                hud_state(hud, "muted", "KV-Dive 已静音", "按 Alt+Shift+M 恢复监听");
                return;
            }
            if self.voice_mode == "session" && !v.is_session_active() {
                hud_state(hud, "standby", "语音待命", &self.standby_detail());
                return;
            }
        }
        hud_state(hud, "ready", "KV-Dive 就绪", &self.ready_detail());
    }

    async fn apply_patch(
        &mut self,
        patch: HudSettingsPatch,
        engine: &Arc<DesktopEngine>,
        hud: &HudHandle,
        voice: Option<&VoicePipeline>,
    ) {
        let mut pref_patch = PreferencesPatch::default();
        let mut voice_mode_changed = false;

        if let Some(ref vm) = patch.voice_mode {
            let parsed = VoiceMode::from_str_lossy(vm);
            let norm = parsed.as_str().to_string();
            self.voice_mode = norm.clone();
            voice_mode_changed = true;
            if let Some(v) = voice {
                v.set_muted(false);
                v.set_voice_mode(parsed);
                if parsed == VoiceMode::Session {
                    v.set_session_active(false);
                }
            }
            hud.set_voice_hotkey_mode(if self.voice_available { &norm } else { "off" });
            pref_patch.voice_mode = Some(norm);
        }

        if let Some(ref echo) = patch.echo_suppress {
            let parsed = EchoSuppressMode::from_str_lossy(echo);
            let norm = parsed.as_str().to_string();
            self.echo_suppress = norm.clone();
            if let Some(v) = voice {
                v.set_echo_suppress_mode(parsed);
            }
            pref_patch.echo_suppress = Some(norm);
        }

        if let Some(idle_sec) = patch.voice_idle_sec {
            self.voice_idle_sec = idle_sec;
            pref_patch.voice_idle_sec = Some(idle_sec);
        }

        if let Some(ref dev) = patch.input_device {
            let cleaned = dev.trim().to_string();
            let next_dev = if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            };
            self.input_device = next_dev.clone();
            if let Some(v) = voice {
                v.set_input_device(next_dev.clone());
            }
            pref_patch.input_device = Some(next_dev);
        }

        let mut asr_engine_changed = false;
        let mut asr_hotwords_changed = false;
        if let Some(ref backend) = patch.asr_backend {
            if let Some(norm) = normalize_asr_backend(backend) {
                if self.asr_backend != norm {
                    self.asr_backend = norm.to_string();
                    asr_engine_changed = true;
                }
                pref_patch.asr_backend = Some(norm.to_string());
            }
        }
        if let Some(ref raw_url) = patch.asr_url {
            let cleaned = raw_url.trim().trim_end_matches('/').to_string();
            if self.asr_url != cleaned {
                self.asr_url = cleaned.clone();
                asr_engine_changed = true;
            }
            pref_patch.asr_url = Some((!cleaned.is_empty()).then_some(cleaned));
        }
        if let Some(ref raw_model) = patch.asr_model {
            let cleaned = raw_model.trim().to_string();
            if self.asr_model != cleaned {
                self.asr_model = cleaned.clone();
                asr_engine_changed = true;
            }
            pref_patch.asr_model = Some((!cleaned.is_empty()).then_some(cleaned));
        }
        if let Some(ref raw_key) = patch.asr_api_key {
            let trimmed = raw_key.trim();
            if trimmed.is_empty() {
                self.asr_api_key = None;
                pref_patch.asr_api_key = Some(None);
                asr_engine_changed = true;
            } else {
                self.asr_api_key = Some(trimmed.to_string());
                match platform_protect_secret(trimmed) {
                    Ok(enc) => pref_patch.asr_api_key = Some(Some(enc)),
                    Err(e) => eprintln!("[设置] DPAPI 加密 ASR API Key 失败：{}", e),
                }
                asr_engine_changed = true;
            }
        }
        if let Some(ref raw_lang) = patch.asr_lang {
            if let Some(norm) = normalize_asr_lang(raw_lang) {
                if self.asr_lang != norm {
                    self.asr_lang = norm.clone();
                    asr_engine_changed = true;
                }
                pref_patch.asr_lang = Some(norm);
            }
        }
        if let Some(ref raw_hw) = patch.asr_hotwords {
            let terms = parse_hotwords_str(raw_hw);
            if self.asr_hotwords != terms {
                self.asr_hotwords = terms.clone();
                asr_hotwords_changed = true;
            }
            engine.set_asr_hotwords(terms.clone());
            pref_patch.asr_hotwords = Some(terms);
        }

        if let Some(confirm) = patch.confirm_destructive {
            engine.set_confirm_destructive(confirm);
            pref_patch.confirm_destructive = Some(confirm);
        }

        if patch.thinking_mode.is_some()
            || patch.thinking_effort.is_some()
            || patch.thinking_budget.is_some()
        {
            let mut next = engine.thinking_settings();
            if let Some(ref tm) = patch.thinking_mode {
                let parsed = ThinkingMode::from_str_lossy(tm);
                next.mode = parsed;
                pref_patch.thinking_mode = Some(parsed.as_str().into());
            }
            if let Some(ref te) = patch.thinking_effort {
                let norm = normalize_thinking_effort(Some(te));
                next.effort = norm.clone();
                pref_patch.thinking_effort = Some(norm);
            }
            if let Some(tb) = patch.thinking_budget {
                let clamped = clamp_thinking_budget(tb);
                next.budget = clamped;
                pref_patch.thinking_budget = Some(clamped);
            }
            engine.set_thinking_settings(next);
        }

        let mut fast_mode_changed_to_router = false;
        if let Some(ref fm) = patch.fast_route_mode {
            if let Some(parsed) = FastRouteMode::parse_strict(fm) {
                let prev = engine.set_fast_route_mode(parsed).await;
                pref_patch.fast_route_mode = Some(parsed.as_str().into());
                if prev != parsed && parsed.uses_fast_router() {
                    fast_mode_changed_to_router = true;
                }
            }
        }

        if let Some(sound) = patch.sound_enabled {
            kv_audio::set_sound_enabled(sound);
            hud.set_sound_enabled(sound);
            pref_patch.sound_enabled = Some(sound);
        }

        if let Some(ref corner) = patch.dock_corner {
            if let Some(norm) = normalize_dock_corner(corner) {
                self.dock_corner = norm.to_string();
                pref_patch.dock_corner = Some(norm.to_string());
            }
        }

        if let Some(auto_en) = patch.autostart_enabled {
            if let Err(e) = platform_set_autostart_enabled(auto_en) {
                eprintln!("[设置] 更新开机自启失败：{}", e);
            }
        }

        if let Some(ref raw_habits) = patch.user_habits {
            let habits = parse_user_habits_str(raw_habits);
            self.user_habits = habits.clone();
            engine.set_user_habits(habits.clone());
            pref_patch.user_habits = Some(habits);
        }

        if let Some(done) = patch.onboarding_done {
            self.onboarding_done = done;
            pref_patch.onboarding_done = Some(done);
        }

        let mut endpoint_changed = false;
        let next_url = patch
            .kvmem_url
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        let next_mode = patch
            .api_mode
            .as_deref()
            .and_then(LlmApiMode::parse_strict);
        let next_model = patch
            .model
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let next_key_opt: Option<Option<String>> = match patch.api_key {
            Some(ref raw) => {
                let t = raw.trim();
                if t.is_empty() {
                    Some(None)
                } else {
                    Some(Some(t.to_string()))
                }
            }
            None => None,
        };

        if next_url.is_some()
            || next_mode.is_some()
            || next_model.is_some()
            || next_key_opt.is_some()
        {
            endpoint_changed = true;
            if let Some(ref u) = next_url {
                pref_patch.kvmem_url = Some(u.clone());
            }
            if let Some(m) = next_mode {
                pref_patch.api_mode = Some(m.as_str().into());
            }
            if let Some(ref m) = next_model {
                pref_patch.model = Some(m.clone());
            }
            if let Some(ref k_opt) = next_key_opt {
                match k_opt {
                    Some(plain) => match platform_protect_secret(plain) {
                        Ok(enc) => pref_patch.api_key = Some(Some(enc)),
                        Err(e) => {
                            eprintln!("[设置] DPAPI 加密 API Key 失败：{}", e);
                        }
                    },
                    None => {
                        pref_patch.api_key = Some(None);
                    }
                }
            }
            engine
                .reconfigure_endpoint_with_mode(next_url, next_model, next_key_opt, next_mode)
                .await;
        }

        if let Err(e) = save_preferences_patch(&self.settings_path, &pref_patch) {
            eprintln!("[设置] 写入 {} 失败：{}", self.settings_path.display(), e);
        }

        if asr_engine_changed {
            if let Some(v) = voice {
                let next_cfg = self.to_asr_runtime_config();
                match v.reconfigure_asr(next_cfg).await {
                    Ok(label) => {
                        self.voice_backend = label.to_string();
                        println!(
                            "[语音引擎] 已切换至：{}（lang={}，热词={}）",
                            self.voice_backend,
                            self.asr_lang,
                            self.asr_hotwords.len()
                        );
                    }
                    Err(e) => {
                        eprintln!("[语音引擎] 切换失败：{}", e);
                        hud.set_voice_test(Some(HudVoiceTestState {
                            active: false,
                            status: "error".into(),
                            backend: self.voice_backend.clone(),
                            error: format!("语音引擎切换失败：{}", e),
                            ..Default::default()
                        }));
                    }
                }
            }
        } else if asr_hotwords_changed {
            if let Some(v) = voice {
                v.set_prompt_bias(self.to_asr_runtime_config().prompt);
            }
        }

        if endpoint_changed {
            self.endpoint_detail = "正在重连…".into();
            self.sync_to_hud(engine, hud, voice);
            let ok = self.probe_endpoint(engine).await;
            if ok {
                let eng_bg = engine.clone();
                tokio::spawn(async move {
                    let _ = eng_bg.warm().await;
                });
                self.sync_idle_hud(hud, voice);
            } else {
                hud_state(hud, "error", "模型端点未连接", &self.endpoint_detail);
            }
        } else if voice_mode_changed {
            self.sync_idle_hud(hud, voice);
        }
        if !endpoint_changed && fast_mode_changed_to_router && self.endpoint_ok {
            let eng_bg = engine.clone();
            tokio::spawn(async move {
                if !eng_bg.is_busy().await {
                    eng_bg.warm_fast_lane().await;
                }
            });
        }
        self.sync_to_hud(engine, hud, voice);
    }

    fn save_endpoint_profile(
        &mut self,
        profile: SavedEndpointProfile,
        engine: &DesktopEngine,
        hud: &HudHandle,
        voice: Option<&VoicePipeline>,
    ) {
        let norm_url = profile.url.trim().trim_end_matches('/').to_string();
        let norm_mode = LlmApiMode::parse_strict(&profile.api_mode)
            .map(|m| m.as_str().to_string())
            .unwrap_or_else(|| "openai_compatible".into());
        let existing_key = self
            .saved_endpoints
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(profile.name.trim()))
            .and_then(|p| p.api_key.clone());
        let protected_key = match profile
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(plain) => match platform_protect_secret(plain) {
                Ok(enc) => Some(enc),
                Err(e) => {
                    eprintln!("[设置] 保护端点配置 API Key 失败：{}", e);
                    existing_key
                }
            },
            None => existing_key,
        };
        let next_profile = SavedEndpointProfile {
            name: profile.name.trim().to_string(),
            url: norm_url,
            api_mode: norm_mode,
            model: profile.model.trim().to_string(),
            api_key: protected_key,
        };
        self.saved_endpoints
            .retain(|p| !p.name.eq_ignore_ascii_case(&next_profile.name));
        self.saved_endpoints.push(next_profile);
        self.saved_endpoints = normalize_saved_endpoints(std::mem::take(&mut self.saved_endpoints));
        if let Err(e) = save_preferences_patch(
            &self.settings_path,
            &PreferencesPatch {
                saved_endpoints: Some(self.saved_endpoints.clone()),
                ..Default::default()
            },
        ) {
            eprintln!("[设置] 保存常用端点失败：{}", e);
        }
        self.sync_to_hud(engine, hud, voice);
    }

    async fn switch_endpoint_profile(
        &mut self,
        name: &str,
        engine: &Arc<DesktopEngine>,
        hud: &HudHandle,
        voice: Option<&VoicePipeline>,
    ) {
        let Some(profile) = self
            .saved_endpoints
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name.trim()))
            .cloned()
        else {
            return;
        };
        let parsed_mode = LlmApiMode::parse_strict(&profile.api_mode).unwrap_or_default();
        let plain_key = profile
            .api_key
            .as_deref()
            .and_then(platform_unprotect_secret);
        let pref_key = profile.api_key.clone();
        engine
            .reconfigure_endpoint_with_mode(
                Some(profile.url.clone()),
                Some(profile.model.clone()),
                Some(plain_key),
                Some(parsed_mode),
            )
            .await;
        if let Err(e) = save_preferences_patch(
            &self.settings_path,
            &PreferencesPatch {
                kvmem_url: Some(profile.url.clone()),
                api_mode: Some(parsed_mode.as_str().into()),
                model: Some(profile.model.clone()),
                api_key: Some(pref_key),
                ..Default::default()
            },
        ) {
            eprintln!("[设置] 切换端点写回配置失败：{}", e);
        }
        self.endpoint_detail = format!("正在切换至 {}…", profile.name);
        self.sync_to_hud(engine, hud, voice);
        let ok = self.probe_endpoint(engine).await;
        if ok {
            let eng_bg = engine.clone();
            tokio::spawn(async move {
                let _ = eng_bg.warm().await;
            });
            self.sync_idle_hud(hud, voice);
        } else {
            hud_state(hud, "error", "模型端点未连接", &self.endpoint_detail);
        }
        self.sync_to_hud(engine, hud, voice);
    }

    fn delete_endpoint_profile(
        &mut self,
        name: &str,
        engine: &DesktopEngine,
        hud: &HudHandle,
        voice: Option<&VoicePipeline>,
    ) {
        let before = self.saved_endpoints.len();
        self.saved_endpoints
            .retain(|p| !p.name.eq_ignore_ascii_case(name.trim()));
        if self.saved_endpoints.len() != before {
            if let Err(e) = save_preferences_patch(
                &self.settings_path,
                &PreferencesPatch {
                    saved_endpoints: Some(self.saved_endpoints.clone()),
                    ..Default::default()
                },
            ) {
                eprintln!("[设置] 删除常用端点失败：{}", e);
            }
            self.sync_to_hud(engine, hud, voice);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn update_worker_config(
        &mut self,
        enabled: bool,
        adapter_raw: &str,
        cmd_raw: &str,
        workdir_raw: &str,
        persist_session: bool,
        engine: &Arc<DesktopEngine>,
        hud: &HudHandle,
        voice: Option<&VoicePipeline>,
    ) {
        let adapter_low = adapter_raw.trim().to_ascii_lowercase();
        let next_worker = if !enabled || adapter_low == "off" || adapter_low.is_empty() {
            None
        } else {
            let kind = kv_core::types::WorkerAdapterKind::parse_strict(&adapter_low)
                .unwrap_or(kv_core::types::WorkerAdapterKind::Generic);
            let cmd_trim = cmd_raw.trim();
            let wd_trim = workdir_raw.trim();
            let existing = engine.current_worker_config();
            let same_adapter = existing
                .as_ref()
                .is_some_and(|w| resolve_adapter_kind(w) == kind);
            let mut w = if same_adapter {
                let mut cur = existing.unwrap();
                if !cmd_trim.is_empty() {
                    cur.cmd = cmd_trim.to_string();
                }
                cur
            } else {
                let cmd_override = (!cmd_trim.is_empty()).then_some(cmd_trim);
                let mut preset = worker_preset_config(kind, cmd_override);
                if let Some(prev) = existing.as_ref() {
                    preset.proxy_port = prev.proxy_port;
                    if prev.timeout_sec > 0 {
                        preset.timeout_sec = prev.timeout_sec;
                    }
                }
                preset
            };
            if !wd_trim.is_empty() {
                w.workdir = Some(wd_trim.to_string());
            } else if w.workdir.is_none() {
                w.workdir = Some("~/KV-Dive-Workspace".into());
            }
            w.persist_session = Some(persist_session);
            if w.cmd.trim().is_empty() {
                None
            } else {
                Some(w)
            }
        };

        let _ = engine.set_worker_config(next_worker.clone()).await;
        if let Err(e) = save_preferences_patch(
            &self.settings_path,
            &PreferencesPatch {
                worker: Some(next_worker.clone()),
                ..Default::default()
            },
        ) {
            eprintln!("[设置] 保存慢脑配置失败：{}", e);
        } else {
            match next_worker.as_ref() {
                Some(w) => println!(
                    "[慢脑] 已热切换至 {} ({}, persist_session={})",
                    adapter_capabilities(resolve_adapter_kind(w)).display_name,
                    w.cmd,
                    w.persist_session_enabled()
                ),
                None => println!("[慢脑] 已关闭外部慢脑（仅保留 KV-Dive 快脑与安全文件工具）"),
            }
        }
        self.sync_to_hud(engine, hud, voice);
    }

    fn reset_worker_sessions(
        &self,
        workdir: Option<&str>,
        engine: &DesktopEngine,
        hud: &HudHandle,
        voice: Option<&VoicePipeline>,
    ) {
        let removed = engine.reset_worker_sessions(workdir);
        println!(
            "[慢脑] 已重置 {} 条持久化长会话{}",
            removed,
            workdir.map(|d| format!(" ({})", d)).unwrap_or_default()
        );
        self.sync_to_hud(engine, hud, voice);
    }
}

fn load_hud_routines() -> Vec<HudRoutineView> {
    list_all_routines(None)
        .into_iter()
        .take(24)
        .map(|(r, src, _)| HudRoutineView {
            id: r.id,
            name: r.name,
            description: r.description,
            source: src.label().to_string(),
            confirm_before_run: r.confirm_before_run,
            triggers: r.triggers,
            params: r
                .params
                .into_iter()
                .map(|p| HudRoutineParamView {
                    name: p.name,
                    description: p.description,
                    default_value: p.default.unwrap_or_default(),
                    required: p.required,
                })
                .collect(),
            step_count: r.steps.len(),
        })
        .collect()
}

fn load_hud_undo_snapshots() -> Vec<HudUndoSnapshotView> {
    let store = SnapshotStore::default_store();
    store
        .list_snapshots()
        .unwrap_or_default()
        .into_iter()
        .take(8)
        .map(|m| {
            let files = m
                .files
                .iter()
                .take(4)
                .map(|f| {
                    std::path::Path::new(&f.original_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(f.original_path.as_str())
                        .to_string()
                })
                .collect();
            HudUndoSnapshotView {
                id: m.id,
                created_utc: m.created_utc,
                reason: m.reason,
                file_count: m.files.len(),
                total_bytes: m.total_bytes,
                files,
            }
        })
        .collect()
}

fn load_hud_audit_entries() -> Vec<HudAuditEntryView> {
    let logger = AuditLogger::default_logger();
    logger
        .read_recent(10)
        .map(|(entries, _)| {
            entries
                .into_iter()
                .rev()
                .map(|e| HudAuditEntryView {
                    ts_utc: e.ts_utc,
                    action: e.action.as_str().to_string(),
                    outcome: e.outcome.as_str().to_string(),
                    summary: e.summary,
                    target: e.target.unwrap_or_default(),
                    snapshot_id: e.snapshot_id.unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn sync_hud_panels(hud: &HudHandle) {
    hud.set_routines(load_hud_routines());
    hud.set_undo_snapshots(load_hud_undo_snapshots());
    hud.set_audit_entries(load_hud_audit_entries());
}

fn handle_hud_save_last_routine(hud: &HudHandle, id: String, name: Option<String>) {
    let res: anyhow::Result<std::path::PathBuf> = (|| {
        let rec = kv_core::routine::load_last_run()?;
        let routine = kv_core::routine::distill_routine_from_run(
            &id,
            name.as_deref(),
            None,
            &rec,
        )?;
        kv_core::routine::validate_routine(&routine).map_err(|errs| {
            anyhow::anyhow!("invalid routine: {}", errs.join("; "))
        })?;
        let dir = kv_core::routine::default_routines_dir();
        std::fs::create_dir_all(&dir)?;
        let out_path = dir.join(format!("{}.json", routine.id));
        let json = serde_json::to_string_pretty(&routine)?;
        std::fs::write(&out_path, json)?;
        Ok(out_path)
    })();
    match res {
        Ok(path) => {
            println!("[HUD 工作流] 已保存自定义工作流 {} -> {}", id, path.display());
            hud.set_routines(load_hud_routines());
            hud.set_undo_feedback(Some(HudUndoFeedback {
                ok: true,
                message: format!("已将上次任务存为工作流「{}」", id),
                snapshot_id: String::new(),
                restored_count: 0,
            }));
        }
        Err(e) => {
            eprintln!("[HUD 工作流] 保存失败：{}", e);
            hud.set_undo_feedback(Some(HudUndoFeedback {
                ok: false,
                message: format!("保存工作流失败：{}", e),
                snapshot_id: String::new(),
                restored_count: 0,
            }));
        }
    }
}

fn handle_hud_undo(hud: &HudHandle, id: Option<String>) {
    let store = SnapshotStore::default_store();
    match store.restore_snapshot(id.as_deref(), false) {
        Ok(report) => {
            let count = report.items.len();
            let audit = AuditLogger::default_logger();
            let _ = audit.record(
                AuditActionKind::SnapshotRestore,
                format!(
                    "HUD restored {} file(s) from snapshot {}",
                    count, report.snapshot_id
                ),
                report
                    .items
                    .first()
                    .map(|i| i.original_path.display().to_string()),
                AuditOutcome::Ok,
                Some(report.snapshot_id.clone()),
            );
            println!(
                "[HUD 撤销] 已从快照 {} 恢复 {} 个文件",
                report.snapshot_id, count
            );
            kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
            hud.set_undo_snapshots(load_hud_undo_snapshots());
            hud.set_audit_entries(load_hud_audit_entries());
            hud.set_undo_feedback(Some(HudUndoFeedback {
                ok: true,
                message: format!("已恢复 {} 个文件（{}）", count, report.snapshot_id),
                snapshot_id: report.snapshot_id,
                restored_count: count,
            }));
        }
        Err(e) => {
            eprintln!("[HUD 撤销] 失败：{}", e);
            hud.set_undo_feedback(Some(HudUndoFeedback {
                ok: false,
                message: format!("撤销失败：{}", e),
                snapshot_id: id.unwrap_or_default(),
                restored_count: 0,
            }));
        }
    }
}

fn spawn_hud_routine_task(
    engine: Arc<DesktopEngine>,
    hud: HudHandle,
    id: String,
    params: BTreeMap<String, String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let t0 = std::time::Instant::now();
        let (routine, _src) = match resolve_routine_by_id_or_path(&id, None) {
            Ok(pair) => pair,
            Err(e) => {
                hud.begin_turn(&format!("工作流：{}", id));
                hud.finish_turn(
                    "error",
                    "工作流未找到",
                    &format!("无法加载工作流 `{}`：{}", id, e),
                    t0.elapsed().as_millis() as u64,
                );
                return;
            }
        };
        let resolved = match resolve_routine(&routine, &params) {
            Ok(r) => r,
            Err(e) => {
                hud.begin_turn(&format!("工作流：{}", routine.name));
                hud.finish_turn(
                    "error",
                    "参数校验失败",
                    &format!("工作流 `{}` 参数无效：{}", routine.name, e),
                    t0.elapsed().as_millis() as u64,
                );
                return;
            }
        };

        println!("[HUD 工作流] 启动 {} ({})", resolved.name, resolved.id);
        hud.begin_turn(&format!("工作流：{}", resolved.name));

        let audit = AuditLogger::default_logger();
        let _ = audit.record(
            AuditActionKind::RoutineStart,
            format!("HUD started routine '{}' ({})", resolved.name, resolved.id),
            Some(resolved.id.clone()),
            AuditOutcome::Ok,
            None,
        );

        let mut summary_lines: Vec<String> = Vec::new();
        let mut artifacts: Vec<String> = Vec::new();
        let mut last_snapshot_id: Option<String> = None;

        for (idx, step) in resolved.steps.iter().enumerate() {
            let step_no = idx + 1;
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            match step {
                ResolvedStep::Snapshot { paths } => {
                    let expanded: Vec<PathBuf> = paths.iter().map(|p| expand_user_path(p)).collect();
                    let store = SnapshotStore::default_store();
                    match store.create_snapshot(
                        &expanded,
                        &format!("hud_routine:{}", resolved.id),
                        true,
                    ) {
                        Ok(out) => {
                            let sid = out.manifest.id.clone();
                            last_snapshot_id = Some(sid.clone());
                            hud.push_activity(&ActivityEvent {
                                kind: ActivityKind::Info,
                                elapsed_ms,
                                summary: format!("步骤 {} · 已创建文件备份", step_no),
                                detail: format!("快照 {}（{} 个文件）", sid, out.manifest.files.len()),
                            });
                            summary_lines.push(format!(
                                "- 步骤 {}：已备份 {} 个文件（快照 `{}`）",
                                step_no,
                                out.manifest.files.len(),
                                sid
                            ));
                            hud.set_undo_snapshots(load_hud_undo_snapshots());
            hud.set_audit_entries(load_hud_audit_entries());
                        }
                        Err(_) => {
                            hud.push_activity(&ActivityEvent {
                                kind: ActivityKind::Info,
                                elapsed_ms,
                                summary: format!("步骤 {} · 目标文件尚未生成，跳过备份", step_no),
                                detail: String::new(),
                            });
                        }
                    }
                }
                ResolvedStep::Confirm { message } => {
                    if engine.confirm_destructive() {
                        let dec = hud
                            .request_confirmation(&ConfirmRequest {
                                action_label: format!("确认执行工作流：{}", resolved.name),
                                detail: message.clone(),
                                timeout_secs: 30,
                                target: None,
                            })
                            .await;
                        if dec != ConfirmDecision::Confirmed {
                            hud.finish_turn(
                                "ready",
                                "已取消工作流",
                                &format!("用户取消了工作流「{}」。", resolved.name),
                                t0.elapsed().as_millis() as u64,
                            );
                            return;
                        }
                    }
                }
                ResolvedStep::AgentStep {
                    prompt,
                    timeout_sec,
                } => {
                    hud.push_activity(&ActivityEvent {
                        kind: ActivityKind::Thinking,
                        elapsed_ms,
                        summary: format!("步骤 {} · 执行桌面任务", step_no),
                        detail: prompt.chars().take(120).collect(),
                    });
                    match tokio::time::timeout(
                        Duration::from_secs(*timeout_sec),
                        engine.run(prompt),
                    )
                    .await
                    {
                        Ok(res) => {
                            sync_outcome_kv_metrics(&hud, &res);
                            if res.cancelled {
                                hud.finish_turn(
                                    "ready",
                                    "已停止",
                                    &format!("工作流「{}」在步骤 {} 已停止。", resolved.name, step_no),
                                    t0.elapsed().as_millis() as u64,
                                );
                                return;
                            }
                            if !res.reply.trim().is_empty() {
                                summary_lines.push(res.reply.trim().to_string());
                            }
                        }
                        Err(_) => {
                            let _ = engine.interrupt("routine_step_timeout").await;
                            hud.finish_turn(
                                "error",
                                "步骤超时",
                                &format!(
                                    "工作流「{}」步骤 {} 超时（{}s）。",
                                    resolved.name, step_no, timeout_sec
                                ),
                                t0.elapsed().as_millis() as u64,
                            );
                            return;
                        }
                    }
                }
                ResolvedStep::CheckFile {
                    path,
                    must_exist,
                    non_empty,
                } => {
                    let expanded = expand_user_path(path);
                    let exists = expanded.exists();
                    let size = std::fs::metadata(&expanded).map(|m| m.len()).unwrap_or(0);
                    let ok = if *must_exist {
                        exists && (!*non_empty || size > 0)
                    } else {
                        !exists
                    };
                    if ok {
                        if exists {
                            artifacts.push(expanded.display().to_string());
                        }
                        summary_lines.push(format!(
                            "- 校验通过：`{}`（{} bytes）",
                            expanded.display(),
                            size
                        ));
                    } else {
                        hud.finish_turn_with_artifacts(
                            "error",
                            "文件校验未通过",
                            &format!(
                                "工作流「{}」校验失败：目标文件 `{}` 不满足要求（exists={}, bytes={}）。",
                                resolved.name,
                                expanded.display(),
                                exists,
                                size
                            ),
                            t0.elapsed().as_millis() as u64,
                            &artifacts,
                        );
                        return;
                    }
                }
            }
        }

        let final_reply = if summary_lines.is_empty() {
            format!("工作流「{}」已完成。", resolved.name)
        } else {
            summary_lines.join("\n")
        };
        let _ = audit.record(
            AuditActionKind::RoutineComplete,
            format!("HUD completed routine '{}' ({})", resolved.name, resolved.id),
            Some(resolved.id.clone()),
            AuditOutcome::Ok,
            last_snapshot_id,
        );
        hud.set_undo_snapshots(load_hud_undo_snapshots());
        hud.finish_turn_with_artifacts(
            "ready",
            "工作流完成",
            &final_reply,
            t0.elapsed().as_millis() as u64,
            &artifacts,
        );
        kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
    })
}

enum ChatEvent {
    StdinLine(String),
    StdinEof,
    HudPrompt(String),
}

fn is_chat_exit_command(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "/quit" | "/exit" | ":q" | ":quit" | "quit" | "exit" | "退出"
    )
}

pub async fn run_chat_mode(
    engine: Arc<DesktopEngine>,
    hud: HudHandle,
    mut sig_rx: mpsc::UnboundedReceiver<HudSignal>,
    prefs: Preferences,
) -> Result<()> {
    let mut settings_ctx = RuntimeSettingsCtx::new(&prefs);
    hud_state(&hud, "transcribing", "KV-Dive 启动中", "正在预热模型…");
    settings_ctx.sync_to_hud(&engine, &hud, None);
    sync_hud_panels(&hud);
    let warm_ms = engine.warm().await;
    let ep_ok = settings_ctx.probe_endpoint(&engine).await;
    settings_ctx.sync_to_hud(&engine, &hud, None);
    let caps = if ep_ok {
        engine.capabilities().await
    } else {
        Default::default()
    };
    let proxy_info = engine
        .worker_proxy_url()
        .await
        .map(|u| format!("，慢脑让路代理={}", u))
        .unwrap_or_default();
    if ep_ok {
        println!(
            "KV-Dive 全双工终端模式就绪（预热 {}ms，KVMem 协同={}{}）",
            warm_ms,
            if caps.has_codesign() { "ON" } else { "STOCK" },
            proxy_info
        );
        println!("直接输入指令回车执行；执行中输入「停」立即打断或输入新指令中途改口；输入 :prewarm 预填当前屏幕；输入 /quit、exit 或空行退出。");
        hud_state(&hud, "ready", "KV-Dive 就绪", "等待指令…");
    } else {
        println!(
            "[警告] 模型端点未连接（{} · {}）。请先运行 `kv-dive init --preset deepseek`（或 gemini/zhipu/openai/ollama），或在右上角 HUD 引导卡/设置页配置端点；输入 /quit 退出。",
            engine.current_kvmem_url(),
            settings_ctx.endpoint_detail
        );
        hud_state(&hud, "error", "模型端点未连接", &settings_ctx.endpoint_detail);
    }

    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<()>();
    let worker_poller = spawn_worker_hud_poller(engine.clone(), hud.clone(), Some(done_tx.clone()));

    let stdin_is_tty = io::stdin().is_terminal();
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<ChatEvent>();
    let input_tx_bg = input_tx.clone();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut line = String::new();
        loop {
            match stdin.read_line(&mut line) {
                Ok(0) => {
                    let _ = input_tx_bg.send(ChatEvent::StdinEof);
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim().to_string();
                    let _ = input_tx_bg.send(ChatEvent::StdinLine(trimmed));
                    line.clear();
                }
                Err(_) => {
                    let _ = input_tx_bg.send(ChatEvent::StdinEof);
                    break;
                }
            }
        }
    });

    let mut active_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut pending_piped: VecDeque<String> = VecDeque::new();
    let mut eof_received = false;

    let spawn_chat_turn = |line: String,
                           eng: Arc<DesktopEngine>,
                           hud_c: HudHandle,
                           done_notify: mpsc::UnboundedSender<()>|
     -> tokio::task::JoinHandle<()> {
        clear_os_input_cancel();
        tokio::spawn(async move {
            hud_c.begin_turn(&line);
            let res = eng.run(&line).await;
            sync_outcome_kv_metrics(&hud_c, &res);
            println!("{}", format_turn_banner(&res));
            if res.cancelled {
                hud_c.finish_turn("ready", "已停止", "", res.elapsed_ms);
            } else {
                hud_c.finish_turn("ready", "已完成", &res.reply, res.elapsed_ms);
                kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
            }
            let _ = done_notify.send(());
        })
    };

    loop {
        tokio::select! {
            Some(()) = done_rx.recv() => {
                settings_ctx.sync_to_hud(&engine, &hud, None);
                hud.set_undo_snapshots(load_hud_undo_snapshots());
            hud.set_audit_entries(load_hud_audit_entries());
                if active_task.as_ref().map(|h| h.is_finished()).unwrap_or(true) {
                    active_task = None;
                }
                if active_task.is_none() {
                    let mut should_exit = false;
                    while let Some(next_line) = pending_piped.pop_front() {
                        if is_chat_exit_command(&next_line) {
                            should_exit = true;
                            break;
                        }
                        if next_line == ":prewarm" {
                            let ok = engine.on_speech_start().await;
                            let hit = if ok { engine.await_speech_prefill().await } else { false };
                            println!("[预热] screen_prefill={}", hit);
                            continue;
                        }
                        active_task = Some(spawn_chat_turn(
                            next_line,
                            engine.clone(),
                            hud.clone(),
                            done_tx.clone(),
                        ));
                        break;
                    }
                    if should_exit || (eof_received && active_task.is_none()) {
                        break;
                    }
                }
            }
            Some(ev) = input_rx.recv() => {
                match ev {
                    ChatEvent::StdinEof => {
                        eof_received = true;
                        let busy = active_task.as_ref().map(|h| !h.is_finished()).unwrap_or(false);
                        if !busy && pending_piped.is_empty() {
                            break;
                        }
                    }
                    ChatEvent::StdinLine(line) | ChatEvent::HudPrompt(line) => {
                        let is_busy = active_task.as_ref().map(|h| !h.is_finished()).unwrap_or(false);
                        // On non-TTY piped stdin, queue lines sequentially so a follow-up line or
                        // `/quit` does not immediately cancel the previous turn at 0ms.
                        if !stdin_is_tty && is_busy {
                            pending_piped.push_back(line);
                            continue;
                        }
                        if is_chat_exit_command(&line) {
                            break;
                        }
                        if line == ":prewarm" {
                            let ok = engine.on_speech_start().await;
                            let hit = if ok { engine.await_speech_prefill().await } else { false };
                            println!("[预热] screen_prefill={}", hit);
                            continue;
                        }
                        if matches!(line.as_str(), "停" | "停止" | "别动" | "stop" | "cancel") {
                            if is_busy {
                                engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                                let stop_ms = engine.stop_and_reset("chat_barge_in").await;
                                if let Some(h) = active_task.take() {
                                    drain_or_abort(h, 150).await;
                                }
                                println!("[打断 {}ms] 已停止当前操作", stop_ms);
                            } else if engine.running_workers_count().await > 0 {
                                let ids = engine.cancel_workers(None).await;
                                println!("[已取消后台任务] {:?}", ids);
                            } else {
                                println!("[已停止] 当前无进行中任务");
                            }
                            hud_state(&hud, "ready", "已停止", "等待下一条指令");
                            continue;
                        }
                        if let Some(h) = active_task.take() {
                            if !h.is_finished() {
                                engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                                let stop_ms = engine.interrupt("chat_steer").await;
                                drain_or_abort(h, 200).await;
                                println!("[改口 {}ms] 保留进度并切换至新指令：{}", stop_ms, line);
                            }
                        }
                        active_task = Some(spawn_chat_turn(
                            line,
                            engine.clone(),
                            hud.clone(),
                            done_tx.clone(),
                        ));
                    }
                }
            }
            Some(sig) = sig_rx.recv() => {
                match sig {
                    HudSignal::Stop => {
                        emergency_release_os_inputs();
                        if active_task.as_ref().map(|h| !h.is_finished()).unwrap_or(false) {
                            engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                        }
                        let stop_ms = engine.stop_and_reset_all("hotkey_stop").await;
                        if let Some(h) = active_task.take() {
                            drain_or_abort(h, 150).await;
                        }
                        println!("[紧急停止 {}ms] 已中断前后台所有操作并释放按键", stop_ms);
                        hud_state(&hud, "ready", "已停止", "等待下一条指令");
                    }
                    HudSignal::Takeover => {
                        if active_task.as_ref().map(|h| !h.is_finished()).unwrap_or(false) {
                            emergency_release_os_inputs();
                            engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                            let stop_ms = engine.interrupt("manual_takeover").await;
                            if let Some(h) = active_task.take() {
                                drain_or_abort(h, 150).await;
                            }
                            println!("[接管 {}ms] 检测到手动鼠标操作，已暂停助手并释放按键", stop_ms);
                            hud_state(&hud, "takeover", "已暂停", "检测到手动操作");
                        }
                    }
                    HudSignal::Mute => {}
                    HudSignal::ToggleSound => {
                        let next = !kv_audio::is_sound_enabled();
                        kv_audio::set_sound_enabled(next);
                        hud.set_sound_enabled(next);
                        let _ = save_preferences_patch(
                            &settings_ctx.settings_path,
                            &PreferencesPatch {
                                sound_enabled: Some(next),
                                ..Default::default()
                            },
                        );
                        settings_ctx.sync_to_hud(&engine, &hud, None);
                    }
                    HudSignal::CancelWorkers => {
                        let ids = engine.cancel_workers(None).await;
                        if !ids.is_empty() {
                            println!("[托盘/HUD] 已取消后台慢脑任务 {:?}", ids);
                            hud.set_worker_status(None);
                            hud_state(&hud, "ready", "后台已取消", "慢脑任务已停止");
                        }
                    }
                    HudSignal::OpenWorkspace => {
                        let _ = kv_core::planner::worker::open_worker_workspace(
                            engine.current_worker_config().as_ref(),
                        );
                    }
                    HudSignal::OpenFile(path) => {
                        let _ = kv_core::planner::worker::open_workspace_file(
                            engine.current_worker_config().as_ref(),
                            &path,
                        );
                    }
                    HudSignal::SubmitPrompt(text) => {
                        let _ = input_tx.send(ChatEvent::HudPrompt(text));
                    }
                    HudSignal::ToggleVoiceSession
                    | HudSignal::PttState(_)
                    | HudSignal::HudInteracting(_)
                    | HudSignal::StartVoiceTest
                    | HudSignal::CancelVoiceTest => {}
                    HudSignal::RefreshPanels => {
                        sync_hud_panels(&hud);
                        settings_ctx.sync_to_hud(&engine, &hud, None);
                    }
                    HudSignal::UndoSnapshot(id) => {
                        handle_hud_undo(&hud, id);
                    }
                    HudSignal::SaveLastRoutine { id, name } => {
                        handle_hud_save_last_routine(&hud, id, name);
                    }
                    HudSignal::RunRoutine { id, params } => {
                        if let Some(h) = active_task.take() {
                            if !h.is_finished() {
                                engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                                let _ = engine.interrupt("hud_routine_start").await;
                                drain_or_abort(h, 200).await;
                            }
                        }
                        clear_os_input_cancel();
                        active_task = Some(spawn_hud_routine_task(
                            engine.clone(),
                            hud.clone(),
                            id,
                            params,
                        ));
                    }
                    HudSignal::ToggleAutostart => {
                        let next = !platform_is_autostart_enabled();
                        if let Err(e) = platform_set_autostart_enabled(next) {
                            eprintln!("[托盘] 更新开机自启失败：{}", e);
                        }
                        settings_ctx.sync_to_hud(&engine, &hud, None);
                    }
                    HudSignal::UpdateSettings(patch) => {
                        settings_ctx.apply_patch(*patch, &engine, &hud, None).await;
                    }
                    HudSignal::SaveEndpointProfile {
                        name,
                        url,
                        api_mode,
                        model,
                        api_key,
                    } => {
                        settings_ctx.save_endpoint_profile(
                            SavedEndpointProfile {
                                name,
                                url,
                                api_mode,
                                model,
                                api_key,
                            },
                            &engine,
                            &hud,
                            None,
                        );
                    }
                    HudSignal::SwitchEndpointProfile { name } => {
                        settings_ctx
                            .switch_endpoint_profile(&name, &engine, &hud, None)
                            .await;
                    }
                    HudSignal::DeleteEndpointProfile { name } => {
                        settings_ctx.delete_endpoint_profile(&name, &engine, &hud, None);
                    }
                    HudSignal::UpdateWorker {
                        enabled,
                        adapter,
                        cmd,
                        workdir,
                        persist_session,
                    } => {
                        settings_ctx
                            .update_worker_config(
                                enabled,
                                &adapter,
                                &cmd,
                                &workdir,
                                persist_session,
                                &engine,
                                &hud,
                                None,
                            )
                            .await;
                    }
                    HudSignal::ResetWorkerSessions { workdir } => {
                        settings_ctx.reset_worker_sessions(
                            workdir.as_deref(),
                            &engine,
                            &hud,
                            None,
                        );
                    }
                    HudSignal::ProbeHealth => {
                        engine.kv().reset_capabilities().await;
                        let ok = settings_ctx.probe_endpoint(&engine).await;
                        settings_ctx.sync_to_hud(&engine, &hud, None);
                        if ok {
                            let eng_bg = engine.clone();
                            tokio::spawn(async move {
                                let _ = eng_bg.warm().await;
                            });
                            hud_state(&hud, "ready", "KV-Dive 就绪", "等待指令…");
                        } else {
                            hud_state(
                                &hud,
                                "error",
                                "模型端点未连接",
                                &settings_ctx.endpoint_detail,
                            );
                        }
                    }
                    HudSignal::PowerResume => {}
                    HudSignal::Quit => {
                        println!("[托盘] 正在退出 KV-Dive…");
                        break;
                    }
                }
            }
        }
    }
    worker_poller.abort();
    let _ = engine.stop_and_reset_all("chat_exit").await;
    hud.close();
    Ok(())
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn platform_media_guard_mode(mode: AudioGuardMode) -> platform_audio::MediaGuardMode {
    match mode {
        AudioGuardMode::Auto => platform_audio::MediaGuardMode::Auto,
        AudioGuardMode::AlwaysOn => platform_audio::MediaGuardMode::AlwaysOn,
        AudioGuardMode::Off => platform_audio::MediaGuardMode::Off,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_audio_guard(
    echo_env_forced: bool,
    media_guard_mode: AudioGuardMode,
    media_guard_explicit: bool,
    is_headphones: bool,
    speaker_playing: bool,
    settings_ctx: &mut RuntimeSettingsCtx,
    voice: Option<&VoicePipeline>,
) -> ResolvedAudioGuard {
    let requested_echo = EchoSuppressMode::from_str_lossy(&settings_ctx.echo_suppress);
    let loopback_active = voice.is_some_and(|v| v.is_loopback_active());
    let policy = resolve_audio_guard_policy(AudioGuardInput {
        requested_echo,
        echo_env_forced,
        media_guard_mode,
        media_guard_explicit,
        is_headphones,
        loopback_active,
        speaker_playing,
    });
    if let Some(v) = voice {
        v.set_aec_bypass(policy.headphone_aec_bypass);
        v.set_echo_suppress_mode(requested_echo);
        v.set_media_paused(policy.media_paused);
    }
    settings_ctx.echo_bypass_headphones = policy.headphone_aec_bypass;
    settings_ctx.media_paused = policy.media_paused;
    policy
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
async fn recv_media_event(
    rx: &mut Option<mpsc::UnboundedReceiver<platform_audio::PlaybackGateEvent>>,
) -> Option<platform_audio::PlaybackGateEvent> {
    match rx.as_mut() {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
async fn recv_media_event(_rx: &mut Option<u8>) -> Option<u8> {
    std::future::pending().await
}

pub async fn run_mic_mode(
    engine: Arc<DesktopEngine>,
    hud: HudHandle,
    mut sig_rx: mpsc::UnboundedReceiver<HudSignal>,
    prefs: Preferences,
) -> Result<()> {
    let audio_dir = find_audio_dir();
    let mut settings_ctx = RuntimeSettingsCtx::new(&prefs);
    settings_ctx.ptt_key_label = hud.ptt_shortcut_label();
    let (env_echo_mode, env_echo_explicit) = EchoSuppressMode::from_env_with_explicit();
    let echo_env_forced =
        env_echo_explicit && matches!(env_echo_mode, EchoSuppressMode::Aec | EchoSuppressMode::Gate);
    let (media_guard_mode, media_guard_explicit) = AudioGuardMode::from_env_with_explicit();

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let initial_endpoint = platform_audio::probe_default_render_endpoint();
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let mut is_headphones = initial_endpoint.as_ref().is_some_and(|ep| ep.is_headphones);
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let is_headphones = false;
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let mut speaker_playing = false;
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let speaker_playing = false;

    let init_requested_echo = EchoSuppressMode::from_str_lossy(&settings_ctx.echo_suppress);
    let init_policy = resolve_audio_guard_policy(AudioGuardInput {
        requested_echo: init_requested_echo,
        echo_env_forced,
        media_guard_mode,
        media_guard_explicit,
        is_headphones,
        loopback_active: false,
        speaker_playing,
    });

    hud_state(
        &hud,
        "transcribing",
        "KV-Dive 启动中",
        "正在预热模型与语音识别…",
    );
    settings_ctx.sync_to_hud(&engine, &hud, None);
    sync_hud_panels(&hud);
    println!("KV-Dive Rust 原生语音助手启动中…");

    let omni_direct_audio = engine.current_api_mode() == LlmApiMode::OpenAiCompatible
        && kv_client::omni::is_omni_model(&engine.current_model());
    let omni_playback = if omni_direct_audio && kv_client::omni::omni_audio_output_enabled() {
        let playback = kv_audio::start_audio_playback();
        let playback_sink = playback.clone();
        engine.kv().set_audio_sink(Some(Arc::new(
            move |chunk: kv_client::AudioChunk| {
                playback_sink.push(chunk.data, chunk.first, chunk.last);
            },
        )));
        Some(playback)
    } else {
        engine.kv().set_audio_sink(None);
        None
    };

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    if let Some(ref ep) = initial_endpoint {
        if init_policy.headphone_aec_bypass {
            println!(
                "[音频输出] 检测到耳机/耳麦（{} · form_factor={}），自动旁路回声消除与系统回路采集（零音色损耗）",
                ep.name, ep.form_factor
            );
        } else {
            println!(
                "[音频输出] 默认输出设备：{}（form_factor={}，headphones={}，media_guard={}）",
                ep.name,
                ep.form_factor,
                ep.is_headphones,
                media_guard_mode.as_str()
            );
        }
    }

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<VoiceEvent>();
    engine.set_asr_hotwords(settings_ctx.asr_hotwords.clone());
    let init_asr_cfg = settings_ctx.to_asr_runtime_config();
    let warm_fut = engine.warm();
    let voice_fut = VoicePipeline::start_with_asr_config(
        audio_dir.clone(),
        prefs.input_device.clone(),
        init_requested_echo,
        init_policy.headphone_aec_bypass,
        ev_tx.clone(),
        omni_direct_audio,
        init_asr_cfg,
    );
    let (warm_ms, voice_res) = tokio::join!(warm_fut, voice_fut);
    let mut voice: Option<VoicePipeline> = match voice_res {
        Ok(v) => {
            settings_ctx.voice_available = true;
            settings_ctx.voice_backend = v.backend_name().to_string();
            let vm = VoiceMode::from_str_lossy(&settings_ctx.voice_mode);
            v.set_voice_mode(vm);
            if vm == VoiceMode::Session {
                // Start quietly in standby; tap Alt+V (or HUD mic) to start hands-free voice session.
                v.set_session_active(false);
            }
            hud.set_voice_hotkey_mode(vm.as_str());
            Some(v)
        }
        Err(e) => {
            settings_ctx.voice_available = false;
            settings_ctx.voice_backend = "仅文字模式".into();
            hud.set_voice_hotkey_mode("off");
            let setup_hint = if cfg!(target_os = "windows") {
                "scripts\\setup-win.ps1"
            } else {
                "scripts/setup-linux.sh"
            };
            eprintln!(
                "[提示] 本地语音未启用（{}），已自动切换为文字快捷模式：按 Alt+Space 呼出指令栏，或运行 {} 安装语音模型。",
                e, setup_hint
            );
            None
        }
    };

    let active_policy = apply_audio_guard(
        echo_env_forced,
        media_guard_mode,
        media_guard_explicit,
        is_headphones,
        speaker_playing,
        &mut settings_ctx,
        voice.as_ref(),
    );

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let mut last_policy = Some(active_policy);
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let (media_monitor, mut media_rx) = if voice.is_some() {
        let speaker_playing_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mtx, mrx) = mpsc::unbounded_channel::<platform_audio::PlaybackGateEvent>();
        let mon = platform_audio::SpeakerPlaybackMonitor::start(
            platform_media_guard_mode(media_guard_mode),
            active_policy.monitor_speaker_peaks,
            speaker_playing_flag,
            Arc::new(kv_audio::is_chime_echo_guard_active),
            mtx,
        );
        (Some(mon), Some(mrx))
    } else {
        (None, None)
    };
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let mut media_rx: Option<u8> = {
        let _ = active_policy;
        None
    };

    let ep_ok = settings_ctx.probe_endpoint(&engine).await;
    settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
    let caps = if ep_ok {
        engine.capabilities().await
    } else {
        Default::default()
    };
    let proxy_info = engine
        .worker_proxy_url()
        .await
        .map(|u| format!("，慢脑让路代理={}", u))
        .unwrap_or_default();
    if ep_ok {
        if let Some(ref v) = voice {
            let mode_hint = match settings_ctx.voice_mode.as_str() {
                "session" => match settings_ctx.ptt_key_label.as_deref() {
                    Some(k) => format!(
                        "当前待命：按住 {} 即说即发，或轻按 Alt+V（/点胶囊麦克风）开启连续语音，说完说「结束语音/休眠」退出",
                        k
                    ),
                    None => "当前已待命，轻按 Alt+V（或点胶囊麦克风）开启连续语音，说完可语音说「结束语音/休眠」退出".into(),
                },
                "ptt" => format!("按住 {} 说话，松开执行", settings_ctx.ptt_release_hint()),
                _ => "直接说话即可控制电脑".into(),
            };
            let echo_label = if settings_ctx.echo_bypass_headphones {
                format!("{}(耳机自动旁路)", settings_ctx.echo_suppress)
            } else {
                settings_ctx.echo_suppress.clone()
            };
            println!(
                "就绪（预热 {}ms，ASR={}，模式={}，回声抑制={}，KVMem 协同={}{}{}）！{}；Alt+Space 快捷指令栏；Alt+Shift+S 紧急停止；直接按回车退出。",
                warm_ms,
                v.backend_name(),
                settings_ctx.voice_mode,
                echo_label,
                if caps.has_codesign() { "ON" } else { "STOCK" },
                proxy_info,
                if omni_direct_audio { "，Qwen-Omni 直接音频" } else { "" },
                mode_hint
            );
        } else {
            println!(
                "就绪（预热 {}ms，仅文字模式，KVMem 协同={}{}）！按 Alt+Space 呼出快捷指令栏或直接在此输入指令；Alt+Shift+S 紧急停止；直接按回车退出。",
                warm_ms,
                if caps.has_codesign() { "ON" } else { "STOCK" },
                proxy_info
            );
        }
        settings_ctx.sync_idle_hud(&hud, voice.as_ref());
    } else {
        println!(
            "[警告] 模型端点未连接（{} · {}）。请先在右上角 60 秒引导卡中选云端预设（DeepSeek / Gemini / 智谱 / OpenAI）或运行 `kv-dive init --preset deepseek`；直接按回车退出。",
            engine.current_kvmem_url(),
            settings_ctx.endpoint_detail
        );
        hud_state(
            &hud,
            "error",
            "模型端点未连接",
            &settings_ctx.endpoint_detail,
        );
    }

    let (panel_refresh_tx, mut panel_refresh_rx) = mpsc::unbounded_channel::<()>();
    let worker_poller = spawn_worker_hud_poller(engine.clone(), hud.clone(), Some(panel_refresh_tx));
    let mut idle_tick = tokio::time::interval(Duration::from_secs(1));
    let mut last_voice_activity = std::time::Instant::now();
    let mut in_speech_ui = false;

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut line = String::new();
        while stdin.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            let trimmed = line.trim().to_string();
            let _ = stdin_tx.send(trimmed);
            line.clear();
        }
    });

    let mut active_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut voice_ev_open = voice.is_some();
    let mut stdin_open = true;
    let mut voice_test_started: Option<std::time::Instant> = None;
    let mut last_loopback_active = voice.as_ref().is_some_and(|v| v.is_loopback_active());

    loop {
        tokio::select! {
            Some(()) = panel_refresh_rx.recv() => {
                settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                hud.set_undo_snapshots(load_hud_undo_snapshots());
            hud.set_audit_entries(load_hud_audit_entries());
            }
            _ = idle_tick.tick() => {
                if active_task.as_ref().is_some_and(|h| h.is_finished()) {
                    active_task = None;
                    settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                    hud.set_undo_snapshots(load_hud_undo_snapshots());
            hud.set_audit_entries(load_hud_audit_entries());
                }
                if voice_test_started.is_some_and(|t| t.elapsed() >= Duration::from_secs(12)) {
                    voice_test_started = None;
                    if let Some(ref v) = voice {
                        v.set_voice_test_mode(false);
                    }
                    hud.set_voice_test(Some(HudVoiceTestState {
                        active: false,
                        status: "empty".into(),
                        backend: settings_ctx.voice_backend.clone(),
                        error: "12 秒内未检测到说话声音，请检查麦克风设备或音量后重试".into(),
                        ..Default::default()
                    }));
                }
                if let Some(ref v) = voice {
                    let cur_lb = v.is_loopback_active();
                    if cur_lb != last_loopback_active {
                        last_loopback_active = cur_lb;
                        let policy = apply_audio_guard(
                            echo_env_forced,
                            media_guard_mode,
                            media_guard_explicit,
                            is_headphones,
                            speaker_playing,
                            &mut settings_ctx,
                            voice.as_ref(),
                        );
                        #[cfg(any(target_os = "windows", target_os = "linux"))]
                        {
                            last_policy = Some(policy);
                            if let Some(ref mon) = media_monitor {
                                mon.set_enabled(policy.monitor_speaker_peaks);
                            }
                        }
                        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
                        let _ = policy;
                        settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                    }
                    let is_busy = active_task
                        .as_ref()
                        .map(|h| !h.is_finished())
                        .unwrap_or(false);
                    if settings_ctx.voice_mode == "session"
                        && v.is_session_active()
                        && !v.is_muted()
                        && !v.is_hud_paused()
                        && settings_ctx.voice_idle_sec > 0
                        && !in_speech_ui
                        && !is_busy
                        && last_voice_activity.elapsed() >= Duration::from_secs(settings_ctx.voice_idle_sec)
                        && engine.running_workers_count().await == 0
                    {
                        v.set_session_active(false);
                        settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                        println!(
                            "[自动待命] 连续 {}s 无语音交互，已自动进入待命（{}）",
                            settings_ctx.voice_idle_sec,
                            settings_ctx.standby_detail()
                        );
                        hud_state(&hud, "standby", "空闲已待命", &settings_ctx.standby_detail());
                    }
                }
            }
            Some(media_ev) = recv_media_event(&mut media_rx) => {
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                {
                    let prev_policy = last_policy;
                    is_headphones = media_ev.is_headphones;
                    speaker_playing = media_ev.paused;
                    let policy = apply_audio_guard(
                        echo_env_forced,
                        media_guard_mode,
                        media_guard_explicit,
                        is_headphones,
                        speaker_playing,
                        &mut settings_ctx,
                        voice.as_ref(),
                    );
                    last_policy = Some(policy);
                    if let Some(ref mon) = media_monitor {
                        mon.set_enabled(policy.monitor_speaker_peaks);
                    }
                    if media_ev.endpoint_changed {
                        let dev_label = if media_ev.device_name.is_empty() {
                            "默认输出设备"
                        } else {
                            media_ev.device_name.as_str()
                        };
                        if policy.headphone_aec_bypass {
                            println!(
                                "[音频输出] 切换至耳机/耳麦（{} · form_factor={}），已自动旁路回声消除与系统回路采集",
                                dev_label, media_ev.form_factor
                            );
                        } else if prev_policy.is_some_and(|p| p.headphone_aec_bypass)
                            && policy.run_loopback
                        {
                            println!(
                                "[音频输出] 切换至外放设备（{} · form_factor={}），已恢复回声消除与系统回路采集",
                                dev_label, media_ev.form_factor
                            );
                        } else {
                            println!(
                                "[音频输出] 默认输出设备切换为：{}（form_factor={}）",
                                dev_label, media_ev.form_factor
                            );
                        }
                    }
                    let was_paused = prev_policy.is_some_and(|p| p.media_paused);
                    if policy.media_paused && !was_paused {
                        let dev_tag = if media_ev.device_name.is_empty() {
                            String::new()
                        } else {
                            format!("（{}）", media_ev.device_name)
                        };
                        println!(
                            "[防误触] 检测到外放音频{}，已暂停免手监听（按住 {} 可随时说话；停播或戴耳机后自动恢复）",
                            dev_tag,
                            settings_ctx.hud_ptt_shortcut()
                        );
                    } else if !policy.media_paused && was_paused {
                        println!("[防误触] 外放音频已停止，已恢复免手监听");
                    }
                    if prev_policy != Some(policy) {
                        last_loopback_active = voice.as_ref().is_some_and(|v| v.is_loopback_active());
                        settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                    }
                }
                #[cfg(not(any(target_os = "windows", target_os = "linux")))]
                let _ = media_ev;
            }
            stdin_res = stdin_rx.recv(), if stdin_open => {
                let Some(line) = stdin_res else {
                    stdin_open = false;
                    continue;
                };
                if line.is_empty() {
                    break;
                }
                if line.eq_ignore_ascii_case("m") || line.eq_ignore_ascii_case("mute") {
                    if let Some(ref v) = voice {
                        if settings_ctx.voice_mode == "session" {
                            let next = !v.is_session_active() || v.is_muted();
                            v.set_muted(false);
                            v.set_session_active(next);
                            if next {
                                last_voice_activity = std::time::Instant::now();
                                kv_audio::play_chime_async(kv_audio::ChimeKind::ListenStart);
                                println!("[状态] 语音会话已开启（直接说话即可，说「结束语音」或按 Alt+V 待命）");
                            } else {
                                kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                                println!("[状态] 已进入待命（按 Alt+V 或输入 m 重新唤醒）");
                            }
                            settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                            settings_ctx.sync_idle_hud(&hud, voice.as_ref());
                        } else {
                            let next = !v.is_muted();
                            v.set_muted(next);
                            if next {
                                println!("[状态] 已静音（再次输入 m 或按 Alt+Shift+M 恢复）");
                            } else {
                                println!("[状态] 已恢复监听");
                            }
                            settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                            settings_ctx.sync_idle_hud(&hud, voice.as_ref());
                        }
                    } else {
                        println!("[状态] 当前为文字模式（未加载本地语音），按 Alt+Space 呼出指令栏");
                    }
                } else {
                    if let Some(h) = active_task.take() {
                        if !h.is_finished() {
                            engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                            let _ = engine.interrupt("typed_steer").await;
                            drain_or_abort(h, 200).await;
                        }
                    }
                    let eng = engine.clone();
                    let hud_c = hud.clone();
                    clear_os_input_cancel();
                    active_task = Some(tokio::spawn(async move {
                        println!("[指令] {}", line);
                        hud_c.begin_turn(&line);
                        let res = eng.run(&line).await;
                        sync_outcome_kv_metrics(&hud_c, &res);
                        println!("{}", format_turn_banner(&res));
                        if res.cancelled {
                            hud_c.finish_turn("ready", "已停止", "", res.elapsed_ms);
                        } else {
                            hud_c.finish_turn("ready", "已完成", &res.reply, res.elapsed_ms);
                            kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                        }
                    }));
                }
            }
            Some(sig) = sig_rx.recv() => {
                match sig {
                    HudSignal::Stop => {
                        emergency_release_os_inputs();
                        if let Some(ref pb) = omni_playback {
                            pb.stop();
                        }
                        if active_task.as_ref().map(|h| !h.is_finished()).unwrap_or(false) {
                            engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                        }
                        let stop_ms = engine.stop_and_reset_all("hotkey_stop").await;
                        if let Some(h) = active_task.take() {
                            drain_or_abort(h, 150).await;
                        }
                        println!("[紧急停止 {}ms] 已中断前后台所有操作并释放按键", stop_ms);
                        hud_state(&hud, "ready", "已停止", "等待下一条指令");
                    }
                    HudSignal::ToggleVoiceSession | HudSignal::Mute => {
                        if let Some(ref v) = voice {
                            if settings_ctx.voice_mode == "session" {
                                let wake = !v.is_session_active() || v.is_muted();
                                v.set_muted(false);
                                v.set_session_active(wake);
                                if wake {
                                    last_voice_activity = std::time::Instant::now();
                                    kv_audio::play_chime_async(kv_audio::ChimeKind::ListenStart);
                                    println!("[语音会话] 已开启连续对话（直接说话即可 · 说「结束语音」或按 Alt+V 待命）");
                                    hud_state(&hud, "ready", "语音会话中", "直接说话即可 · 说「结束语音」待命");
                                } else {
                                    kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                                    println!("[语音会话] 已进入待命（{}）", settings_ctx.standby_detail());
                                    hud_state(&hud, "standby", "语音待命", &settings_ctx.standby_detail());
                                }
                                settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                            } else {
                                let next = !v.is_muted();
                                v.set_muted(next);
                                if next {
                                    println!("[快捷键] 已静音（Alt+Shift+M 恢复）");
                                } else {
                                    println!("[快捷键] 已恢复监听");
                                }
                                settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                                settings_ctx.sync_idle_hud(&hud, voice.as_ref());
                            }
                        } else {
                            hud_state(&hud, "ready", "文字模式", "按 Alt+Space 输入指令");
                        }
                    }
                    HudSignal::ToggleSound => {
                        let next = !kv_audio::is_sound_enabled();
                        kv_audio::set_sound_enabled(next);
                        hud.set_sound_enabled(next);
                        let _ = save_preferences_patch(
                            &settings_ctx.settings_path,
                            &PreferencesPatch {
                                sound_enabled: Some(next),
                                ..Default::default()
                            },
                        );
                        settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                    }
                    HudSignal::PttState(active) => {
                        if let Some(ref v) = voice {
                            v.set_ptt_active(active);
                            let is_busy = active_task
                                .as_ref()
                                .map(|h| !h.is_finished())
                                .unwrap_or(false);
                            let ptt_owns_ui = should_ptt_drive_listening_hud(
                                v.voice_mode(),
                                v.is_session_active(),
                                v.is_media_paused(),
                            );
                            if active
                                && !v.is_muted()
                                && !v.is_hud_paused()
                                && !is_busy
                                && ptt_owns_ui
                            {
                                in_speech_ui = true;
                                last_voice_activity = std::time::Instant::now();
                                let _ = engine.on_speech_start().await;
                                kv_audio::play_chime_async(kv_audio::ChimeKind::ListenStart);
                                let hint = format!("松开 {} 开始执行", settings_ctx.ptt_release_hint());
                                hud_state(&hud, "listening", "按住说话中…", &hint);
                            }
                        }
                    }
                    HudSignal::HudInteracting(active) => {
                        let has_voice = voice.is_some();
                        if let Some(ref v) = voice {
                            v.set_hud_paused(active);
                            if !active && voice_test_started.take().is_some() {
                                v.set_voice_test_mode(false);
                                hud.set_voice_test(None);
                            }
                        }
                        if active && in_speech_ui {
                            in_speech_ui = false;
                            engine.clear_speech_active();
                        }
                        if !active {
                            last_voice_activity = std::time::Instant::now();
                        }
                        hud.set_hud_paused(active && has_voice);
                    }
                    HudSignal::StartVoiceTest => {
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if is_busy {
                            hud.set_voice_test(Some(HudVoiceTestState {
                                active: false,
                                status: "error".into(),
                                backend: settings_ctx.voice_backend.clone(),
                                error: "当前有任务正在执行，请先停止后再测试语音识别".into(),
                                ..Default::default()
                            }));
                        } else if let Some(ref v) = voice {
                            v.set_muted(false);
                            v.set_voice_test_mode(true);
                            voice_test_started = Some(std::time::Instant::now());
                            kv_audio::play_chime_async(kv_audio::ChimeKind::ListenStart);
                            hud.set_voice_test(Some(HudVoiceTestState {
                                active: true,
                                status: "listening".into(),
                                backend: settings_ctx.voice_backend.clone(),
                                ..Default::default()
                            }));
                        } else {
                            hud.set_voice_test(Some(HudVoiceTestState {
                                active: false,
                                status: "error".into(),
                                backend: settings_ctx.voice_backend.clone(),
                                error: "未检测到本地麦克风或语音组件".into(),
                                ..Default::default()
                            }));
                        }
                    }
                    HudSignal::CancelVoiceTest => {
                        voice_test_started = None;
                        if let Some(ref v) = voice {
                            v.set_voice_test_mode(false);
                        }
                        hud.set_voice_test(None);
                    }
                    HudSignal::RefreshPanels => {
                        sync_hud_panels(&hud);
                        settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                    }
                    HudSignal::UndoSnapshot(id) => {
                        handle_hud_undo(&hud, id);
                    }
                    HudSignal::SaveLastRoutine { id, name } => {
                        handle_hud_save_last_routine(&hud, id, name);
                    }
                    HudSignal::RunRoutine { id, params } => {
                        if let Some(h) = active_task.take() {
                            if !h.is_finished() {
                                engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                                let _ = engine.interrupt("hud_routine_start").await;
                                drain_or_abort(h, 200).await;
                            }
                        }
                        clear_os_input_cancel();
                        active_task = Some(spawn_hud_routine_task(
                            engine.clone(),
                            hud.clone(),
                            id,
                            params,
                        ));
                    }
                    HudSignal::ToggleAutostart => {
                        let next = !platform_is_autostart_enabled();
                        if let Err(e) = platform_set_autostart_enabled(next) {
                            eprintln!("[托盘] 更新开机自启失败：{}", e);
                        } else {
                            println!(
                                "[托盘] 开机自启已{}",
                                if next { "开启" } else { "关闭" }
                            );
                        }
                        settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                    }
                    HudSignal::UpdateSettings(patch) => {
                        let echo_patched = patch.echo_suppress.is_some();
                        let asr_patched = patch.asr_backend.is_some()
                            || patch.asr_url.is_some()
                            || patch.asr_model.is_some()
                            || patch.asr_api_key.is_some();
                        settings_ctx
                            .apply_patch(*patch, &engine, &hud, voice.as_ref())
                            .await;
                        // Hot-start VoicePipeline on-the-fly when user enables cloud/Omni ASR
                        // from text-only mode (uses built-in EnergyVad if sherpa-onnx is absent).
                        if voice.is_none()
                            && asr_patched
                            && matches!(
                                kv_audio::AsrBackendKind::parse_str(&settings_ctx.asr_backend),
                                kv_audio::AsrBackendKind::OpenAiAudio
                                    | kv_audio::AsrBackendKind::OmniChat
                            )
                        {
                            let req_echo =
                                EchoSuppressMode::from_str_lossy(&settings_ctx.echo_suppress);
                            let hot_policy = resolve_audio_guard_policy(AudioGuardInput {
                                requested_echo: req_echo,
                                echo_env_forced,
                                media_guard_mode,
                                media_guard_explicit,
                                is_headphones,
                                loopback_active: false,
                                speaker_playing,
                            });
                            let dev_opt = settings_ctx
                                .input_device
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            match VoicePipeline::start_with_asr_config(
                                audio_dir.clone(),
                                dev_opt,
                                req_echo,
                                hot_policy.headphone_aec_bypass,
                                ev_tx.clone(),
                                omni_direct_audio,
                                settings_ctx.to_asr_runtime_config(),
                            )
                            .await
                            {
                                Ok(v) => {
                                    settings_ctx.voice_available = true;
                                    settings_ctx.voice_backend = format!(
                                        "{} (VAD={})",
                                        v.backend_name(),
                                        v.vad_backend_name()
                                    );
                                    let vm = VoiceMode::from_str_lossy(&settings_ctx.voice_mode);
                                    v.set_voice_mode(vm);
                                    if vm == VoiceMode::Session {
                                        v.set_session_active(false);
                                    }
                                    hud.set_voice_hotkey_mode(vm.as_str());
                                    voice = Some(v);
                                    voice_ev_open = true;
                                    println!(
                                        "[语音引擎] 已免重启热启动云端/Omni 语音：{}",
                                        settings_ctx.voice_backend
                                    );
                                    settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                                    settings_ctx.sync_idle_hud(&hud, voice.as_ref());
                                }
                                Err(e) => {
                                    eprintln!("[语音引擎] 热启动云端/Omni 语音失败：{}", e);
                                }
                            }
                        }
                        if echo_patched {
                            let policy = apply_audio_guard(
                                echo_env_forced,
                                media_guard_mode,
                                media_guard_explicit,
                                is_headphones,
                                speaker_playing,
                                &mut settings_ctx,
                                voice.as_ref(),
                            );
                            #[cfg(any(target_os = "windows", target_os = "linux"))]
                            {
                                last_policy = Some(policy);
                                if let Some(ref mon) = media_monitor {
                                    mon.set_enabled(policy.monitor_speaker_peaks);
                                }
                            }
                            #[cfg(not(any(target_os = "windows", target_os = "linux")))]
                            let _ = policy;
                            last_loopback_active =
                                voice.as_ref().is_some_and(|v| v.is_loopback_active());
                            settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                        }
                    }
                    HudSignal::SaveEndpointProfile {
                        name,
                        url,
                        api_mode,
                        model,
                        api_key,
                    } => {
                        settings_ctx.save_endpoint_profile(
                            SavedEndpointProfile {
                                name,
                                url,
                                api_mode,
                                model,
                                api_key,
                            },
                            &engine,
                            &hud,
                            voice.as_ref(),
                        );
                    }
                    HudSignal::SwitchEndpointProfile { name } => {
                        settings_ctx
                            .switch_endpoint_profile(&name, &engine, &hud, voice.as_ref())
                            .await;
                    }
                    HudSignal::DeleteEndpointProfile { name } => {
                        settings_ctx.delete_endpoint_profile(
                            &name,
                            &engine,
                            &hud,
                            voice.as_ref(),
                        );
                    }
                    HudSignal::UpdateWorker {
                        enabled,
                        adapter,
                        cmd,
                        workdir,
                        persist_session,
                    } => {
                        settings_ctx
                            .update_worker_config(
                                enabled,
                                &adapter,
                                &cmd,
                                &workdir,
                                persist_session,
                                &engine,
                                &hud,
                                voice.as_ref(),
                            )
                            .await;
                    }
                    HudSignal::ResetWorkerSessions { workdir } => {
                        settings_ctx.reset_worker_sessions(
                            workdir.as_deref(),
                            &engine,
                            &hud,
                            voice.as_ref(),
                        );
                    }
                    HudSignal::ProbeHealth => {
                        settings_ctx.refresh_mics();
                        engine.kv().reset_capabilities().await;
                        let ok = settings_ctx.probe_endpoint(&engine).await;
                        settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                        if ok {
                            let eng_bg = engine.clone();
                            tokio::spawn(async move {
                                let _ = eng_bg.warm().await;
                            });
                            settings_ctx.sync_idle_hud(&hud, voice.as_ref());
                        } else {
                            hud_state(
                                &hud,
                                "error",
                                "模型端点未连接",
                                &settings_ctx.endpoint_detail,
                            );
                        }
                    }
                    HudSignal::Takeover => {
                        if let Some(ref pb) = omni_playback {
                            pb.stop();
                        }
                        if active_task.as_ref().map(|h| !h.is_finished()).unwrap_or(false) {
                            emergency_release_os_inputs();
                            engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                            let stop_ms = engine.interrupt("manual_takeover").await;
                            if let Some(h) = active_task.take() {
                                drain_or_abort(h, 150).await;
                            }
                            println!("[接管 {}ms] 检测到手动键鼠操作，已暂停助手并释放按键", stop_ms);
                            hud_state(&hud, "takeover", "已暂停", "检测到手动操作");
                        }
                    }
                    HudSignal::CancelWorkers => {
                        let ids = engine.cancel_workers(None).await;
                        if !ids.is_empty() {
                            println!("[托盘/HUD] 已取消后台慢脑任务 {:?}", ids);
                            hud.set_worker_status(None);
                            hud_state(&hud, "ready", "后台已取消", "慢脑任务已停止");
                        }
                    }
                    HudSignal::OpenWorkspace => {
                        let _ = kv_core::planner::worker::open_worker_workspace(
                            engine.current_worker_config().as_ref(),
                        );
                    }
                    HudSignal::OpenFile(path) => {
                        let _ = kv_core::planner::worker::open_workspace_file(
                            engine.current_worker_config().as_ref(),
                            &path,
                        );
                    }
                    HudSignal::SubmitPrompt(text) => {
                        let trimmed = text.trim().to_string();
                        if !trimmed.is_empty() {
                            if matches!(trimmed.as_str(), "停" | "停止" | "别动" | "stop" | "cancel") {
                                emergency_release_os_inputs();
                                if active_task.as_ref().map(|h| !h.is_finished()).unwrap_or(false) {
                                    engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                                }
                                let _ = engine.stop_and_reset("hud_text_stop").await;
                                if let Some(h) = active_task.take() {
                                    drain_or_abort(h, 150).await;
                                }
                                hud_state(&hud, "ready", "已停止", "等待下一条指令");
                            } else {
                                if let Some(h) = active_task.take() {
                                    if !h.is_finished() {
                                        engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                                        let _ = engine.interrupt("hud_text_steer").await;
                                        drain_or_abort(h, 200).await;
                                    }
                                }
                                let eng = engine.clone();
                                let hud_c = hud.clone();
                                clear_os_input_cancel();
                                active_task = Some(tokio::spawn(async move {
                                    println!("[HUD指令] {}", trimmed);
                                    hud_c.begin_turn(&trimmed);
                                    let res = eng.run(&trimmed).await;
                                    sync_outcome_kv_metrics(&hud_c, &res);
                                    println!("{}", format_turn_banner(&res));
                                    if res.cancelled {
                                        hud_c.finish_turn("ready", "已停止", "", res.elapsed_ms);
                                    } else {
                                        hud_c.finish_turn("ready", "已完成", &res.reply, res.elapsed_ms);
                                        kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                                    }
                                }));
                            }
                        }
                    }
                    HudSignal::PowerResume => {
                        println!("[电源唤醒] 检测到系统从休眠恢复，正在重新连接麦克风与模型端点…");
                        hud_state(&hud, "transcribing", "唤醒重连中", "正在恢复麦克风与推理连接…");
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                        #[cfg(any(target_os = "windows", target_os = "linux"))]
                        {
                            if let Some(ep) = platform_audio::probe_default_render_endpoint() {
                                is_headphones = ep.is_headphones;
                            }
                            let policy = apply_audio_guard(
                                echo_env_forced,
                                media_guard_mode,
                                media_guard_explicit,
                                is_headphones,
                                speaker_playing,
                                &mut settings_ctx,
                                voice.as_ref(),
                            );
                            last_policy = Some(policy);
                            if let Some(ref mon) = media_monitor {
                                mon.set_enabled(policy.monitor_speaker_peaks);
                            }
                        }
                        if let Some(ref v) = voice {
                            v.restart_capture();
                        }
                        settings_ctx.refresh_mics();
                        engine.kv().reset_capabilities().await;
                        let kv_ok = settings_ctx.probe_endpoint(&engine).await;
                        settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                        if kv_ok {
                            settings_ctx.sync_idle_hud(&hud, voice.as_ref());
                        } else {
                            hud_state(&hud, "error", "模型端点未连接", &settings_ctx.endpoint_detail);
                        }
                    }
                    HudSignal::Quit => {
                        println!("[托盘] 正在退出 KV-Dive…");
                        break;
                    }
                }
            }
            Some(ev) = ev_rx.recv(), if voice_ev_open => {
                match ev {
                    VoiceEvent::MicReady(name) => {
                        println!("[麦克风] 已连接：{}", name);
                        settings_ctx.active_mic_name = name;
                        settings_ctx.refresh_mics();
                        settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                    }
                    VoiceEvent::SpeechStart => {
                        if voice_test_started.is_some() {
                            hud.set_voice_test(Some(HudVoiceTestState {
                                active: true,
                                status: "listening".into(),
                                backend: settings_ctx.voice_backend.clone(),
                                ..Default::default()
                            }));
                            continue;
                        }
                        if let Some(ref pb) = omni_playback {
                            pb.stop();
                        }
                        in_speech_ui = true;
                        last_voice_activity = std::time::Instant::now();
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if !is_busy {
                            let _ = engine.on_speech_start().await;
                            let is_ptt = voice.as_ref().is_some_and(|v| v.is_ptt_mode());
                            if !is_ptt && !voice.as_ref().is_some_and(|v| v.is_muted()) {
                                kv_audio::play_chime_async(kv_audio::ChimeKind::ListenStart);
                            }
                            hud_state(&hud, "listening", "正在聆听…", "请说出你的指令");
                        }
                    }
                    VoiceEvent::AudioLevel(level) => {
                        hud.set_audio_level(level);
                    }
                    VoiceEvent::PreviewText(txt) => {
                        if voice_test_started.is_some() {
                            hud.set_voice_test(Some(HudVoiceTestState {
                                active: true,
                                status: "listening".into(),
                                raw_text: txt,
                                backend: settings_ctx.voice_backend.clone(),
                                ..Default::default()
                            }));
                            continue;
                        }
                        last_voice_activity = std::time::Instant::now();
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if is_busy {
                            match engine.on_preview_text(&txt).await {
                                PreviewAction::Cancel => {
                                    if let Some(ref pb) = omni_playback {
                                        pb.stop();
                                    }
                                    engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                                    let _ = engine.stop_and_reset("preview_cancel").await;
                                    if let Some(h) = active_task.take() {
                                        drain_or_abort(h, 150).await;
                                    }
                                    println!("[语音急停] {}", txt);
                                    hud_state(&hud, "ready", "已停止", "等待下一条指令");
                                }
                                PreviewAction::SoftHold => {
                                    hud_state(&hud, "listening", "等待确认", &txt);
                                }
                                PreviewAction::Resume | PreviewAction::Ignore => {}
                            }
                        } else {
                            hud_state(&hud, "preview", "识别预览", &txt);
                        }
                    }
                    VoiceEvent::Transcribing => {
                        if voice_test_started.is_some() {
                            hud.set_voice_test(Some(HudVoiceTestState {
                                active: true,
                                status: "transcribing".into(),
                                backend: settings_ctx.voice_backend.clone(),
                                ..Default::default()
                            }));
                            continue;
                        }
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if !is_busy {
                            hud_state(&hud, "transcribing", "正在转写…", "本地语音识别中…");
                        }
                    }
                    VoiceEvent::SpeechEmpty => {
                        if voice_test_started.is_some() {
                            continue;
                        }
                        let ptt_held = voice.as_ref().is_some_and(|v| v.is_ptt_active());
                        if !ptt_held {
                            in_speech_ui = false;
                            engine.clear_speech_active();
                        }
                        last_voice_activity = std::time::Instant::now();
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if is_busy {
                            engine.set_soft_hold(false);
                        } else if !ptt_held {
                            settings_ctx.sync_idle_hud(&hud, voice.as_ref());
                        }
                    }
                    VoiceEvent::Error(e) => {
                        if voice_test_started.take().is_some() {
                            if let Some(ref v) = voice {
                                v.set_voice_test_mode(false);
                            }
                            hud.set_voice_test(Some(HudVoiceTestState {
                                active: false,
                                status: "error".into(),
                                backend: settings_ctx.voice_backend.clone(),
                                error: e,
                                ..Default::default()
                            }));
                            continue;
                        }
                        in_speech_ui = false;
                        println!("[语音错误] {}", e);
                        hud_state(&hud, "error", "语音识别异常", &e);
                    }
                    VoiceEvent::TranscriptAudio {
                        text,
                        audio_wav,
                        asr_ms,
                        reused,
                    } => {
                        if voice_test_started.take().is_some() {
                            if let Some(ref v) = voice {
                                v.set_voice_test_mode(false);
                            }
                            let repaired_out = engine.repair_asr_with_screen_context(&text).await;
                            let hints = repaired_out
                                .context_hints
                                .iter()
                                .map(|h| format!("{} → {}", h.spoken_span, h.matched_label))
                                .collect();
                            kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                            hud.set_voice_test(Some(HudVoiceTestState {
                                active: false,
                                status: "done".into(),
                                raw_text: text,
                                repaired_text: repaired_out.repaired,
                                asr_ms,
                                backend: settings_ctx.voice_backend.clone(),
                                hints,
                                error: String::new(),
                            }));
                            continue;
                        }
                        in_speech_ui = false;
                        last_voice_activity = std::time::Instant::now();
                        let repaired_out = if text.trim().is_empty() {
                            None
                        } else {
                            Some(engine.repair_asr_with_screen_context(&text).await)
                        };
                        let clean_text = repaired_out
                            .as_ref()
                            .map(|r| r.repaired.clone())
                            .unwrap_or_else(|| text.clone());
                        let planner_text = repaired_out
                            .as_ref()
                            .map(|r| r.planner_text.clone())
                            .unwrap_or_else(|| text.clone());
                        let mode = if clean_text.trim().is_empty() {
                            TurnMode::New
                        } else {
                            TurnTracker::new(0).classify(&clean_text).mode
                        };
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if is_busy && mode == TurnMode::Backchannel {
                            engine.set_soft_hold(false);
                            continue;
                        }
                        println!(
                            "[听见 omni_audio={}B asr={}ms{}] {}",
                            audio_wav.len(),
                            asr_ms,
                            if reused { " preview-hit" } else { "" },
                            if clean_text.trim().is_empty() {
                                "(audio)"
                            } else {
                                clean_text.as_str()
                            }
                        );
                        if mode == TurnMode::SleepVoice {
                            if let Some(ref pb) = omni_playback {
                                pb.stop();
                            }
                            if is_busy {
                                emergency_release_os_inputs();
                                engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                                let _ = engine.stop_and_reset("voice_sleep").await;
                                if let Some(h) = active_task.take() {
                                    drain_or_abort(h, 150).await;
                                }
                            } else {
                                engine.clear_speech_active();
                            }
                            if let Some(ref v) = voice {
                                if settings_ctx.voice_mode == "session" {
                                    v.set_session_active(false);
                                } else {
                                    v.set_muted(true);
                                }
                            }
                            kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                            settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                            println!("[语音退出] 已进入待命（{}）", settings_ctx.standby_detail());
                            hud_state(&hud, "standby", "已进入待命", &settings_ctx.standby_detail());
                            continue;
                        }
                        if is_busy {
                            if let Some(ref pb) = omni_playback {
                                pb.stop();
                            }
                            engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                            if mode == TurnMode::Cancel {
                                let stop_ms = engine.stop_and_reset("voice_cancel").await;
                                if let Some(h) = active_task.take() {
                                    drain_or_abort(h, 150).await;
                                }
                                println!("[已停止 {}ms]", stop_ms);
                                hud_state(&hud, "ready", "已停止", "等待下一条指令");
                                continue;
                            }
                            let _stop_ms = engine.interrupt("voice_steer").await;
                            if let Some(h) = active_task.take() {
                                drain_or_abort(h, 200).await;
                            }
                        } else {
                            let _ = active_task.take();
                            if mode == TurnMode::Cancel && engine.running_workers_count().await > 0 {
                                let ids = engine.cancel_workers(None).await;
                                println!("[已取消后台任务] {:?}", ids);
                                hud_state(&hud, "ready", "后台已取消", "慢脑任务已停止");
                                continue;
                            }
                        }
                        let eng = engine.clone();
                        let hud_c = hud.clone();
                        let display = if clean_text.trim().is_empty() {
                            "[Omni 音频]".to_string()
                        } else {
                            clean_text
                        };
                        clear_os_input_cancel();
                        active_task = Some(tokio::spawn(async move {
                            hud_c.begin_turn(&display);
                            let res = eng.run_with_audio(&planner_text, &audio_wav).await;
                            sync_outcome_kv_metrics(&hud_c, &res);
                            if !res.reply.is_empty() {
                                println!("{}", format_turn_banner(&res));
                                if res.cancelled {
                                    hud_c.finish_turn("ready", "已停止", "", res.elapsed_ms);
                                } else {
                                    hud_c.finish_turn("ready", "已完成", &res.reply, res.elapsed_ms);
                                    kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                                }
                            } else {
                                hud_c.finish_turn("ready", "KV-Dive 就绪", "", res.elapsed_ms);
                            }
                        }));
                    }
                    VoiceEvent::Transcript { text, asr_ms, reused } => {
                        if voice_test_started.take().is_some() {
                            if let Some(ref v) = voice {
                                v.set_voice_test_mode(false);
                            }
                            let repaired_out = engine.repair_asr_with_screen_context(&text).await;
                            let hints = repaired_out
                                .context_hints
                                .iter()
                                .map(|h| format!("{} → {}", h.spoken_span, h.matched_label))
                                .collect();
                            kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                            println!(
                                "[语音自检 {}ms | {}] 原始={} | 纠偏={}",
                                asr_ms, settings_ctx.voice_backend, text, repaired_out.repaired
                            );
                            hud.set_voice_test(Some(HudVoiceTestState {
                                active: false,
                                status: "done".into(),
                                raw_text: text,
                                repaired_text: repaired_out.repaired,
                                asr_ms,
                                backend: settings_ctx.voice_backend.clone(),
                                hints,
                                error: String::new(),
                            }));
                            continue;
                        }
                        in_speech_ui = false;
                        last_voice_activity = std::time::Instant::now();
                        let repaired_out = engine.repair_asr_with_screen_context(&text).await;
                        let display_text = repaired_out.repaired.clone();
                        let planner_text = repaired_out.planner_text.clone();
                        let mode = TurnTracker::new(0).classify(&display_text).mode;
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if is_busy && mode == TurnMode::Backchannel {
                            engine.set_soft_hold(false);
                            continue;
                        }
                        if repaired_out.changed() {
                            println!(
                                "[听见 asr={}ms{}] {}  [语义校准 -> {} | hints={}]",
                                asr_ms,
                                if reused { " preview-hit" } else { "" },
                                text,
                                display_text,
                                repaired_out.context_hints.len()
                            );
                        } else {
                            println!(
                                "[听见 asr={}ms{}] {}",
                                asr_ms,
                                if reused { " preview-hit" } else { "" },
                                display_text
                            );
                        }
                        if mode == TurnMode::SleepVoice {
                            if is_busy {
                                emergency_release_os_inputs();
                                engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                                let _ = engine.stop_and_reset("voice_sleep").await;
                                if let Some(h) = active_task.take() {
                                    drain_or_abort(h, 150).await;
                                }
                            } else {
                                engine.clear_speech_active();
                            }
                            if let Some(ref v) = voice {
                                if settings_ctx.voice_mode == "session" {
                                    v.set_session_active(false);
                                } else {
                                    v.set_muted(true);
                                }
                            }
                            kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                            settings_ctx.sync_to_hud(&engine, &hud, voice.as_ref());
                            println!("[语音退出] 已进入待命（{}）", settings_ctx.standby_detail());
                            hud_state(&hud, "standby", "已进入待命", &settings_ctx.standby_detail());
                            continue;
                        }
                        if is_busy {
                            engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                            if mode == TurnMode::Cancel {
                                let stop_ms = engine.stop_and_reset("voice_cancel").await;
                                if let Some(h) = active_task.take() {
                                    drain_or_abort(h, 150).await;
                                }
                                println!("[已停止 {}ms]", stop_ms);
                                hud_state(&hud, "ready", "已停止", "等待下一条指令");
                                continue;
                            }
                            let _stop_ms = engine.interrupt("voice_steer").await;
                            if let Some(h) = active_task.take() {
                                drain_or_abort(h, 200).await;
                            }
                        } else {
                            let _ = active_task.take();
                            if mode == TurnMode::Cancel && engine.running_workers_count().await > 0 {
                                let ids = engine.cancel_workers(None).await;
                                println!("[已取消后台任务] {:?}", ids);
                                hud_state(&hud, "ready", "后台已取消", "等待下一条指令");
                                continue;
                            }
                        }
                        let eng = engine.clone();
                        let hud_c = hud.clone();
                        clear_os_input_cancel();
                        active_task = Some(tokio::spawn(async move {
                            hud_c.begin_turn(&display_text);
                            let res = eng.run(&planner_text).await;
                            sync_outcome_kv_metrics(&hud_c, &res);
                            if !res.reply.is_empty() {
                                println!("{}", format_turn_banner(&res));
                                if res.cancelled {
                                    hud_c.finish_turn("ready", "已停止", "", res.elapsed_ms);
                                } else {
                                    hud_c.finish_turn("ready", "已完成", &res.reply, res.elapsed_ms);
                                    kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                                }
                            } else {
                                hud_c.finish_turn("ready", "KV-Dive 就绪", "", res.elapsed_ms);
                            }
                        }));
                    }
                }
            }
        }
    }

    worker_poller.abort();
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    if let Some(ref mon) = media_monitor {
        mon.stop();
    }
    let _ = engine.stop_and_reset_all("mic_exit").await;
    if let Some(ref pb) = omni_playback {
        pb.stop();
    }
    engine.kv().set_audio_sink(None);
    if let Some(ref v) = voice {
        v.close().await;
    }
    hud.close();
    Ok(())
}

pub async fn run_mcp_mode(
    engine: Arc<DesktopEngine>,
    backend: Arc<dyn DesktopBackend>,
    cfg: EngineConfig,
    hud: HudHandle,
    mut sig_rx: mpsc::UnboundedReceiver<HudSignal>,
) -> Result<()> {
    let server = Arc::new(McpServer::new(engine, backend, cfg).with_input_hooks(
        Arc::new(emergency_release_os_inputs),
        Arc::new(clear_os_input_cancel),
    ));

    let srv_sig = server.clone();
    let hud_sig = hud.clone();
    let sig_task = tokio::spawn(async move {
        while let Some(sig) = sig_rx.recv().await {
            match sig {
                HudSignal::Stop => {
                    let _ = srv_sig.pause_external("hotkey_or_double_escape_stop").await;
                    hud_state(&hud_sig, "ready", "MCP 已急停", "已释放按键并暂停操作");
                }
                HudSignal::Takeover => {
                    let _ = srv_sig.pause_external("physical_takeover").await;
                    hud_state(&hud_sig, "takeover", "MCP 已暂停", "检测到物理键鼠接管");
                }
                HudSignal::OpenWorkspace => {
                    let _ = kv_core::planner::worker::open_worker_workspace(None);
                }
                HudSignal::OpenFile(path) => {
                    let _ = kv_core::planner::worker::open_workspace_file(None, &path);
                }
                HudSignal::SubmitPrompt(_)
                | HudSignal::ToggleVoiceSession
                | HudSignal::HudInteracting(_)
                | HudSignal::Mute
                | HudSignal::ToggleSound
                | HudSignal::PttState(_)
                | HudSignal::ToggleAutostart
                | HudSignal::UpdateSettings(_)
                | HudSignal::SaveEndpointProfile { .. }
                | HudSignal::SwitchEndpointProfile { .. }
                | HudSignal::DeleteEndpointProfile { .. }
                | HudSignal::UpdateWorker { .. }
                | HudSignal::ResetWorkerSessions { .. }
                | HudSignal::StartVoiceTest
                | HudSignal::CancelVoiceTest
                | HudSignal::RunRoutine { .. }
                | HudSignal::SaveLastRoutine { .. }
                | HudSignal::UndoSnapshot(_)
                | HudSignal::RefreshPanels
                | HudSignal::ProbeHealth
                | HudSignal::CancelWorkers
                | HudSignal::PowerResume
                | HudSignal::Quit => {}
            }
        }
    });

    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut line = String::new();
        while stdin.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            let _ = line_tx.send(std::mem::take(&mut line));
        }
    });

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    while let Some(line) = line_rx.recv().await {
        if let Some(resp) = server.handle_rpc_line(&line).await {
            writeln!(out, "{}", resp)?;
            out.flush()?;
        }
    }
    sig_task.abort();
    hud.close();
    Ok(())
}

pub async fn wire_worker_completion_sink(engine: &Arc<DesktopEngine>, hud: HudHandle) {
    let eng_weak = Arc::downgrade(engine);
    engine
        .set_worker_completion_sink(Arc::new(move |ev| {
            let secs = ev.outcome.elapsed_ms as f64 / 1000.0;
            let status_tag = if ev.outcome.cancelled {
                "已取消"
            } else if ev.outcome.stalled {
                "已提前止损"
            } else if ev.outcome.timed_out {
                "已超时"
            } else if ev.outcome.ok {
                "已完成"
            } else {
                "执行异常"
            };
            let opened = ev
                .outcome
                .opened_file
                .as_deref()
                .map(|p| format!(" | 已打开 {}", p))
                .unwrap_or_default();
            let first_line = ev
                .outcome
                .summary
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            let preview: String = first_line.chars().take(120).collect();
            println!(
                "[后台{} {} {:.1}s{}] {}",
                status_tag, ev.job_id, secs, opened, preview
            );
            let hud_c = hud.clone();
            let eng_opt = eng_weak.upgrade();
            let label = status_tag.to_string();
            let body = if !preview.is_empty() {
                preview.clone()
            } else if !opened.is_empty() {
                opened.trim().to_string()
            } else {
                format!("{}（{:.1}s）", status_tag, secs)
            };
            let full_summary = ev.outcome.summary.trim();
            let hud_reply = if !full_summary.is_empty() {
                let mut s = full_summary.to_string();
                if !opened.is_empty() {
                    s.push_str(&format!("\n{}", opened.trim()));
                }
                s
            } else {
                body.clone()
            };
            let elapsed_ms = ev.outcome.elapsed_ms;
            let was_cancelled = ev.outcome.cancelled;
            let opened_artifacts: Vec<String> = ev.outcome.opened_file.iter().cloned().collect();
            let ev_mem = ev.clone();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    hud_c.notify_balloon(&label, &body);
                    let busy = match eng_opt {
                        Some(ref e) => {
                            e.record_worker_outcome_in_memory(&ev_mem).await;
                            e.is_busy().await
                        }
                        None => false,
                    };
                    if !busy {
                        hud_c.finish_turn_with_artifacts(
                            "ready",
                            &label,
                            &hud_reply,
                            elapsed_ms,
                            &opened_artifacts,
                        );
                        if !was_cancelled {
                            kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                        }
                    }
                });
            }
        }))
        .await;
}

pub fn worker_terminal_env_override() -> Option<bool> {
    for key in ["DIVE_SHOW_WORKER_TERMINAL", "DIVE_WORKER_TERMINAL"] {
        if let Ok(v) = std::env::var(key) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed != "0" && !trimmed.eq_ignore_ascii_case("false"));
            }
        }
    }
    None
}

fn spawn_worker_hud_poller(
    engine: Arc<DesktopEngine>,
    hud: HudHandle,
    on_worker_finished: Option<mpsc::UnboundedSender<()>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        let mut had_running = false;
        loop {
            tick.tick().await;
            let jobs = engine.worker_jobs().await;
            let running: Vec<_> = jobs.into_iter().filter(|j| j.status == "running").collect();
            if let Some(first) = running.first() {
                had_running = true;
                let yielded = engine.is_worker_proxy_yielding().await;
                hud.set_worker_status(Some(WorkerHudStatus {
                    running_count: running.len(),
                    job_id: first.job_id.clone(),
                    task_preview: first.task_preview.clone(),
                    stage: first.live_stage.clone(),
                    elapsed_sec: first.elapsed_ms / 1000,
                    recent_step: first.recent_steps.last().cloned().unwrap_or_default(),
                    recent_steps: first.recent_steps.clone(),
                    yielded_for_fg: yielded,
                }));
            } else {
                hud.set_worker_status(None);
                if had_running {
                    had_running = false;
                    if let Some(ref tx) = on_worker_finished {
                        let _ = tx.send(());
                    }
                }
            }
        }
    })
}

pub fn make_activity_sink(hud: HudHandle) -> kv_core::types::ActivitySink {
    Arc::new(move |ev: kv_core::types::ActivityEvent| {
        let glyph = match ev.kind {
            kv_core::types::ActivityKind::Action => "▸",
            kv_core::types::ActivityKind::Observe => "·",
            kv_core::types::ActivityKind::Thinking => "…",
            kv_core::types::ActivityKind::Done => "✓",
            kv_core::types::ActivityKind::Info => "•",
        };
        println!(
            "  [{:.1}s] {} {}",
            ev.elapsed_ms as f64 / 1000.0,
            glyph,
            ev.summary
        );
        if ev.summary.starts_with("等待本地确认") {
            kv_audio::play_chime_async(kv_audio::ChimeKind::Alert);
        }
        hud.push_activity(&ev);
    })
}

pub fn make_kv_metrics_sink(hud: HudHandle) -> kv_core::types::KvMetricsSink {
    Arc::new(move |metrics: HudKvMetrics| {
        hud.set_kv_metrics(metrics);
    })
}

fn sync_outcome_kv_metrics(hud: &HudHandle, res: &kv_core::runtime::engine::TurnOutcome) {
    if let Some(pct) = res
        .cached_tokens
        .saturating_mul(100)
        .checked_div(res.prompt_tokens)
    {
        let llm_steps = res
            .profile
            .llm_calls
            .len()
            .max(res.agent_calls.saturating_add(res.compact_calls));
        hud.set_kv_metrics(HudKvMetrics {
            kv_hit_pct: Some(pct.min(100) as u8),
            prompt_tokens: res.prompt_tokens,
            cached_tokens: res.cached_tokens,
            llm_steps,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_exit_commands_match_explicit_exits_without_catching_normal_tasks() {
        for cmd in ["", "   ", "/quit", "/QUIT", "/exit", ":q", ":quit", "quit", "exit", "退出"] {
            assert!(is_chat_exit_command(cmd), "should exit on {:?}", cmd);
        }
        for prompt in ["退出浏览器", "quit Chrome", "你好", "停", "/help"] {
            assert!(!is_chat_exit_command(prompt), "should not exit on {:?}", prompt);
        }
    }

    #[test]
    fn ptt_listening_hud_drives_session_standby_ptt_and_media_paused_only() {
        // Default Session standby -> Right Ctrl hold drives listening HUD
        assert!(should_ptt_drive_listening_hud(VoiceMode::Session, false, false));
        // Ptt mode -> always drives listening HUD
        assert!(should_ptt_drive_listening_hud(VoiceMode::Ptt, false, false));
        assert!(should_ptt_drive_listening_hud(VoiceMode::Ptt, false, true));
        // Active Session / Continuous with speaker playback paused -> PTT override drives HUD
        assert!(should_ptt_drive_listening_hud(VoiceMode::Session, true, true));
        assert!(should_ptt_drive_listening_hud(VoiceMode::Continuous, true, true));
        // Active hands-free Session / Continuous without media pause -> do not clobber HUD
        assert!(!should_ptt_drive_listening_hud(VoiceMode::Session, true, false));
        assert!(!should_ptt_drive_listening_hud(VoiceMode::Continuous, true, false));
    }

    #[test]
    fn apply_prefs_to_config_loads_persisted_thinking_settings() {
        let base = EngineConfig::default();
        let prefs = Preferences {
            thinking_mode: Some("on".into()),
            thinking_effort: Some("high".into()),
            thinking_budget: Some(2048),
            ..Default::default()
        };
        let merged = apply_prefs_to_config(base, &prefs);
        if !env_is_set(&["DIVE_THINK_MODE"]) {
            assert_eq!(merged.thinking_mode, ThinkingMode::On);
        }
        if !env_is_set(&["DIVE_THINK_EFFORT"]) {
            assert_eq!(merged.thinking_effort.as_deref(), Some("high"));
        }
        if !env_is_set(&["DIVE_THINK_BUDGET", "DIVE_ADAPTIVE_THINK_BUDGET"]) {
            assert_eq!(merged.thinking_budget, 2048);
        }
    }

    #[test]
    fn apply_prefs_to_config_applies_persisted_fast_route_mode() {
        if env_is_set(&["DIVE_FAST_MODE", "DIVE_FAST"]) {
            return;
        }
        let base = EngineConfig {
            fast_enabled: true,
            fast_route_mode: FastRouteMode::Slim,
            compact_enabled: true,
            ..Default::default()
        };
        let mut prefs = Preferences {
            fast_route_mode: Some("direct".into()),
            ..Default::default()
        };
        let direct_cfg = apply_prefs_to_config(base.clone(), &prefs);
        assert_eq!(direct_cfg.effective_fast_route_mode(), FastRouteMode::Direct);
        assert!(!direct_cfg.fast_enabled);
        assert!(!direct_cfg.effective_compact_enabled());

        prefs.fast_route_mode = Some("full".into());
        let full_cfg = apply_prefs_to_config(base, &prefs);
        assert_eq!(full_cfg.effective_fast_route_mode(), FastRouteMode::Full);
        assert!(full_cfg.fast_enabled);
        assert!(full_cfg.effective_compact_enabled());
    }
}
