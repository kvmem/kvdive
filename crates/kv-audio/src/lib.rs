pub mod aec;
pub mod asr;
pub mod asr_http;
pub mod capture;
pub mod chime;
pub mod loopback;
pub mod playback;
pub mod system_audio;
pub mod vad;

pub use aec::{
    resolve_audio_guard_policy, AudioGuardInput, AudioGuardMode, EchoSuppressMode,
    ResolvedAudioGuard,
};
pub use asr_http::{decode_wav_to_pcm16_16k, AsrBackendKind, AsrRuntimeConfig, DecodedWav};
pub use chime::{
    init_sound_from_env, is_chime_echo_guard_active, is_sound_enabled, mark_chime_echo_guard,
    play_chime_async, set_sound_enabled, ChimeKind,
};
pub use playback::{start_audio_playback, AudioPlayback};
pub use system_audio::{
    SystemAudioConfig, SystemAudioMonitor, SystemAudioSegment, SystemAudioSnapshot,
};
pub use vad::{
    chatter_guard_enabled_from_env, evaluate_chatter_guard, AdaptivePauseConfig, ChatterDecision,
    ChatterFilterReason, VadConfig,
};

use crate::aec::EchoCanceller;
use crate::asr::AsrServer;
use crate::capture::spawn_mic_capture;
use crate::loopback::{spawn_loopback_capture, LoopbackReference};
use crate::vad::{find_sherpa_lib, SherpaLib, UtteranceDetector, VadOutput};
use anyhow::{anyhow, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Tail window kept open after releasing the push-to-talk key so the speaker's
/// final syllable is not clipped before closing the utterance.
pub const PTT_RELEASE_TAIL_MS: u64 = 140;
/// Minimum captured PTT duration (160 ms at 16 kHz s16le) to treat as intentional speech
/// rather than an accidental tap.
pub const PTT_MIN_AUDIO_BYTES: usize = 160 * 2 * 16;
/// Maximum single PTT recording buffer (~30 s at 16 kHz s16le).
pub const PTT_MAX_AUDIO_BYTES: usize = 16_000 * 2 * 30;
/// Minimum RMS energy for a PTT recording to be forwarded to ASR (drops silent taps).
pub const PTT_MIN_RMS: f32 = 0.004;

static PIPELINE_EPOCH: OnceLock<Instant> = OnceLock::new();

#[inline]
fn now_monotonic_ms() -> u64 {
    PIPELINE_EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis() as u64
        + 1
}

/// Compute normalized RMS amplitude (`0.0..=1.0`) of 16-bit little-endian mono PCM audio.
pub fn pcm_s16le_rms(pcm: &[u8]) -> f32 {
    let n = pcm.len() / 2;
    if n == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for i in 0..n {
        let s = i16::from_le_bytes([pcm[2 * i], pcm[2 * i + 1]]) as f64 / 32768.0;
        sum_sq += s * s;
    }
    (sum_sq / n as f64).sqrt() as f32
}

/// Scale a normalized RMS amplitude (`0.0..=1.0`) into an integer `0..=1000` suitable for
/// lock-free `AtomicU32` real-time HUD metering.
#[inline]
pub fn rms_to_milli(rms: f32) -> u32 {
    if !rms.is_finite() || rms <= 0.0 {
        return 0;
    }
    (rms.clamp(0.0, 1.0) * 1000.0).round() as u32
}

/// Returns `true` if a finalized push-to-talk buffer contains enough non-silent audio for ASR.
pub fn is_valid_ptt_utterance(pcm: &[u8]) -> bool {
    pcm.len() >= PTT_MIN_AUDIO_BYTES && pcm_s16le_rms(pcm) >= PTT_MIN_RMS
}

/// Compute the next `ptt_release_until_ms` value when `set_ptt_active(active)` transitions
/// from `prev_active` -> `active` at monotonic timestamp `now_ms`.
/// Returns `Some(deadline)` to store, or `None` when no update is needed (redundant release).
#[inline]
pub(crate) fn next_ptt_release_deadline(
    prev_active: bool,
    active: bool,
    now_ms: u64,
) -> Option<u64> {
    if active {
        Some(0)
    } else if prev_active {
        Some(now_ms.saturating_add(PTT_RELEASE_TAIL_MS))
    } else {
        None
    }
}

#[inline]
pub(crate) fn is_in_ptt_release_tail(now_ms: u64, release_until_ms: u64) -> bool {
    release_until_ms > 0 && now_ms < release_until_ms
}

/// Decide whether incoming mic frames should be handled by the direct Push-to-Talk capture
/// path (zero idle VAD CPU, 140 ms release tail, RMS silent-tap guard, instant ASR dispatch
/// on release) rather than the hands-free Silero VAD loop.
///
/// Direct PTT capture is active in:
/// - `VoiceMode::Ptt` (unless flushing a prior hands-free utterance),
/// - `VoiceMode::Session` standby (`!session_active` and `!in_speech`), so holding Right Ctrl
///   on startup immediately records & dispatches a turn and returns cleanly to quiet standby,
/// - Hands-free modes (`Session` active / `Continuous`) while `media_paused` is gating VAD and
///   the user holds the PTT key to override playback gating.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn should_use_direct_ptt_capture(
    mode: VoiceMode,
    session_active: bool,
    media_paused: bool,
    in_speech: bool,
    ptt_recording: bool,
    ptt_active: bool,
    in_ptt_tail: bool,
) -> bool {
    if ptt_recording {
        return true;
    }
    if in_speech {
        return false;
    }
    if mode == VoiceMode::Ptt || (mode == VoiceMode::Session && !session_active) {
        return true;
    }
    media_paused && (ptt_active || in_ptt_tail)
}

#[derive(Debug, Default)]
pub(crate) struct PttCaptureBuffer {
    recording: bool,
    buf: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PttStep {
    Idle,
    Recording,
    DropEmpty,
    ReadyToTranscribe(Vec<u8>),
}

impl PttCaptureBuffer {
    pub(crate) fn is_recording(&self) -> bool {
        self.recording
    }

    pub(crate) fn push_frame(
        &mut self,
        chunk: &[u8],
        muted: bool,
        ptt_active: bool,
        in_ptt_tail: bool,
    ) -> PttStep {
        if muted {
            if self.recording {
                self.recording = false;
                self.buf.clear();
                return PttStep::DropEmpty;
            }
            return PttStep::Idle;
        }
        if ptt_active || in_ptt_tail {
            if !self.recording {
                self.recording = true;
                self.buf.clear();
            }
            let remaining = PTT_MAX_AUDIO_BYTES.saturating_sub(self.buf.len());
            if remaining > 0 {
                let take = chunk.len().min(remaining);
                self.buf.extend_from_slice(&chunk[..take]);
            }
            return PttStep::Recording;
        }
        if self.recording {
            self.recording = false;
            let pcm = std::mem::take(&mut self.buf);
            if is_valid_ptt_utterance(&pcm) {
                return PttStep::ReadyToTranscribe(pcm);
            }
            return PttStep::DropEmpty;
        }
        PttStep::Idle
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceMode {
    /// Start in standby; tap hotkey (or HUD mic) once to enter hands-free multi-turn session;
    /// exit by voice command, hotkey tap, or idle timeout.
    Session,
    /// Hold hotkey (Alt+V) to talk; release to finish utterance.
    Ptt,
    /// Always-on continuous listening from startup (protected by loopback AEC).
    Continuous,
}

impl VoiceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Ptt => "ptt",
            Self::Continuous => "continuous",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ptt" | "push_to_talk" | "hold" => Self::Ptt,
            "continuous" | "always" | "always_on" => Self::Continuous,
            _ => Self::Session,
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Session => 0,
            Self::Ptt => 1,
            Self::Continuous => 2,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Ptt,
            2 => Self::Continuous,
            _ => Self::Session,
        }
    }
}

