pub mod aec;
pub mod asr;
pub mod capture;
pub mod chime;
pub mod loopback;
pub mod vad;

pub use aec::{
    resolve_audio_guard_policy, AudioGuardInput, AudioGuardMode, EchoSuppressMode,
    ResolvedAudioGuard,
};
pub use chime::{
    init_sound_from_env, is_chime_echo_guard_active, is_sound_enabled, mark_chime_echo_guard,
    play_chime_async, set_sound_enabled, ChimeKind,
};

use crate::aec::EchoCanceller;
use crate::asr::AsrServer;
use crate::capture::spawn_mic_capture;
use crate::loopback::{spawn_loopback_capture, LoopbackReference};
use crate::vad::{find_sherpa_lib, SherpaLib, UtteranceDetector, VadOutput};
use anyhow::{anyhow, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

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
    SpeechEmpty,
    Error(String),
}

pub struct VoicePipeline {
    muted: Arc<AtomicBool>,
    voice_mode: Arc<AtomicU8>,
    session_active: Arc<AtomicBool>,
    ptt_active: Arc<AtomicBool>,
    echo_mode: Arc<AtomicU8>,
    aec_bypassed: Arc<AtomicBool>,
    media_paused: Arc<AtomicBool>,
    loopback_ref: LoopbackReference,
    cancel: CancellationToken,
    mic_cancel: std::sync::Mutex<CancellationToken>,
    loopback_cancel: std::sync::Mutex<Option<CancellationToken>>,
    device_key: std::sync::Mutex<Option<String>>,
    pcm_tx: mpsc::Sender<Vec<u8>>,
    ev_tx: mpsc::UnboundedSender<VoiceEvent>,
    asr: Arc<AsrServer>,
}

