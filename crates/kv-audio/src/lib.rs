pub mod asr;
pub mod capture;
pub mod chime;
pub mod vad;

pub use chime::{
    init_sound_from_env, is_chime_echo_guard_active, is_sound_enabled, mark_chime_echo_guard,
    play_chime_async, set_sound_enabled, ChimeKind,
};

use crate::asr::AsrServer;
use crate::capture::spawn_mic_capture;
use crate::vad::{find_sherpa_lib, SherpaLib, UtteranceDetector, VadOutput};
use anyhow::{anyhow, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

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
    ptt_mode: Arc<AtomicBool>,
    ptt_active: Arc<AtomicBool>,
    cancel: CancellationToken,
    mic_cancel: std::sync::Mutex<CancellationToken>,
    device_key: std::sync::Mutex<Option<String>>,
    pcm_tx: mpsc::Sender<Vec<u8>>,
    ev_tx: mpsc::UnboundedSender<VoiceEvent>,
    asr: Arc<AsrServer>,
}

fn should_gate_vad_to_silence(
    in_speech: bool,
    echo_guard_active: bool,
    ptt_mode: bool,
    ptt_active: bool,
) -> bool {
    if ptt_mode && !ptt_active {
        // When PTT key is not held, feed silence: prevents accidental wakes while idle AND
        // cleanly closes an active utterance into VadOutput::Final on key release.
        return true;
    }
    !in_speech && echo_guard_active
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
        let ptt_mode = Arc::new(AtomicBool::new(false));
        let ptt_active = Arc::new(AtomicBool::new(false));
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

        let asr_bg = asr.clone();
        let cancel_bg = cancel.clone();
        let ev_tx_bg = ev_tx.clone();
        let ptt_mode_bg = ptt_mode.clone();
        let ptt_active_bg = ptt_active.clone();
        tokio::spawn(async move {
            let ev_tx = ev_tx_bg;
            let mut active_preview_cancel: Option<CancellationToken> = None;
            let mut cached_preview: Option<(
                Vec<u8>,
                tokio::task::JoinHandle<Result<asr::AsrResult>>,
            )> = None;
            let mut in_speech = false;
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
                if in_speech && last_level_emit.elapsed() >= std::time::Duration::from_millis(60) {
                    let n = chunk.len() / 2;
                    if n > 0 {
                        let mut sum_sq = 0.0f64;
                        for i in 0..n {
                            let s =
                                i16::from_le_bytes([chunk[2 * i], chunk[2 * i + 1]]) as f64 / 32768.0;
                            sum_sq += s * s;
                        }
                        let rms = (sum_sq / n as f64).sqrt() as f32;
                        // Map speech RMS (~0.005..0.18) smoothly onto 0.0..1.0
                        let level = ((rms * 6.5).sqrt()).clamp(0.0, 1.0);
                        let _ = ev_tx.send(VoiceEvent::AudioLevel(level));
                        last_level_emit = std::time::Instant::now();
                    }
                }
                // Feed silence into Silero VAD when Push-to-Talk is released or while our own
                // subtle UI chime is decaying over speakers, preventing speaker echo / ambient wakes.
                let gate_silence = should_gate_vad_to_silence(
                    in_speech,
                    chime::is_chime_echo_guard_active(),
                    ptt_mode_bg.load(Ordering::Relaxed),
                    ptt_active_bg.load(Ordering::Relaxed),
                );
                let echo_muted_buf;
                let vad_slice: &[u8] = if gate_silence {
                    echo_muted_buf = vec![0u8; chunk.len()];
                    &echo_muted_buf
                } else {
                    &chunk
                };
                for out in detector.feed(vad_slice) {
                    match out {
                        VadOutput::SpeechStart => {
                            in_speech = true;
                            if let Some(tok) = active_preview_cancel.take() {
                                tok.cancel();
                            }
                            cached_preview = None;
                            let _ = ev_tx.send(VoiceEvent::SpeechStart);
                        }
                        VadOutput::Rolling(pcm) => {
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
            ptt_mode,
            ptt_active,
            cancel,
            mic_cancel: std::sync::Mutex::new(mic_cancel_tok),
            device_key: std::sync::Mutex::new(device_key),
            pcm_tx,
            ev_tx,
            asr,
        })
    }

    /// Re-bind the microphone input stream cleanly (e.g., after OS sleep/hibernate wake
    /// or after switching microphone devices in Settings) without reloading VAD/ASR.
    pub fn restart_capture(&self) {
        if self.cancel.is_cancelled() {
            return;
        }
        let next_tok = self.cancel.child_token();
        if let Ok(mut guard) = self.mic_cancel.lock() {
            guard.cancel();
            *guard = next_tok.clone();
        }
        let dev = self
            .device_key
            .lock()
            .ok()
            .and_then(|g| g.clone());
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

    pub fn set_ptt_mode(&self, enabled: bool) {
        self.ptt_mode.store(enabled, Ordering::SeqCst);
        if !enabled {
            self.ptt_active.store(false, Ordering::SeqCst);
        }
    }

    pub fn is_ptt_mode(&self) -> bool {
        self.ptt_mode.load(Ordering::SeqCst)
    }

    pub fn set_ptt_active(&self, active: bool) {
        self.ptt_active.store(active, Ordering::SeqCst);
    }

    pub fn is_ptt_active(&self) -> bool {
        self.ptt_active.load(Ordering::SeqCst)
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::SeqCst);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::SeqCst)
    }

    pub fn backend_name(&self) -> &'static str {
        self.asr.backend_name()
    }

    pub async fn close(&self) {
        if let Ok(guard) = self.mic_cancel.lock() {
            guard.cancel();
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
    fn ptt_gating_blocks_when_released_and_passes_when_held() {
        // Continuous mode: only echo guard while idle gates audio
        assert!(!should_gate_vad_to_silence(false, false, false, false));
        assert!(should_gate_vad_to_silence(false, true, false, false));
        assert!(!should_gate_vad_to_silence(true, true, false, false));

        // PTT mode: released always gates (closing active utterance cleanly), held passes
        assert!(should_gate_vad_to_silence(false, false, true, false));
        assert!(should_gate_vad_to_silence(true, false, true, false));
        assert!(!should_gate_vad_to_silence(false, false, true, true));
        assert!(!should_gate_vad_to_silence(true, true, true, true));
    }
}