#[derive(Debug, Clone)]
pub enum VoiceEvent {
    MicReady(String),
    SpeechStart,
    AudioLevel(f32),
    PreviewText(String),
    Transcribing,
    Transcript {
        text: String,
        asr_ms: u64,
        reused: bool,
    },
    /// Final VAD segment with its WAV payload preserved for a unified Omni
    /// model. `text` is populated when an optional local ASR backend is also
    /// available, but the audio remains the authoritative input.
    TranscriptAudio {
        text: String,
        audio_wav: Vec<u8>,
        asr_ms: u64,
        reused: bool,
    },
    SpeechEmpty,
    Error(String),
}

pub struct VoicePipeline {
    audio_dir: PathBuf,
    shared_lib: Option<Arc<SherpaLib>>,
    vad_backend_name: &'static str,
    muted: Arc<AtomicBool>,
    voice_mode: Arc<AtomicU8>,
    session_active: Arc<AtomicBool>,
    ptt_active: Arc<AtomicBool>,
    ptt_release_until_ms: Arc<AtomicU64>,
    echo_mode: Arc<AtomicU8>,
    aec_bypassed: Arc<AtomicBool>,
    media_paused: Arc<AtomicBool>,
    hud_paused: Arc<AtomicBool>,
    voice_test_mode: Arc<AtomicBool>,
    chatter_guard_enabled: Arc<AtomicBool>,
    mic_level_rms: Arc<AtomicU32>,
    prompt_bias: Arc<std::sync::RwLock<Option<String>>>,
    loopback_ref: LoopbackReference,
    cancel: CancellationToken,
    mic_cancel: std::sync::Mutex<CancellationToken>,
    loopback_cancel: std::sync::Mutex<Option<CancellationToken>>,
    device_key: std::sync::Mutex<Option<String>>,
    pcm_tx: mpsc::Sender<Vec<u8>>,
    ev_tx: mpsc::UnboundedSender<VoiceEvent>,
    asr: Arc<tokio::sync::RwLock<Option<Arc<AsrServer>>>>,
    asr_backend_name: Arc<std::sync::Mutex<&'static str>>,
}

#[allow(clippy::too_many_arguments)]
fn should_gate_vad_to_silence(
    in_speech: bool,
    echo_guard_active: bool,
    media_paused: bool,
    hud_paused: bool,
    mode: VoiceMode,
    session_active: bool,
    ptt_active: bool,
    in_ptt_release_tail: bool,
) -> bool {
    if hud_paused {
        return true;
    }
    if ptt_active || in_ptt_release_tail {
        return false;
    }
    match mode {
        VoiceMode::Session => {
            if !session_active || media_paused {
                // Standby or speaker media peak guard: feed silence to prevent wakes while idle
                // AND cleanly flush any open utterance when pausing or exiting a voice session.
                return true;
            }
            !in_speech && echo_guard_active
        }
        VoiceMode::Ptt => true,
        VoiceMode::Continuous => {
            if media_paused {
                return true;
            }
            !in_speech && echo_guard_active
        }
    }
}

fn should_drop_media_gated_segment(
    media_paused: bool,
    mode: VoiceMode,
    utterance_used_ptt: bool,
) -> bool {
    media_paused && mode != VoiceMode::Ptt && !utterance_used_ptt
}

fn is_silent_tail_extension(cand: &[u8], full: &[u8]) -> bool {
    if full.len() < cand.len() || &full[..cand.len()] != cand {
        return false;
    }
    let tail = &full[cand.len()..];
    if tail.len() < 2 {
        return true;
    }
    let n = tail.len() / 2;
    let mut sum_sq = 0.0f64;
    for i in 0..n {
        let s = i16::from_le_bytes([tail[2 * i], tail[2 * i + 1]]) as f64 / 32768.0;
        sum_sq += s * s;
    }
    (sum_sq / n as f64).sqrt() < 0.015
}

impl VoicePipeline {
    pub async fn start(
        audio_dir: PathBuf,
        device_key: Option<String>,
        ev_tx: mpsc::UnboundedSender<VoiceEvent>,
    ) -> Result<Self> {
        Self::start_with_echo_and_options(
            audio_dir,
            device_key,
            EchoSuppressMode::from_env(),
            false,
            ev_tx,
            false,
        )
        .await
    }

    /// Start the microphone/VAD pipeline with optional direct audio delivery.
    /// When `direct_audio` is true, local ASR assets are optional and final WAV
    /// segments are emitted for the remote Omni model.
    pub async fn start_with_options(
        audio_dir: PathBuf,
        device_key: Option<String>,
        ev_tx: mpsc::UnboundedSender<VoiceEvent>,
        direct_audio: bool,
    ) -> Result<Self> {
        Self::start_with_echo_and_options(
            audio_dir,
            device_key,
            EchoSuppressMode::from_env(),
            false,
            ev_tx,
            direct_audio,
        )
        .await
    }

    /// Start the voice pipeline with an explicit initial `EchoSuppressMode` and optional
    /// headphone/headset AEC bypass. When `init_aec_bypass` is `true` or `init_echo` is
    /// `EchoSuppressMode::Off`, OS loopback capture is not spawned at startup (zero overhead).
    pub async fn start_with_echo_config(
        audio_dir: PathBuf,
        device_key: Option<String>,
        init_echo: EchoSuppressMode,
        init_aec_bypass: bool,
        ev_tx: mpsc::UnboundedSender<VoiceEvent>,
    ) -> Result<Self> {
        Self::start_with_echo_and_options(
            audio_dir,
            device_key,
            init_echo,
            init_aec_bypass,
            ev_tx,
            false,
        )
        .await
    }

    /// Full startup entry combining initial echo/AEC policy with optional Omni direct audio.
    pub async fn start_with_echo_and_options(
        audio_dir: PathBuf,
        device_key: Option<String>,
        init_echo: EchoSuppressMode,
        init_aec_bypass: bool,
        ev_tx: mpsc::UnboundedSender<VoiceEvent>,
        direct_audio: bool,
    ) -> Result<Self> {
        Self::start_with_asr_config(
            audio_dir,
            device_key,
            init_echo,
            init_aec_bypass,
            ev_tx,
            direct_audio,
            AsrRuntimeConfig::default(),
        )
        .await
    }