fn should_gate_vad_to_silence(
    in_speech: bool,
    echo_guard_active: bool,
    media_paused: bool,
    mode: VoiceMode,
    session_active: bool,
    ptt_active: bool,
) -> bool {
    match mode {
        VoiceMode::Session => {
            if !session_active || media_paused {
                // Standby or speaker media peak guard: feed silence to prevent wakes while idle
                // AND cleanly flush any open utterance when pausing or exiting a voice session.
                return true;
            }
            !in_speech && echo_guard_active
        }
        VoiceMode::Ptt => {
            if !ptt_active {
                // When PTT key is not held, feed silence: prevents accidental wakes while idle
                // AND cleanly closes an active utterance into VadOutput::Final on key release.
                return true;
            }
            false
        }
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
    ptt_active: bool,
) -> bool {
    media_paused && mode != VoiceMode::Ptt && !ptt_active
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
        Self::start_with_echo_config(
            audio_dir,
            device_key,
            EchoSuppressMode::from_env(),
            false,
            ev_tx,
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
        let lib_path = find_sherpa_lib(&audio_dir).ok_or_else(|| {
            anyhow!(
                "sherpa-onnx C-API shared library not found under {}",
                audio_dir.display()
            )
        })?;
        let sherpa_lib = SherpaLib::load(&lib_path)?;
        let mut detector = UtteranceDetector::from_sherpa_lib(sherpa_lib.clone(), &audio_dir)?;
        let asr = Arc::new(AsrServer::from_audio_dir(audio_dir, Some(sherpa_lib)));
        let _ = asr.ensure_started(false).await?;

        let muted = Arc::new(AtomicBool::new(false));
        let voice_mode = Arc::new(AtomicU8::new(VoiceMode::Session.to_u8()));
        let session_active = Arc::new(AtomicBool::new(false));
        let ptt_active = Arc::new(AtomicBool::new(false));
        let echo_mode = Arc::new(AtomicU8::new(init_echo.to_u8()));
        let aec_bypassed = Arc::new(AtomicBool::new(init_aec_bypass));
        let media_paused = Arc::new(AtomicBool::new(false));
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
        let cancel_bg = cancel.clone();
        let ev_tx_bg = ev_tx.clone();
        let voice_mode_bg = voice_mode.clone();
        let session_active_bg = session_active.clone();
        let ptt_active_bg = ptt_active.clone();
        let echo_mode_bg = echo_mode.clone();
        let aec_bypassed_bg = aec_bypassed.clone();
        let media_paused_bg = media_paused.clone();
        let loopback_ref_bg = loopback_ref.clone();
        tokio::spawn(async move {
            let ev_tx = ev_tx_bg;
            let mut active_preview_cancel: Option<CancellationToken> = None;
            let mut cached_preview: Option<(
                Vec<u8>,
                tokio::task::JoinHandle<Result<asr::AsrResult>>,
            )> = None;
            let mut in_speech = false;
            let mut aec = EchoCanceller::new(if init_aec_bypass {
                EchoSuppressMode::Off
            } else {
                init_echo
            });
            let mut last_level_emit = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(200))
                .unwrap_or_else(std::time::Instant::now);

            loop {
                let chunk = tokio::select! {
                    _ = cancel_bg.cancelled() => break,
                    c = pcm_rx.recv() => match c {
                        Some(b) => b,
                        None => break,
                    }
                };
                let mode = VoiceMode::from_u8(voice_mode_bg.load(Ordering::Relaxed));
                let sess_on = session_active_bg.load(Ordering::Relaxed);
                let ptt_on = ptt_active_bg.load(Ordering::Relaxed);
                let is_media_paused = media_paused_bg.load(Ordering::Relaxed);
                let gate_silence = should_gate_vad_to_silence(
                    in_speech,
                    chime::is_chime_echo_guard_active(),
                    is_media_paused,
                    mode,
                    sess_on,
                    ptt_on,
                );

                // Always drain the loopback ring in lockstep so latency stays bounded.
                let ref_samples = loopback_ref_bg.drain_frame(chunk.len() / 2);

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

                if in_speech && last_level_emit.elapsed() >= std::time::Duration::from_millis(60) {
                    let rms = aec::pcm_i16_rms(vad_slice);
                    // Map speech RMS (~0.005..0.18) smoothly onto 0.0..1.0
                    let level = ((rms * 6.5).sqrt()).clamp(0.0, 1.0);
                    let _ = ev_tx.send(VoiceEvent::AudioLevel(level));
                    last_level_emit = std::time::Instant::now();
                }

                for out in detector.feed(vad_slice) {
                    let drop_gated = should_drop_media_gated_segment(
                        media_paused_bg.load(Ordering::Relaxed),
                        mode,
                        ptt_on,
                    );
                    match out {
                        VadOutput::SpeechStart => {
                            if drop_gated {
                                in_speech = false;
                                continue;
                            }
                            in_speech = true;
                            if let Some(tok) = active_preview_cancel.take() {
                                tok.cancel();
                            }
                            cached_preview = None;
                            let _ = ev_tx.send(VoiceEvent::SpeechStart);
                        }
                        VadOutput::Rolling(pcm) => {
                            if drop_gated {
                                continue;
                            }
                            if cached_preview.is_none() && active_preview_cancel.is_none() {
                                let tok = CancellationToken::new();
                                active_preview_cancel = Some(tok.clone());
                                let asr_c = asr_bg.clone();
                                let tx_c = ev_tx.clone();
                                tokio::spawn(async move {
                                    if let Ok(r) = asr_c.transcribe(&pcm, true, tok).await {
                                        if !r.text.is_empty() {
                                            let _ = tx_c.send(VoiceEvent::PreviewText(r.text));
                                        }
                                    }
                                });
                            }
                        }
                        VadOutput::Candidate(pcm) => {
                            if drop_gated {
                                continue;
                            }
                            if let Some(tok) = active_preview_cancel.take() {
                                tok.cancel();
                            }
                            let tok = CancellationToken::new();
                            active_preview_cancel = Some(tok.clone());
                            let asr_c = asr_bg.clone();
                            let pcm_clone = pcm.clone();
                            let tx_c = ev_tx.clone();
                            let handle = tokio::spawn(async move {
                                let r = asr_c.transcribe(&pcm_clone, true, tok).await;
                                if let Ok(ref ok) = r {
                                    if !ok.text.is_empty() {
                                        let _ = tx_c.send(VoiceEvent::PreviewText(ok.text.clone()));
                                    }
                                }
                                r
                            });
                            cached_preview = Some((pcm, handle));
                        }
                        VadOutput::Final(pcm) => {
                            in_speech = false;
                            let _ = ev_tx.send(VoiceEvent::AudioLevel(0.0));
                            if drop_gated {
                                if let Some(tok) = active_preview_cancel.take() {
                                    tok.cancel();
                                }
                                cached_preview = None;
                                let _ = ev_tx.send(VoiceEvent::SpeechEmpty);
                                continue;
                            }
                            let _ = ev_tx.send(VoiceEvent::Transcribing);
                            let mut reused = false;
                            let res = if let Some((cand_pcm, handle)) = cached_preview.take() {
                                if is_silent_tail_extension(&cand_pcm, &pcm) {
                                    reused = true;
                                    match handle.await {
                                        Ok(Ok(r)) => Ok(r),
                                        _ => {
                                            reused = false;
                                            asr_bg.transcribe(&pcm, false, cancel_bg.clone()).await
                                        }
                                    }
                                } else {
                                    if let Some(tok) = active_preview_cancel.take() {
                                        tok.cancel();
                                    }
                                    asr_bg.transcribe(&pcm, false, cancel_bg.clone()).await
                                }
                            } else {
                                if let Some(tok) = active_preview_cancel.take() {
                                    tok.cancel();
                                }
                                asr_bg.transcribe(&pcm, false, cancel_bg.clone()).await
                            };
                            active_preview_cancel = None;

                            match res {
                                Ok(r) if !r.text.is_empty() => {
                                    let _ = ev_tx.send(VoiceEvent::Transcript {
                                        text: r.text,
                                        asr_ms: r.ms,
                                        reused,
                                    });
                                }
                                Ok(_) => {
                                    let _ = ev_tx.send(VoiceEvent::SpeechEmpty);
                                }
                                Err(e) => {
                                    let _ = ev_tx.send(VoiceEvent::Error(e.to_string()));
                                }
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            muted,
            voice_mode,
            session_active,
            ptt_active,
            echo_mode,
            aec_bypassed,
            media_paused,
            loopback_ref,
            cancel,
            mic_cancel: std::sync::Mutex::new(mic_cancel_tok),
            loopback_cancel: std::sync::Mutex::new(init_loopback_tok),
            device_key: std::sync::Mutex::new(device_key),
            pcm_tx,
            ev_tx,
            asr,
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
        if mode != VoiceMode::Ptt {
            self.ptt_active.store(false, Ordering::SeqCst);
        }
        if mode == VoiceMode::Continuous {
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
        self.ptt_active.store(active, Ordering::SeqCst);
    }

    pub fn is_ptt_active(&self) -> bool {
        self.ptt_active.load(Ordering::Relaxed)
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

    pub fn is_loopback_active(&self) -> bool {
        !self.aec_bypassed.load(Ordering::Relaxed)
            && self.echo_suppress_mode() != EchoSuppressMode::Off
            && self.loopback_ref.is_active()
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::SeqCst);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn backend_name(&self) -> &'static str {
        self.asr.backend_name()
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
        self.asr.shutdown().await;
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
        // Session mode: standby always gates (closing utterance on sleep); active passes except idle chime
        assert!(should_gate_vad_to_silence(
            false,
            false,
            false,
            VoiceMode::Session,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            true,
            false,
            false,
            VoiceMode::Session,
            false,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            false,
            false,
            false,
            VoiceMode::Session,
            true,
            false
        ));
        assert!(should_gate_vad_to_silence(
            false,
            true,
            false,
            VoiceMode::Session,
            true,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            true,
            true,
            false,
            VoiceMode::Session,
            true,
            false
        ));
        // Session mode with active speaker media peak gate -> gated both idle and mid-speech
        assert!(should_gate_vad_to_silence(
            false,
            false,
            true,
            VoiceMode::Session,
            true,
            false
        ));
        assert!(should_gate_vad_to_silence(
            true,
            false,
            true,
            VoiceMode::Session,
            true,
            false
        ));

        // Continuous mode: idle chime gates; active media peak gate always gates
        assert!(!should_gate_vad_to_silence(
            false,
            false,
            false,
            VoiceMode::Continuous,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            false,
            true,
            false,
            VoiceMode::Continuous,
            false,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            true,
            true,
            false,
            VoiceMode::Continuous,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            false,
            false,
            true,
            VoiceMode::Continuous,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            true,
            false,
            true,
            VoiceMode::Continuous,
            false,
            false
        ));

        // PTT mode: released always gates, held always passes (even while media_paused is active)
        assert!(should_gate_vad_to_silence(
            false,
            false,
            false,
            VoiceMode::Ptt,
            false,
            false
        ));
        assert!(should_gate_vad_to_silence(
            true,
            false,
            false,
            VoiceMode::Ptt,
            false,
            false
        ));
        assert!(!should_gate_vad_to_silence(
            false,
            false,
            false,
            VoiceMode::Ptt,
            false,
            true
        ));
        assert!(!should_gate_vad_to_silence(
            true,
            true,
            true,
            VoiceMode::Ptt,
            false,
            true
        ));

        // Media-gated segment drops apply to hands-free modes, never PTT
        assert!(should_drop_media_gated_segment(
            true,
            VoiceMode::Session,
            false
        ));
        assert!(should_drop_media_gated_segment(
            true,
            VoiceMode::Continuous,
            false
        ));
        assert!(!should_drop_media_gated_segment(true, VoiceMode::Ptt, false));
        assert!(!should_drop_media_gated_segment(true, VoiceMode::Ptt, true));
        assert!(!should_drop_media_gated_segment(
            false,
            VoiceMode::Session,
            false
        ));
    }
}