    /// Full startup entry combining initial echo/AEC policy, optional Omni direct audio,
    /// and persisted runtime ASR backend/language/hotwords configuration.
    pub async fn start_with_asr_config(
        audio_dir: PathBuf,
        device_key: Option<String>,
        init_echo: EchoSuppressMode,
        init_aec_bypass: bool,
        ev_tx: mpsc::UnboundedSender<VoiceEvent>,
        direct_audio: bool,
        asr_cfg: AsrRuntimeConfig,
    ) -> Result<Self> {
        let requested_kind = asr_cfg.backend.unwrap_or_else(AsrBackendKind::from_env);
        let allow_energy_fallback = direct_audio
            || matches!(
                requested_kind,
                AsrBackendKind::OpenAiAudio | AsrBackendKind::OmniChat
            );
        let vad_cfg = VadConfig::from_env();
        let (sherpa_lib, mut detector, vad_backend_name): (
            Option<Arc<SherpaLib>>,
            UtteranceDetector,
            &'static str,
        ) = match find_sherpa_lib(&audio_dir).and_then(|p| SherpaLib::load(&p).ok()) {
            Some(lib) => {
                match UtteranceDetector::from_sherpa_lib_with_config(
                    lib.clone(),
                    &audio_dir,
                    vad_cfg,
                ) {
                    Ok(det) => (Some(lib), det, "silero"),
                    Err(_) if allow_energy_fallback => {
                        tracing::info!(
                            "silero_vad.onnx absent; using pure-Rust adaptive energy VAD for {:?}",
                            requested_kind
                        );
                        (
                            Some(lib),
                            UtteranceDetector::energy_fallback_with_config(vad_cfg),
                            "energy_fallback",
                        )
                    }
                    Err(e) => return Err(e),
                }
            }
            None if allow_energy_fallback => {
                tracing::info!(
                    "sherpa-onnx absent under {}; using pure-Rust adaptive energy VAD for {:?}",
                    audio_dir.display(),
                    requested_kind
                );
                (
                    None,
                    UtteranceDetector::energy_fallback_with_config(vad_cfg),
                    "energy_fallback",
                )
            }
            None => {
                return Err(anyhow!(
                    "sherpa-onnx C-API shared library not found under {}",
                    audio_dir.display()
                ));
            }
        };
        let asr_candidate = Arc::new(AsrServer::from_audio_dir_with_config(
            audio_dir.clone(),
            sherpa_lib.clone(),
            &asr_cfg,
            true,
        ));
        let asr_init = match asr_candidate.ensure_started(false).await {
            Ok(_) => Some(asr_candidate),
            Err(e) if direct_audio => {
                tracing::info!("direct Omni audio enabled without local ASR: {}", e);
                None
            }
            Err(e) => return Err(e),
        };
        let initial_backend_name = asr_init
            .as_ref()
            .map(|a| a.backend_name())
            .unwrap_or("Qwen-Omni direct audio");
        let asr = Arc::new(tokio::sync::RwLock::new(asr_init));
        let asr_backend_name = Arc::new(std::sync::Mutex::new(initial_backend_name));
        let initial_prompt_bias = asr_cfg
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let muted = Arc::new(AtomicBool::new(false));
        let voice_mode = Arc::new(AtomicU8::new(VoiceMode::Session.to_u8()));
        let session_active = Arc::new(AtomicBool::new(false));
        let ptt_active = Arc::new(AtomicBool::new(false));
        let ptt_release_until_ms = Arc::new(AtomicU64::new(0));
        let echo_mode = Arc::new(AtomicU8::new(init_echo.to_u8()));
        let aec_bypassed = Arc::new(AtomicBool::new(init_aec_bypass));
        let media_paused = Arc::new(AtomicBool::new(false));
        let hud_paused = Arc::new(AtomicBool::new(false));
        let voice_test_mode = Arc::new(AtomicBool::new(false));
        let chatter_guard_enabled = Arc::new(AtomicBool::new(chatter_guard_enabled_from_env()));
        let mic_level_rms = Arc::new(AtomicU32::new(0));
        let prompt_bias = Arc::new(std::sync::RwLock::new(initial_prompt_bias));
        let loopback_ref = LoopbackReference::new();
        let cancel = CancellationToken::new();

        let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<u8>>(32);
        let mic_cancel_tok = cancel.child_token();
        let ev_mic = ev_tx.clone();
        let _mic_thread = spawn_mic_capture(
            device_key.clone(),
            muted.clone(),
            pcm_tx.clone(),
            mic_cancel_tok.clone(),
            Arc::new(move |name| {
                let _ = ev_mic.send(VoiceEvent::MicReady(name));
            }),
        );

        let init_loopback_tok = if !init_aec_bypass && init_echo != EchoSuppressMode::Off {
            let tok = cancel.child_token();
            let _ = spawn_loopback_capture(loopback_ref.clone(), tok.clone());
            Some(tok)
        } else {
            None
        };

        let asr_bg = asr.clone();
        let prompt_bias_bg = prompt_bias.clone();
        let cancel_bg = cancel.clone();
        let ev_tx_bg = ev_tx.clone();
        let muted_bg = muted.clone();
        let voice_mode_bg = voice_mode.clone();
        let session_active_bg = session_active.clone();
        let ptt_active_bg = ptt_active.clone();
        let ptt_release_bg = ptt_release_until_ms.clone();
        let echo_mode_bg = echo_mode.clone();
        let aec_bypassed_bg = aec_bypassed.clone();
        let media_paused_bg = media_paused.clone();
        let hud_paused_bg = hud_paused.clone();
        let voice_test_bg = voice_test_mode.clone();
        let chatter_guard_bg = chatter_guard_enabled.clone();
        let mic_level_rms_bg = mic_level_rms.clone();
        let loopback_ref_bg = loopback_ref.clone();
        let shared_preview_text: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        tokio::spawn(async move {
            let ev_tx = ev_tx_bg;
            let mut active_preview_cancel: Option<CancellationToken> = None;
            let mut cached_preview: Option<(
                Vec<u8>,
                tokio::task::JoinHandle<Result<asr::AsrResult>>,
            )> = None;
            let mut in_speech = false;
            let mut utterance_used_ptt = false;
            let mut ptt_capture = PttCaptureBuffer::default();
            let mut aec = EchoCanceller::new(if init_aec_bypass {
                EchoSuppressMode::Off
            } else {
                init_echo
            });
            let mut last_level_emit = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(200))
                .unwrap_or_else(std::time::Instant::now);
            let mut was_hud_paused = false;

            loop {
                let chunk = tokio::select! {
                    _ = cancel_bg.cancelled() => break,
                    c = pcm_rx.recv() => match c {
                        Some(b) => b,
                        None => break,
                    }
                };
                // Always drain the loopback ring in lockstep so latency stays bounded.
                let ref_samples = loopback_ref_bg.drain_frame(chunk.len() / 2);

                let now_ms = now_monotonic_ms();
                let mode = VoiceMode::from_u8(voice_mode_bg.load(Ordering::Relaxed));
                let sess_on = session_active_bg.load(Ordering::Relaxed);
                let is_muted = muted_bg.load(Ordering::Relaxed);
                let ptt_on = ptt_active_bg.load(Ordering::Relaxed);
                let in_ptt_tail =
                    is_in_ptt_release_tail(now_ms, ptt_release_bg.load(Ordering::Relaxed));
                let is_media_paused = media_paused_bg.load(Ordering::Relaxed);
                let is_hud_paused = hud_paused_bg.load(Ordering::Relaxed);
                let is_voice_test = voice_test_bg.load(Ordering::Relaxed);

                // Forward latest streaming preview transcript into UtteranceDetector so adaptive
                // pause extension can detect clause continuations and urgent stop keywords.
                if let Ok(g) = shared_preview_text.lock() {
                    if let Some(ref txt) = *g {
                        detector.set_last_preview_text(Some(txt.clone()));
                    }
                }

                if is_hud_paused && !is_voice_test {
                    mic_level_rms_bg.store(0, Ordering::Relaxed);
                    let entered_hud_pause = !was_hud_paused;
                    was_hud_paused = true;
                    // Soft-pause voice capture while user interacts with the HUD (Settings /
                    // Spotlight / Composer): reset any active speech or PTT capture and feed
                    // silence into VAD while keeping loopback drained in lockstep, WITHOUT
                    // mutating VoiceMode, session_active, or muted.
                    if ptt_capture.is_recording() {
                        let _ = ptt_capture.push_frame(&chunk, true, false, false);
                        let _ = ev_tx.send(VoiceEvent::AudioLevel(0.0));
                        let _ = ev_tx.send(VoiceEvent::SpeechEmpty);
                    }
                    if in_speech || active_preview_cancel.is_some() || cached_preview.is_some() {
                        in_speech = false;
                        utterance_used_ptt = false;
                        if let Some(tok) = active_preview_cancel.take() {
                            tok.cancel();
                        }
                        cached_preview = None;
                        if let Ok(mut g) = shared_preview_text.lock() {
                            *g = None;
                        }
                        detector.flush_silence_reset();
                        let _ = ev_tx.send(VoiceEvent::AudioLevel(0.0));
                        let _ = ev_tx.send(VoiceEvent::SpeechEmpty);
                    } else if entered_hud_pause {
                        // Also flush pre-SpeechStart rolling frames on the rising edge so brief
                        // HUD opens cannot leak partial ambient audio into the next utterance.
                        detector.flush_silence_reset();
                    }
                    let silence = vec![0u8; chunk.len()];
                    let _ = detector.feed(&silence);
                    // Keep lightweight throttled mic-level metering live while Settings / HUD
                    // is open (when unmuted) so users can test their microphone immediately.
                    if !is_muted
                        && last_level_emit.elapsed() >= std::time::Duration::from_millis(100)
                    {
                        let rms = aec::pcm_i16_rms(&chunk);
                        let level = ((rms * 6.5).sqrt()).clamp(0.0, 1.0);
                        let _ = ev_tx.send(VoiceEvent::AudioLevel(level));
                        last_level_emit = std::time::Instant::now();
                    }
                    continue;
                }
                was_hud_paused = false;

                if !is_voice_test
                    && should_use_direct_ptt_capture(
                        mode,
                        sess_on,
                        is_media_paused,
                        in_speech,
                        ptt_capture.is_recording(),
                        ptt_on,
                        in_ptt_tail,
                    )
                {
                    if is_muted || (!ptt_on && !in_ptt_tail && !ptt_capture.is_recording()) {
                        mic_level_rms_bg.store(0, Ordering::Relaxed);
                    } else {
                        mic_level_rms_bg.store(rms_to_milli(pcm_s16le_rms(&chunk)), Ordering::Relaxed);
                    }
                    match ptt_capture.push_frame(&chunk, is_muted, ptt_on, in_ptt_tail) {
                        PttStep::Idle => {}
                        PttStep::Recording => {
                            if last_level_emit.elapsed() >= std::time::Duration::from_millis(60) {
                                let rms = pcm_s16le_rms(&chunk);
                                let level = ((rms * 6.5).sqrt()).clamp(0.0, 1.0);
                                let _ = ev_tx.send(VoiceEvent::AudioLevel(level));
                                last_level_emit = std::time::Instant::now();
                            }
                        }
                        PttStep::DropEmpty => {
                            mic_level_rms_bg.store(0, Ordering::Relaxed);
                            let _ = ev_tx.send(VoiceEvent::AudioLevel(0.0));
                            let _ = ev_tx.send(VoiceEvent::SpeechEmpty);
                        }
                        PttStep::ReadyToTranscribe(pcm) => {
                            mic_level_rms_bg.store(0, Ordering::Relaxed);
                            let _ = ev_tx.send(VoiceEvent::AudioLevel(0.0));
                            let _ = ev_tx.send(VoiceEvent::Transcribing);
                            let cur_asr = asr_bg.read().await.clone();
                            let cur_bias = prompt_bias_bg.read().ok().and_then(|g| g.clone());
                            let res = if let Some(asr_c) = cur_asr {
                                asr_c
                                    .transcribe_with_prompt(
                                        &pcm,
                                        false,
                                        cur_bias.as_deref(),
                                        cancel_bg.clone(),
                                    )
                                    .await
                            } else {
                                Err(anyhow!("local ASR unavailable"))
                            };
                            match (direct_audio, res) {
                                (true, Ok(r)) => {
                                    let wav = asr::encode_wav_pcm16_16k(&pcm);
                                    let _ = ev_tx.send(VoiceEvent::TranscriptAudio {
                                        text: r.text,
                                        audio_wav: wav,
                                        asr_ms: r.ms,
                                        reused: false,
                                    });
                                }
                                (true, Err(_)) => {
                                    let wav = asr::encode_wav_pcm16_16k(&pcm);
                                    let _ = ev_tx.send(VoiceEvent::TranscriptAudio {
                                        text: String::new(),
                                        audio_wav: wav,
                                        asr_ms: 0,
                                        reused: false,
                                    });
                                }
                                (false, Ok(r)) if !r.text.is_empty() => {
                                    let _ = ev_tx.send(VoiceEvent::Transcript {
                                        text: r.text,
                                        asr_ms: r.ms,
                                        reused: false,
                                    });
                                }
                                (false, Ok(_)) => {
                                    let _ = ev_tx.send(VoiceEvent::SpeechEmpty);
                                }
                                (false, Err(e)) => {
                                    let _ = ev_tx.send(VoiceEvent::Error(e.to_string()));
                                }
                            }
                        }
                    }
                    continue;
                }

                if (ptt_on || in_ptt_tail) && in_speech {
                    utterance_used_ptt = true;
                }

                let gate_silence = if is_voice_test {
                    is_muted
                } else {
                    should_gate_vad_to_silence(
                        in_speech,
                        chime::is_chime_echo_guard_active(),
                        is_media_paused,
                        is_hud_paused,
                        mode,
                        sess_on,
                        ptt_on,
                        in_ptt_tail,
                    )
                };

                let processed_buf: Vec<u8>;
                let vad_slice: &[u8] = if gate_silence {
                    processed_buf = vec![0u8; chunk.len()];
                    &processed_buf
                } else {
                    let cur_echo = if aec_bypassed_bg.load(Ordering::Relaxed) {
                        EchoSuppressMode::Off
                    } else {
                        EchoSuppressMode::from_u8(echo_mode_bg.load(Ordering::Relaxed))
                    };
                    aec.set_mode(cur_echo);
                    if cur_echo != EchoSuppressMode::Off && loopback_ref_bg.is_active() {
                        let (cleaned, _stats) = aec.process_pcm_i16(&chunk, &ref_samples);
                        processed_buf = cleaned;
                        &processed_buf
                    } else {
                        &chunk
                    }
                };

                let frame_rms = if is_muted || gate_silence {
                    0.0
                } else {
                    aec::pcm_i16_rms(vad_slice)
                };
                mic_level_rms_bg.store(rms_to_milli(frame_rms), Ordering::Relaxed);

                if in_speech && last_level_emit.elapsed() >= std::time::Duration::from_millis(60) {
                    // Map speech RMS (~0.005..0.18) smoothly onto 0.0..1.0
                    let level = ((frame_rms * 6.5).sqrt()).clamp(0.0, 1.0);
                    let _ = ev_tx.send(VoiceEvent::AudioLevel(level));
                    last_level_emit = std::time::Instant::now();
                } else if !in_speech
                    && !is_muted
                    && last_level_emit.elapsed() >= std::time::Duration::from_millis(100)
                {
                    let rms = aec::pcm_i16_rms(&chunk);
                    let level = ((rms * 6.5).sqrt()).clamp(0.0, 1.0);
                    let _ = ev_tx.send(VoiceEvent::AudioLevel(level));
                    last_level_emit = std::time::Instant::now();
                }

                for out in detector.feed(vad_slice) {
                    let cur_media_paused = media_paused_bg.load(Ordering::Relaxed);
                    let cur_voice_test = voice_test_bg.load(Ordering::Relaxed);
                    match out {
                        VadOutput::SpeechStart => {
                            let ptt_here = ptt_on || in_ptt_tail;
                            if !cur_voice_test
                                && should_drop_media_gated_segment(cur_media_paused, mode, ptt_here)
                            {
                                in_speech = false;
                                utterance_used_ptt = false;
                                continue;
                            }
                            in_speech = true;
                            utterance_used_ptt = ptt_here;
                            if let Some(tok) = active_preview_cancel.take() {
                                tok.cancel();
                            }
                            cached_preview = None;
                            if let Ok(mut g) = shared_preview_text.lock() {
                                *g = None;
                            }
                            let _ = ev_tx.send(VoiceEvent::SpeechStart);
                        }
                        VadOutput::Rolling(pcm) => {
                            if !cur_voice_test
                                && should_drop_media_gated_segment(
                                    cur_media_paused,
                                    mode,
                                    utterance_used_ptt || ptt_on || in_ptt_tail,
                                )
                            {
                                continue;
                            }
                            if cached_preview.is_none() && active_preview_cancel.is_none() {
                                let tok = CancellationToken::new();
                                active_preview_cancel = Some(tok.clone());
                                let cur_asr = asr_bg.read().await.clone();
                                let cur_bias = prompt_bias_bg.read().ok().and_then(|g| g.clone());
                                if let Some(asr_c) = cur_asr {
                                    let tx_c = ev_tx.clone();
                                    let prev_slot = shared_preview_text.clone();
                                    tokio::spawn(async move {
                                        if let Ok(r) = asr_c
                                            .transcribe_with_prompt(
                                                &pcm,
                                                true,
                                                cur_bias.as_deref(),
                                                tok,
                                            )
                                            .await
                                        {
                                            if !r.text.is_empty() {
                                                if let Ok(mut g) = prev_slot.lock() {
                                                    *g = Some(r.text.clone());
                                                }
                                                let _ = tx_c.send(VoiceEvent::PreviewText(r.text));
                                            }
                                        }
                                    });
                                }
                            }
                        }
                        VadOutput::Candidate(pcm) => {
                            if !cur_voice_test
                                && should_drop_media_gated_segment(
                                    cur_media_paused,
                                    mode,
                                    utterance_used_ptt || ptt_on || in_ptt_tail,
                                )
                            {
                                continue;
                            }
                            if let Some(tok) = active_preview_cancel.take() {
                                tok.cancel();
                            }
                            let cur_asr = asr_bg.read().await.clone();
                            let cur_bias = prompt_bias_bg.read().ok().and_then(|g| g.clone());
                            if let Some(asr_c) = cur_asr {
                                let tok = CancellationToken::new();
                                active_preview_cancel = Some(tok.clone());
                                let pcm_clone = pcm.clone();
                                let tx_c = ev_tx.clone();
                                let prev_slot = shared_preview_text.clone();
                                let handle = tokio::spawn(async move {
                                    let r = asr_c
                                        .transcribe_with_prompt(
                                            &pcm_clone,
                                            true,
                                            cur_bias.as_deref(),
                                            tok,
                                        )
                                        .await;
                                    if let Ok(ref ok) = r {
                                        if !ok.text.is_empty() {
                                            if let Ok(mut g) = prev_slot.lock() {
                                                *g = Some(ok.text.clone());
                                            }
                                            let _ = tx_c.send(VoiceEvent::PreviewText(ok.text.clone()));
                                        }
                                    }
                                    r
                                });
                                cached_preview = Some((pcm, handle));
                            }
                        }
                        VadOutput::Final(pcm) => {
                            let used_ptt = utterance_used_ptt || ptt_on || in_ptt_tail;
                            in_speech = false;
                            utterance_used_ptt = false;
                            if let Ok(mut g) = shared_preview_text.lock() {
                                *g = None;
                            }
                            let _ = ev_tx.send(VoiceEvent::AudioLevel(0.0));
                            if !cur_voice_test
                                && should_drop_media_gated_segment(cur_media_paused, mode, used_ptt)
                            {
                                if let Some(tok) = active_preview_cancel.take() {
                                    tok.cancel();
                                }
                                cached_preview = None;
                                let _ = ev_tx.send(VoiceEvent::SpeechEmpty);
                                continue;
                            }
                            let _ = ev_tx.send(VoiceEvent::Transcribing);
                            let mut reused = false;
                            let cur_asr = asr_bg.read().await.clone();
                            let cur_bias = prompt_bias_bg.read().ok().and_then(|g| g.clone());
                            let res = if let Some(asr_c) = cur_asr {
                                if !cur_voice_test && !asr_c.is_remote() {
                                    if let Some((cand_pcm, handle)) = cached_preview.take() {
                                        if is_silent_tail_extension(&cand_pcm, &pcm) {
                                            reused = true;
                                            match handle.await {
                                                Ok(Ok(r)) => Ok(r),
                                                _ => {
                                                    reused = false;
                                                    asr_c
                                                        .transcribe_with_prompt(
                                                            &pcm,
                                                            false,
                                                            cur_bias.as_deref(),
                                                            cancel_bg.clone(),
                                                        )
                                                        .await
                                                }
                                            }
                                        } else {
                                            if let Some(tok) = active_preview_cancel.take() {
                                                tok.cancel();
                                            }
                                            asr_c
                                                .transcribe_with_prompt(
                                                    &pcm,
                                                    false,
                                                    cur_bias.as_deref(),
                                                    cancel_bg.clone(),
                                                )
                                                .await
                                        }
                                    } else {
                                        if let Some(tok) = active_preview_cancel.take() {
                                            tok.cancel();
                                        }
                                        asr_c
                                            .transcribe_with_prompt(
                                                &pcm,
                                                false,
                                                cur_bias.as_deref(),
                                                cancel_bg.clone(),
                                            )
                                            .await
                                    }
                                } else {
                                    cached_preview = None;
                                    if let Some(tok) = active_preview_cancel.take() {
                                        tok.cancel();
                                    }
                                    asr_c
                                        .transcribe_with_prompt(
                                            &pcm,
                                            false,
                                            cur_bias.as_deref(),
                                            cancel_bg.clone(),
                                        )
                                        .await
                                }
                            } else {
                                Err(anyhow!("local ASR unavailable"))
                            };
                            active_preview_cancel = None;

                            // Hands-free non-command / filler / ambient chatter guard
                            // (never suppresses deliberate PTT recordings, voice-test utterances,
                            // or protected short control words).
                            let guard_handsfree = !cur_voice_test
                                && chatter_guard_bg.load(Ordering::Relaxed)
                                && mode != VoiceMode::Ptt
                                && !used_ptt;
                            if guard_handsfree {
                                if let Ok(ref r) = res {
                                    let seg_rms = pcm_s16le_rms(&pcm);
                                    if let ChatterDecision::Filter(reason) =
                                        evaluate_chatter_guard(&r.text, r.audio_ms, seg_rms)
                                    {
                                        tracing::info!(
                                            "chatter guard dropped hands-free utterance ({}): {:?} (audio_ms={}, rms={:.4})",
                                            reason.as_str(),
                                            r.text,
                                            r.audio_ms,
                                            seg_rms
                                        );
                                        let _ = ev_tx.send(VoiceEvent::SpeechEmpty);
                                        continue;
                                    }
                                }
                            }

                            match (direct_audio, res) {
                                (true, Ok(r)) => {
                                    let wav = asr::encode_wav_pcm16_16k(&pcm);
                                    let _ = ev_tx.send(VoiceEvent::TranscriptAudio {
                                        text: r.text,
                                        audio_wav: wav,
                                        asr_ms: r.ms,
                                        reused,
                                    });
                                }
                                (true, Err(_)) => {
                                    let wav = asr::encode_wav_pcm16_16k(&pcm);
                                    let _ = ev_tx.send(VoiceEvent::TranscriptAudio {
                                        text: String::new(),
                                        audio_wav: wav,
                                        asr_ms: 0,
                                        reused: false,
                                    });
                                }
                                (false, Ok(r)) if !r.text.is_empty() => {
                                    let _ = ev_tx.send(VoiceEvent::Transcript {
                                        text: r.text,
                                        asr_ms: r.ms,
                                        reused,
                                    });
                                }
                                (false, Ok(_)) => {
                                    let _ = ev_tx.send(VoiceEvent::SpeechEmpty);
                                }
                                (false, Err(e)) => {
                                    let _ = ev_tx.send(VoiceEvent::Error(e.to_string()));
                                }
                            }
                        }
                    }
                }
            }
            mic_level_rms_bg.store(0, Ordering::Relaxed);
        });

        Ok(Self {
            audio_dir,
            shared_lib: sherpa_lib,
            vad_backend_name,
            muted,
            voice_mode,
            session_active,
            ptt_active,
            ptt_release_until_ms,
            echo_mode,
            aec_bypassed,
            media_paused,
            hud_paused,
            voice_test_mode,
            chatter_guard_enabled,
            mic_level_rms,
            prompt_bias,
            loopback_ref,
            cancel,
            mic_cancel: std::sync::Mutex::new(mic_cancel_tok),
            loopback_cancel: std::sync::Mutex::new(init_loopback_tok),
            device_key: std::sync::Mutex::new(device_key),
            pcm_tx,
            ev_tx,
            asr,
            asr_backend_name,
        })
    }

    fn should_run_loopback(&self) -> bool {
        !self.cancel.is_cancelled()
            && !self.aec_bypassed.load(Ordering::Relaxed)
            && self.echo_suppress_mode() != EchoSuppressMode::Off
    }

    fn sync_loopback_capture(&self) {
        let want = self.should_run_loopback();
        if let Ok(mut guard) = self.loopback_cancel.lock() {
            if want {
                if guard.is_none() {
                    let tok = self.cancel.child_token();
                    let _ = spawn_loopback_capture(self.loopback_ref.clone(), tok.clone());
                    *guard = Some(tok);
                }
            } else if let Some(tok) = guard.take() {
                tok.cancel();
            }
        }
    }

    /// Re-bind microphone and speaker-loopback streams cleanly (e.g., after OS sleep/hibernate
    /// wake or after switching microphone devices in Settings) without reloading VAD/ASR.
    pub fn restart_capture(&self) {
        if self.cancel.is_cancelled() {
            return;
        }
        let next_tok = self.cancel.child_token();
        if let Ok(mut guard) = self.mic_cancel.lock() {
            guard.cancel();
            *guard = next_tok.clone();
        }
        let dev = self.device_key.lock().ok().and_then(|g| g.clone());
        let ev_mic = self.ev_tx.clone();
        let _ = spawn_mic_capture(
            dev,
            self.muted.clone(),
            self.pcm_tx.clone(),
            next_tok,
            Arc::new(move |name| {
                let _ = ev_mic.send(VoiceEvent::MicReady(name));
            }),
        );

        let want_lb = self.should_run_loopback();
        if let Ok(mut guard) = self.loopback_cancel.lock() {
            if let Some(prev) = guard.take() {
                prev.cancel();
            }
            if want_lb {
                let next_lb_tok = self.cancel.child_token();
                let _ = spawn_loopback_capture(self.loopback_ref.clone(), next_lb_tok.clone());
                *guard = Some(next_lb_tok);
            }
        }
    }

    /// Hot-swap the active microphone input device without reloading local VAD/ASR models.
    pub fn set_input_device(&self, device_key: Option<String>) {
        let cleaned = device_key
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Ok(mut g) = self.device_key.lock() {
            *g = cleaned;
        }
        self.restart_capture();
    }

    pub fn input_device(&self) -> Option<String> {
        self.device_key.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_voice_mode(&self, mode: VoiceMode) {
        self.voice_mode.store(mode.to_u8(), Ordering::SeqCst);
        if mode == VoiceMode::Continuous {
            self.ptt_active.store(false, Ordering::SeqCst);
            self.ptt_release_until_ms.store(0, Ordering::SeqCst);
            self.session_active.store(true, Ordering::SeqCst);
        }
    }

    pub fn voice_mode(&self) -> VoiceMode {
        VoiceMode::from_u8(self.voice_mode.load(Ordering::Relaxed))
    }

    pub fn set_session_active(&self, active: bool) {
        self.session_active.store(active, Ordering::SeqCst);
    }

    pub fn is_session_active(&self) -> bool {
        self.session_active.load(Ordering::Relaxed)
    }

    pub fn set_ptt_mode(&self, enabled: bool) {
        self.set_voice_mode(if enabled {
            VoiceMode::Ptt
        } else {
            VoiceMode::Continuous
        });
    }

    pub fn is_ptt_mode(&self) -> bool {
        self.voice_mode() == VoiceMode::Ptt
    }

    pub fn set_ptt_active(&self, active: bool) {
        let prev = self.ptt_active.swap(active, Ordering::SeqCst);
        if let Some(deadline) = next_ptt_release_deadline(prev, active, now_monotonic_ms()) {
            self.ptt_release_until_ms.store(deadline, Ordering::SeqCst);
        }
    }

    pub fn is_ptt_active(&self) -> bool {
        self.ptt_active.load(Ordering::Relaxed)
    }

    pub fn is_in_ptt_release_tail(&self) -> bool {
        is_in_ptt_release_tail(
            now_monotonic_ms(),
            self.ptt_release_until_ms.load(Ordering::Relaxed),
        )
    }

    pub fn set_echo_suppress_mode(&self, mode: EchoSuppressMode) {
        self.echo_mode.store(mode.to_u8(), Ordering::SeqCst);
        self.sync_loopback_capture();
    }

    pub fn echo_suppress_mode(&self) -> EchoSuppressMode {
        EchoSuppressMode::from_u8(self.echo_mode.load(Ordering::Relaxed))
    }

    /// Enable or disable automatic loopback + AEC bypass (e.g. when Windows WASAPI detects
    /// a `Headphones` or `Headset` default render endpoint).
    pub fn set_aec_bypass(&self, bypass: bool) {
        self.aec_bypassed.store(bypass, Ordering::SeqCst);
        self.sync_loopback_capture();
    }

    pub fn is_aec_bypassed(&self) -> bool {
        self.aec_bypassed.load(Ordering::Relaxed)
    }

    pub fn set_media_paused(&self, paused: bool) {
        self.media_paused.store(paused, Ordering::SeqCst);
    }

    pub fn is_media_paused(&self) -> bool {
        self.media_paused.load(Ordering::Relaxed)
    }

    /// Soft-pause ambient voice capture / VAD while the user interacts with HUD controls
    /// (Settings, Spotlight, Composer) without changing `VoiceMode`, `session_active`, or `muted`.
    pub fn set_hud_paused(&self, paused: bool) {
        self.hud_paused.store(paused, Ordering::SeqCst);
        if paused {
            self.ptt_release_until_ms.store(0, Ordering::SeqCst);
        }
    }

    pub fn is_hud_paused(&self) -> bool {
        self.hud_paused.load(Ordering::Relaxed)
    }

    pub fn is_loopback_active(&self) -> bool {
        !self.aec_bypassed.load(Ordering::Relaxed)
            && self.echo_suppress_mode() != EchoSuppressMode::Off
            && self.loopback_ref.is_active()
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::SeqCst);
        if m {
            self.ptt_release_until_ms.store(0, Ordering::SeqCst);
            self.mic_level_rms.store(0, Ordering::Relaxed);
        }
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Enable or disable the hands-free non-command/filler chatter guard at runtime.
    pub fn set_chatter_guard_enabled(&self, enabled: bool) {
        self.chatter_guard_enabled.store(enabled, Ordering::SeqCst);
    }

    pub fn is_chatter_guard_enabled(&self) -> bool {
        self.chatter_guard_enabled.load(Ordering::Relaxed)
    }

    /// Lock-free real-time microphone RMS level scaled `0..=1000` (for HUD waveform/VU rendering).
    pub fn mic_level_rms(&self) -> u32 {
        self.mic_level_rms.load(Ordering::Relaxed)
    }

    /// Shared atomic handle to the real-time microphone RMS level (`0..=1000`), allowing HUD
    /// threads or SSE loops to sample levels without lock contention.
    pub fn mic_level_rms_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.mic_level_rms)
    }

    /// Enable or disable HUD in-Settings single-utterance voice calibration mode.
    /// While active, VAD captures one utterance even though `hud_paused` is true and standby
    /// gating / chatter guard are bypassed so the user can test mic + ASR safely in 3 seconds.
    pub fn set_voice_test_mode(&self, active: bool) {
        self.voice_test_mode.store(active, Ordering::SeqCst);
    }

    pub fn is_voice_test_mode(&self) -> bool {
        self.voice_test_mode.load(Ordering::Relaxed)
    }

    /// Update the live prompt/hotwords vocabulary bias forwarded to HTTP/Omni ASR engines.
    pub fn set_prompt_bias(&self, bias: Option<String>) {
        let cleaned = bias
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Ok(mut g) = self.prompt_bias.write() {
            *g = cleaned;
        }
    }

    /// Hot-swap the active ASR backend (e.g. SenseVoice language change, Qwen3-ASR, or
    /// Whisper-compatible HTTP API) without restarting `kv-dive` or dropping the mic stream.
    pub async fn reconfigure_asr(&self, cfg: AsrRuntimeConfig) -> Result<&'static str> {
        self.set_prompt_bias(cfg.prompt.clone());
        let next = Arc::new(AsrServer::from_audio_dir_with_config(
            self.audio_dir.clone(),
            self.shared_lib.clone(),
            &cfg,
            false,
        ));
        next.ensure_started(false).await?;
        let label = next.backend_name();
        let prev = {
            let mut guard = self.asr.write().await;
            guard.replace(next)
        };
        if let Ok(mut g) = self.asr_backend_name.lock() {
            *g = label;
        }
        if let Some(old) = prev {
            old.shutdown().await;
        }
        Ok(label)
    }

    pub fn backend_name(&self) -> &'static str {
        self.asr_backend_name
            .lock()
            .map(|g| *g)
            .unwrap_or("SenseVoice-Small (CPU ONNX)")
    }

    pub fn vad_backend_name(&self) -> &'static str {
        self.vad_backend_name
    }

    pub async fn close(&self) {
        if let Ok(guard) = self.mic_cancel.lock() {
            guard.cancel();
        }
        if let Ok(mut guard) = self.loopback_cancel.lock() {
            if let Some(tok) = guard.take() {
                tok.cancel();
            }
        }
        self.cancel.cancel();
        let prev = { self.asr.write().await.take() };
        if let Some(asr) = prev {
            asr.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_candidate_when_final_only_adds_silence() {
        let speech: Vec<u8> = (0..512).flat_map(|_| (10000i16).to_le_bytes()).collect();
        let mut with_quiet_tail = speech.clone();
        with_quiet_tail.extend_from_slice(&vec![0u8; 2048]);
        assert!(is_silent_tail_extension(&speech, &with_quiet_tail));

        let mut with_more_speech = speech.clone();
        with_more_speech.extend_from_slice(&speech);
        assert!(!is_silent_tail_extension(&speech, &with_more_speech));
    }

    #[test]
    fn gating_handles_session_ptt_and_continuous_modes() {
        // Session mode: standby always gates unless PTT held/tail; active passes except idle chime
        assert!(should_gate_vad_to_silence(
            false,
            false,
            false,
            false,
            VoiceMode::Session,
            false,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            true,
            false,
            false,
            false,
            VoiceMode::Session,
            false,
            false,
            false
        ));
        // Session standby with PTT held or in 140 ms release tail -> never gated
        assert!(!should_gate_vad_to_silence(
            false,
            false,
            false,
            false,
            VoiceMode::Session,
            false,
            true,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            true,
            false,
            true,
            false,
            VoiceMode::Session,
            false,
            false,
            true
        ));
        assert!(!should_gate_vad_to_silence(
            false,
            false,
            false,
            false,
            VoiceMode::Session,
            true,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            false,
            true,
            false,
            false,
            VoiceMode::Session,
            true,
            false,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            true,
            true,
            false,
            false,
            VoiceMode::Session,
            true,
            false,
            false
        ));
        // Session mode with active speaker media peak gate -> gated unless PTT held/tail
        assert!(should_gate_vad_to_silence(
            false,
            false,
            true,
            false,
            VoiceMode::Session,
            true,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            true,
            false,
            true,
            false,
            VoiceMode::Session,
            true,
            false,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            true,
            false,
            true,
            false,
            VoiceMode::Session,
            true,
            false,
            true
        ));

        // Continuous mode: idle chime gates; active media peak gate gates unless PTT held/tail
        assert!(!should_gate_vad_to_silence(
            false,
            false,
            false,
            false,
            VoiceMode::Continuous,
            false,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            false,
            true,
            false,
            false,
            VoiceMode::Continuous,
            false,
            false,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            true,
            true,
            false,
            false,
            VoiceMode::Continuous,
            false,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            false,
            false,
            true,
            false,
            VoiceMode::Continuous,
            false,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            true,
            false,
            true,
            false,
            VoiceMode::Continuous,
            false,
            false,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            false,
            false,
            true,
            false,
            VoiceMode::Continuous,
            false,
            true,
            false
        ));

        // PTT mode: released outside tail always gates, held or within tail always passes
        assert!(should_gate_vad_to_silence(
            false,
            false,
            false,
            false,
            VoiceMode::Ptt,
            false,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            true,
            false,
            false,
            false,
            VoiceMode::Ptt,
            false,
            false,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            false,
            false,
            false,
            false,
            VoiceMode::Ptt,
            false,
            true,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            true,
            true,
            true,
            false,
            VoiceMode::Ptt,
            false,
            true,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            true,
            true,
            true,
            false,
            VoiceMode::Ptt,
            false,
            false,
            true
        ));

        // HUD soft pause gates ALL modes to silence (including in-speech and PTT) without changing mode
        for mode in [VoiceMode::Session, VoiceMode::Ptt, VoiceMode::Continuous] {
            assert!(should_gate_vad_to_silence(
                false, false, false, true, mode, true, false, false
            ));
            assert!(should_gate_vad_to_silence(
                true, false, false, true, mode, true, true, true
            ));
        }

        // Media-gated segment drops apply to hands-free modes, never PTT-originated utterances
        assert!(should_drop_media_gated_segment(
            true,
            VoiceMode::Session,
            false
        ));
        assert!(!should_drop_media_gated_segment(
            true,
            VoiceMode::Session,
            true
        ));
        assert!(should_drop_media_gated_segment(
            true,
            VoiceMode::Continuous,
            false
        ));
        assert!(!should_drop_media_gated_segment(
            true,
            VoiceMode::Continuous,
            true
        ));
        assert!(!should_drop_media_gated_segment(true, VoiceMode::Ptt, false));
        assert!(!should_drop_media_gated_segment(true, VoiceMode::Ptt, true));
        assert!(!should_drop_media_gated_segment(
            false,
            VoiceMode::Session,
            false
        ));
    }

    #[test]
    fn hud_paused_suppresses_speech_pickup_resets_in_progress_vad_and_resumes_cleanly() {
        use crate::vad::test_support::EnergyMockVad;

        let mut det = UtteranceDetector::new(
            Some(Box::new(EnergyMockVad::new(2))),
            Box::new(EnergyMockVad::new(4)),
            64,
            None,
        );
        let quiet = vec![0u8; 1024];
        let loud: Vec<u8> = (0..512).flat_map(|_| (12000i16).to_le_bytes()).collect();

        // 1. Ambient speech begins right before user opens HUD Settings
        let mut started = false;
        for _ in 0..3 {
            for ev in det.feed(&loud) {
                if matches!(ev, VadOutput::SpeechStart) {
                    started = true;
                }
            }
        }
        assert!(started, "expected speech to start before HUD soft pause");

        // 2. HUD interaction begins -> flush_silence_reset discards in-progress speech,
        //    and subsequent loud frames gated to silence emit zero speech events.
        det.flush_silence_reset();
        for _ in 0..6 {
            let gated = if should_gate_vad_to_silence(
                false,
                false,
                false,
                true,
                VoiceMode::Continuous,
                true,
                false,
                false,
            ) {
                &quiet
            } else {
                &loud
            };
            let outs = det.feed(gated);
            assert!(
                outs.is_empty(),
                "expected zero VAD events while hud_paused, got {:?}",
                outs
            );
        }

        // 3. HUD interaction ends -> fresh speech is picked up and finalized cleanly
        assert!(!should_gate_vad_to_silence(
            false,
            false,
            false,
            false,
            VoiceMode::Continuous,
            true,
            false,
            false
        ));
        let mut resumed_outs = Vec::new();
        for _ in 0..3 {
            resumed_outs.extend(det.feed(&loud));
        }
        for _ in 0..4 {
            resumed_outs.extend(det.feed(&quiet));
        }
        assert!(
            resumed_outs
                .iter()
                .any(|o| matches!(o, VadOutput::SpeechStart)),
            "expected SpeechStart after clearing hud_paused"
        );
        let final_pcm = resumed_outs.iter().find_map(|o| match o {
            VadOutput::Final(pcm) => Some(pcm),
            _ => None,
        });
        assert!(
            final_pcm.is_some(),
            "expected Final utterance after clearing hud_paused"
        );
    }

    #[test]
    fn pcm_s16le_rms_and_ptt_utterance_filter_reject_short_or_silent_taps() {
        assert_eq!(pcm_s16le_rms(&[]), 0.0);
        assert_eq!(pcm_s16le_rms(&[0]), 0.0);
        assert!(!is_valid_ptt_utterance(&[]));

        // Short loud tap (< 160 ms = 5120 bytes): rejected even with strong energy
        let short_loud: Vec<u8> = (0..500).flat_map(|_| (8000i16).to_le_bytes()).collect();
        assert!(pcm_s16le_rms(&short_loud) > 0.2);
        assert!(!is_valid_ptt_utterance(&short_loud));

        // Long silent tap (>= 160 ms, RMS = 0.0): rejected
        let long_silent = vec![0u8; PTT_MIN_AUDIO_BYTES * 2];
        assert_eq!(pcm_s16le_rms(&long_silent), 0.0);
        assert!(!is_valid_ptt_utterance(&long_silent));

        // Long sub-threshold room hiss (amplitude 60 => RMS ~0.0018 < 0.004): rejected
        let quiet_noise: Vec<u8> = (0..(PTT_MIN_AUDIO_BYTES / 2 + 128))
            .flat_map(|_| (60i16).to_le_bytes())
            .collect();
        assert!(pcm_s16le_rms(&quiet_noise) < PTT_MIN_RMS);
        assert!(!is_valid_ptt_utterance(&quiet_noise));

        // Valid speech (>= 160 ms and RMS >= 0.004): accepted
        let valid_speech: Vec<u8> = (0..(PTT_MIN_AUDIO_BYTES / 2 + 200))
            .flat_map(|_| (3000i16).to_le_bytes())
            .collect();
        assert!(pcm_s16le_rms(&valid_speech) >= PTT_MIN_RMS);
        assert!(is_valid_ptt_utterance(&valid_speech));
    }

    #[test]
    fn ptt_release_tail_deadline_preserves_140ms_window_only_on_release_edge() {
        // Pressing clears any lingering tail
        assert_eq!(next_ptt_release_deadline(false, true, 1000), Some(0));
        assert_eq!(next_ptt_release_deadline(true, true, 1000), Some(0));
        // Transitioning held -> released opens a 140 ms tail window
        assert_eq!(
            next_ptt_release_deadline(true, false, 1000),
            Some(1000 + PTT_RELEASE_TAIL_MS)
        );
        // Redundant false -> false does NOT re-open or extend tail
        assert_eq!(next_ptt_release_deadline(false, false, 1050), None);

        let deadline = 1000 + PTT_RELEASE_TAIL_MS;
        assert!(is_in_ptt_release_tail(1000, deadline));
        assert!(is_in_ptt_release_tail(deadline - 1, deadline));
        assert!(!is_in_ptt_release_tail(deadline, deadline));
        assert!(!is_in_ptt_release_tail(1000, 0));
    }

    #[test]
    fn session_standby_ptt_capture_keeps_release_tail_and_drops_silent_taps() {
        let speech_frame: Vec<u8> = (0..512).flat_map(|_| (4000i16).to_le_bytes()).collect(); // 1024 B = 32 ms
        let tail_frame: Vec<u8> = (0..512).flat_map(|_| (2500i16).to_le_bytes()).collect();
        let silent_frame = vec![0u8; 1024];

        // Default startup state: VoiceMode::Session + session_active=false -> direct PTT capture
        assert!(should_use_direct_ptt_capture(
            VoiceMode::Session,
            false,
            false,
            false,
            false,
            false,
            false
        ));

        let mut cap = PttCaptureBuffer::default();
        // Idle standby frames stay Idle
        assert_eq!(cap.push_frame(&speech_frame, false, false, false), PttStep::Idle);
        assert!(!cap.is_recording());

        // Hold Right Ctrl for 5 frames (~160 ms)
        for _ in 0..5 {
            assert_eq!(
                cap.push_frame(&speech_frame, false, true, false),
                PttStep::Recording
            );
        }
        assert!(cap.is_recording());

        // Release Right Ctrl: during the 140 ms release tail, final syllable frames keep collecting
        for _ in 0..4 {
            assert_eq!(
                cap.push_frame(&tail_frame, false, false, true),
                PttStep::Recording
            );
        }

        // Release tail expires -> finalized PCM contains BOTH held frames AND 140 ms tail frames
        let step = cap.push_frame(&silent_frame, false, false, false);
        match step {
            PttStep::ReadyToTranscribe(pcm) => {
                assert_eq!(pcm.len(), (5 + 4) * 1024);
                assert_eq!(&pcm[..1024], &speech_frame[..]);
                assert_eq!(&pcm[5 * 1024..6 * 1024], &tail_frame[..]);
            }
            other => panic!("expected ReadyToTranscribe, got {:?}", other),
        }
        assert!(!cap.is_recording());
        // Returns seamlessly to quiet standby
        assert_eq!(cap.push_frame(&speech_frame, false, false, false), PttStep::Idle);

        // Accidental quick tap (< 160 ms) in Session standby -> dropped as DropEmpty
        assert_eq!(
            cap.push_frame(&speech_frame, false, true, false),
            PttStep::Recording
        );
        assert_eq!(
            cap.push_frame(&speech_frame, false, false, true),
            PttStep::Recording
        );
        assert_eq!(
            cap.push_frame(&silent_frame, false, false, false),
            PttStep::DropEmpty
        );

        // Silent hold (>= 160 ms, RMS = 0) -> dropped as DropEmpty
        for _ in 0..8 {
            assert_eq!(
                cap.push_frame(&silent_frame, false, true, false),
                PttStep::Recording
            );
        }
        assert_eq!(
            cap.push_frame(&silent_frame, false, false, false),
            PttStep::DropEmpty
        );

        // Muting mid-hold cancels capture cleanly
        assert_eq!(
            cap.push_frame(&speech_frame, false, true, false),
            PttStep::Recording
        );
        assert_eq!(
            cap.push_frame(&speech_frame, true, true, false),
            PttStep::DropEmpty
        );
        assert!(!cap.is_recording());

        // 30 s cap (`PTT_MAX_AUDIO_BYTES`) bounds buffer memory
        let big_frame = vec![0x20u8; 32_768];
        for _ in 0..40 {
            assert_eq!(
                cap.push_frame(&big_frame, false, true, false),
                PttStep::Recording
            );
        }
        match cap.push_frame(&silent_frame, false, false, false) {
            PttStep::ReadyToTranscribe(pcm) => assert_eq!(pcm.len(), PTT_MAX_AUDIO_BYTES),
            other => panic!("expected capped ReadyToTranscribe, got {:?}", other),
        }
    }

    #[test]
    fn handsfree_modes_stay_uninterrupted_while_media_paused_and_ptt_mode_work() {
        // VoiceMode::Ptt always uses direct PTT capture when not flushing VAD speech
        assert!(should_use_direct_ptt_capture(
            VoiceMode::Ptt,
            false,
            false,
            false,
            false,
            false,
            false
        ));
        assert!(should_use_direct_ptt_capture(
            VoiceMode::Ptt,
            false,
            true,
            false,
            false,
            true,
            false
        ));

        // Active Session (session_active=true) & Continuous with media_paused=false:
        // keep hands-free VAD running uninterrupted even if PTT key is pressed
        assert!(!should_use_direct_ptt_capture(
            VoiceMode::Session,
            true,
            false,
            false,
            false,
            false,
            false
        ));
        assert!(!should_use_direct_ptt_capture(
            VoiceMode::Session,
            true,
            false,
            false,
            false,
            true,
            false
        ));
        assert!(!should_use_direct_ptt_capture(
            VoiceMode::Continuous,
            true,
            false,
            false,
            false,
            true,
            false
        ));

        // Active Session / Continuous with media_paused=true: idle stays in gated VAD,
        // holding PTT (or in release tail) engages direct PTT override cleanly
        assert!(!should_use_direct_ptt_capture(
            VoiceMode::Session,
            true,
            true,
            false,
            false,
            false,
            false
        ));
        assert!(should_use_direct_ptt_capture(
            VoiceMode::Session,
            true,
            true,
            false,
            false,
            true,
            false
        ));
        assert!(should_use_direct_ptt_capture(
            VoiceMode::Continuous,
            true,
            true,
            false,
            false,
            false,
            true
        ));

        // Exiting hands-free Session while mid-speech (`in_speech=true`): let VAD flush first
        assert!(!should_use_direct_ptt_capture(
            VoiceMode::Session,
            false,
            false,
            true,
            false,
            false,
            false
        ));
    }

    #[test]
    fn rms_to_milli_scales_and_clamps_cleanly() {
        assert_eq!(rms_to_milli(0.0), 0);
        assert_eq!(rms_to_milli(-0.5), 0);
        assert_eq!(rms_to_milli(f32::NAN), 0);
        assert_eq!(rms_to_milli(0.045), 45);
        assert_eq!(rms_to_milli(0.5), 500);
        assert_eq!(rms_to_milli(1.0), 1000);
        assert_eq!(rms_to_milli(2.5), 1000);
    }
}
