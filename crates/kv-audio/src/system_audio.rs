//! OS speaker loopback listener with rolling 30-second 16 kHz PCM ring buffer,
//! silence-gated speech segmentation (Silero VAD when available, RMS fallback otherwise),
//! and async local/remote ASR transcription into timestamped desktop-audio transcripts.
//!
//! Designed to let KV-Dive hear spoken instructions, meetings, video narration, and
//! browser audio cues on Windows (native WASAPI loopback via `cpal`) and Linux
//! (PulseAudio/PipeWire `parec -d <sink>.monitor`) with zero extra crates and zero
//! CPU/GPU overhead while the desktop is silent.

use crate::asr::{clean_asr_text, encode_wav_pcm16_16k, AsrServer};
use crate::loopback::{spawn_loopback_capture, LoopbackReference};
use crate::vad::{find_sherpa_lib, SherpaLib, SherpaVad, VadBackend};
use base64::Engine as _;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

const SAMPLE_RATE: usize = 16_000;
const FRAME_SAMPLES: usize = 512; // 32 ms @ 16 kHz (matches Silero VAD window)
const FRAME_MS: u64 = 32;
const MAX_PCM_RING_SAMPLES: usize = SAMPLE_RATE * 30; // 30 s (~960 KB i16)
const MAX_TRANSCRIPT_HISTORY: usize = 64;
const PRE_ROLL_FRAMES: usize = 8; // 256 ms pre-roll so initial syllables are never clipped
const MIN_SPEECH_MS: u64 = 240;
const SILENCE_TAIL_MS: u64 = 600;
const MAX_CHUNK_MS: u64 = 6_500;
const MIN_SEGMENT_RMS: f32 = 0.004;
const FALLBACK_START_RMS: f32 = 0.008;
const FALLBACK_HOLD_RMS: f32 = 0.004;
const PLAYING_RMS_THRESHOLD: f32 = 0.003;
const PLAYING_HOLD_MS: u64 = 450;

/// Single transcribed speech segment captured from OS speaker loopback.
#[derive(Debug, Clone)]
pub struct SystemAudioSegment {
    pub seq: u64,
    pub started_at: Instant,
    pub ended_at: Instant,
    pub duration_ms: u64,
    pub rms: f32,
    pub text: String,
}

/// Snapshot returned by [`SystemAudioMonitor::listen`].
#[derive(Debug, Clone)]
pub struct SystemAudioSnapshot {
    pub active: bool,
    pub backend: String,
    pub is_playing: bool,
    pub listened_ms: u64,
    pub peak_rms: f32,
    pub segments: Vec<SystemAudioSegment>,
    pub wav_base64: Option<String>,
}

/// Configuration for [`SystemAudioMonitor`].
#[derive(Debug, Clone)]
pub struct SystemAudioConfig {
    pub audio_dir: PathBuf,
    pub asr_cfg: crate::asr_http::AsrRuntimeConfig,
    pub env_override: bool,
}

impl SystemAudioConfig {
    pub fn from_audio_dir(audio_dir: PathBuf) -> Self {
        Self {
            audio_dir,
            asr_cfg: crate::asr_http::AsrRuntimeConfig::default(),
            env_override: true,
        }
    }
}

struct PendingSpeechChunk {
    pcm_s16le: Vec<u8>,
    started_at: Instant,
    ended_at: Instant,
    duration_ms: u64,
    rms: f32,
}

struct SystemAudioStore {
    pcm_ring: VecDeque<i16>,
    transcripts: VecDeque<SystemAudioSegment>,
    next_seq: u64,
    last_audio_at: Option<Instant>,
    recent_peak_rms: f32,
    recent_peak_at: Option<Instant>,
}

impl SystemAudioStore {
    fn new() -> Self {
        Self {
            pcm_ring: VecDeque::with_capacity(MAX_PCM_RING_SAMPLES / 4),
            transcripts: VecDeque::with_capacity(MAX_TRANSCRIPT_HISTORY),
            next_seq: 0,
            last_audio_at: None,
            recent_peak_rms: 0.0,
            recent_peak_at: None,
        }
    }

    fn push_frame_f32(&mut self, samples: &[f32], rms: f32, now: Instant) {
        for &s in samples {
            if self.pcm_ring.len() >= MAX_PCM_RING_SAMPLES {
                self.pcm_ring.pop_front();
            }
            let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            self.pcm_ring.push_back(v);
        }
        if rms >= PLAYING_RMS_THRESHOLD {
            self.last_audio_at = Some(now);
        }
        let peak_stale = self
            .recent_peak_at
            .map(|t| now.saturating_duration_since(t) > Duration::from_secs(5))
            .unwrap_or(true);
        if peak_stale || rms > self.recent_peak_rms {
            self.recent_peak_rms = rms;
            self.recent_peak_at = Some(now);
        }
    }

    fn push_transcript(
        &mut self,
        started_at: Instant,
        ended_at: Instant,
        duration_ms: u64,
        rms: f32,
        text: String,
    ) -> SystemAudioSegment {
        self.next_seq = self.next_seq.saturating_add(1);
        let seg = SystemAudioSegment {
            seq: self.next_seq,
            started_at,
            ended_at,
            duration_ms,
            rms,
            text,
        };
        if self.transcripts.len() >= MAX_TRANSCRIPT_HISTORY {
            self.transcripts.pop_front();
        }
        self.transcripts.push_back(seg.clone());
        seg
    }

    fn poll_since(&self, last_seq: u64, max_age: Option<Duration>) -> Vec<SystemAudioSegment> {
        let now = Instant::now();
        self.transcripts
            .iter()
            .filter(|s| {
                s.seq > last_seq
                    && max_age
                        .map(|limit| now.saturating_duration_since(s.ended_at) <= limit)
                        .unwrap_or(true)
            })
            .cloned()
            .collect()
    }

    fn recent_segments(&self, within: Duration) -> Vec<SystemAudioSegment> {
        let now = Instant::now();
        self.transcripts
            .iter()
            .filter(|s| now.saturating_duration_since(s.ended_at) <= within)
            .cloned()
            .collect()
    }

    fn is_playing_now(&self, now: Instant) -> bool {
        self.last_audio_at
            .map(|t| now.saturating_duration_since(t) <= Duration::from_millis(PLAYING_HOLD_MS))
            .unwrap_or(false)
    }

    fn tail_pcm_s16le(&self, max_secs: u64) -> Vec<u8> {
        let want_samples = (max_secs.clamp(1, 10) as usize).saturating_mul(SAMPLE_RATE);
        let len = self.pcm_ring.len();
        let skip = len.saturating_sub(want_samples);
        let mut out = Vec::with_capacity((len - skip) * 2);
        for &s in self.pcm_ring.iter().skip(skip) {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }
}

/// Deterministic frame-by-frame speech segmenter for 16 kHz mono system audio.
/// Uses Silero VAD when provided and falls back cleanly to RMS hysteresis otherwise.
pub(crate) struct SystemAudioSegmenter {
    pre_roll: VecDeque<Vec<f32>>,
    active_samples: Vec<f32>,
    in_speech: bool,
    started_at: Option<Instant>,
    speech_ms: u64,
    silence_ms: u64,
}

impl Default for SystemAudioSegmenter {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemAudioSegmenter {
    pub(crate) fn new() -> Self {
        Self {
            pre_roll: VecDeque::with_capacity(PRE_ROLL_FRAMES + 1),
            active_samples: Vec::new(),
            in_speech: false,
            started_at: None,
            speech_ms: 0,
            silence_ms: 0,
        }
    }

    pub(crate) fn feed_frame(
        &mut self,
        frame: &[f32],
        vad_speech_hint: Option<bool>,
        now: Instant,
    ) -> Option<(Vec<u8>, Instant, Instant, u64, f32)> {
        let rms = f32_rms(frame);
        let is_speech = match vad_speech_hint {
            Some(v) => v && rms >= PLAYING_RMS_THRESHOLD,
            None => {
                if self.in_speech {
                    rms >= FALLBACK_HOLD_RMS
                } else {
                    rms >= FALLBACK_START_RMS
                }
            }
        };

        if !self.in_speech {
            if is_speech {
                self.in_speech = true;
                self.active_samples.clear();
                for pr in self.pre_roll.drain(..) {
                    self.active_samples.extend_from_slice(&pr);
                }
                self.active_samples.extend_from_slice(frame);
                self.started_at = Some(now);
                self.speech_ms = FRAME_MS;
                self.silence_ms = 0;
            } else {
                if self.pre_roll.len() >= PRE_ROLL_FRAMES {
                    self.pre_roll.pop_front();
                }
                self.pre_roll.push_back(frame.to_vec());
            }
            return None;
        }

        // Currently in an active speech segment.
        self.active_samples.extend_from_slice(frame);
        if is_speech {
            self.speech_ms = self.speech_ms.saturating_add(FRAME_MS);
            self.silence_ms = 0;
        } else {
            self.silence_ms = self.silence_ms.saturating_add(FRAME_MS);
        }

        let total_ms = (self.active_samples.len() as u64 * 1000) / SAMPLE_RATE as u64;
        if self.silence_ms >= SILENCE_TAIL_MS || total_ms >= MAX_CHUNK_MS {
            return self.take_segment(now);
        }
        None
    }

    pub(crate) fn flush(&mut self, now: Instant) -> Option<(Vec<u8>, Instant, Instant, u64, f32)> {
        if !self.in_speech {
            return None;
        }
        self.take_segment(now)
    }

    fn take_segment(&mut self, now: Instant) -> Option<(Vec<u8>, Instant, Instant, u64, f32)> {
        let samples = std::mem::take(&mut self.active_samples);
        let started_at = self.started_at.take().unwrap_or(now);
        let speech_ms = self.speech_ms;
        self.in_speech = false;
        self.speech_ms = 0;
        self.silence_ms = 0;

        if speech_ms < MIN_SPEECH_MS || samples.is_empty() {
            return None;
        }
        let rms = f32_rms(&samples);
        if rms < MIN_SEGMENT_RMS {
            return None;
        }
        let duration_ms = ((samples.len() as u64) * 1000) / SAMPLE_RATE as u64;
        let pcm = f32_to_pcm_s16le(&samples);
        Some((pcm, started_at, now, duration_ms, rms))
    }
}

fn f32_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

fn f32_to_pcm_s16le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Live OS speaker loopback monitor with rolling 30-second PCM ring buffer and
/// background ASR transcription into queryable timestamped segments.
pub struct SystemAudioMonitor {
    reference: LoopbackReference,
    store: Arc<Mutex<SystemAudioStore>>,
    backend_label: String,
    flush_req: Arc<AtomicBool>,
    in_flight_asr: Arc<AtomicUsize>,
    last_rms_milli: Arc<AtomicU32>,
    last_activity_ms: Arc<AtomicU64>,
    epoch: Instant,
    transcript_notify: Arc<Notify>,
    cancel: CancellationToken,
}

impl SystemAudioMonitor {
    /// Start capturing system speaker audio on the current OS (WASAPI loopback on Windows,
    /// PulseAudio/PipeWire monitor on Linux) and asynchronously transcribing non-silent
    /// speech bursts via `AsrServer` (local SenseVoice ONNX or configured remote ASR).
    pub fn start(cfg: SystemAudioConfig) -> Arc<Self> {
        let cancel = CancellationToken::new();
        let reference = LoopbackReference::new();
        let _loopback_thread = spawn_loopback_capture(reference.clone(), cancel.clone());

        let sherpa_lib = find_sherpa_lib(&cfg.audio_dir).and_then(|p| SherpaLib::load(&p).ok());
        let vad_model = cfg.audio_dir.join("silero_vad.onnx");
        let silero_vad = sherpa_lib
            .as_ref()
            .filter(|_| vad_model.is_file())
            .and_then(|lib| SherpaVad::new(lib.clone(), &vad_model, 0.55).ok());
        let asr = Arc::new(AsrServer::from_audio_dir_with_config(
            cfg.audio_dir.clone(),
            sherpa_lib,
            &cfg.asr_cfg,
            cfg.env_override,
        ));
        let backend_label = format!(
            "{}+{}",
            if cfg!(windows) {
                "wasapi-loopback"
            } else if cfg!(target_os = "linux") {
                "pulse-monitor"
            } else {
                "noop"
            },
            asr.backend_name()
        );

        let store = Arc::new(Mutex::new(SystemAudioStore::new()));
        let flush_req = Arc::new(AtomicBool::new(false));
        let in_flight_asr = Arc::new(AtomicUsize::new(0));
        let last_rms_milli = Arc::new(AtomicU32::new(0));
        let last_activity_ms = Arc::new(AtomicU64::new(0));
        let epoch = Instant::now();
        let transcript_notify = Arc::new(Notify::new());

        let (chunk_tx, mut chunk_rx) = mpsc::channel::<PendingSpeechChunk>(16);

        // Background 32 ms frame drainer & speech segmenter (pure CPU, 0 GPU while silent).
        {
            let ref_c = reference.clone();
            let store_c = store.clone();
            let flush_c = flush_req.clone();
            let in_flight_c = in_flight_asr.clone();
            let rms_c = last_rms_milli.clone();
            let act_c = last_activity_ms.clone();
            let cancel_c = cancel.clone();
            let tx_c = chunk_tx;
            let _ = std::thread::Builder::new()
                .name("kv-sysaudio-seg".into())
                .spawn(move || {
                    let mut vad = silero_vad;
                    let mut seg = SystemAudioSegmenter::new();
                    let mut pending: VecDeque<f32> = VecDeque::with_capacity(FRAME_SAMPLES * 8);
                    let mut idle_accum_ms: u64 = 0;
                    let poll_sleep = Duration::from_millis(20);
                    let mut last_tick = Instant::now();
                    let dispatch_chunk = |emitted: Option<(Vec<u8>, Instant, Instant, u64, f32)>| {
                        if let Some((pcm_s16le, started_at, ended_at, duration_ms, seg_rms)) = emitted
                        {
                            in_flight_c.fetch_add(1, Ordering::AcqRel);
                            if tx_c
                                .try_send(PendingSpeechChunk {
                                    pcm_s16le,
                                    started_at,
                                    ended_at,
                                    duration_ms,
                                    rms: seg_rms,
                                })
                                .is_err()
                            {
                                in_flight_c.fetch_sub(1, Ordering::AcqRel);
                            }
                        }
                    };
                    while !cancel_c.is_cancelled() {
                        std::thread::sleep(poll_sleep);
                        if cancel_c.is_cancelled() {
                            break;
                        }
                        let now = Instant::now();
                        let elapsed_ms = now.saturating_duration_since(last_tick).as_millis() as u64;
                        last_tick = now;

                        let (avail, is_idle) = ref_c.drain_available();
                        if !avail.is_empty() {
                            idle_accum_ms = 0;
                            pending.extend(avail);
                        } else if is_idle {
                            // WASAPI loopback pauses callbacks during silence; synthesize real-time
                            // silence frames once idle so trailing speech flushes cleanly.
                            idle_accum_ms = idle_accum_ms.saturating_add(elapsed_ms);
                            while idle_accum_ms >= FRAME_MS {
                                idle_accum_ms -= FRAME_MS;
                                let need = if pending.len() < FRAME_SAMPLES {
                                    FRAME_SAMPLES - pending.len()
                                } else {
                                    FRAME_SAMPLES
                                };
                                pending.resize(pending.len() + need, 0.0);
                                if pending.len() >= FRAME_SAMPLES * 4 {
                                    idle_accum_ms = 0;
                                    break;
                                }
                            }
                        }

                        while pending.len() >= FRAME_SAMPLES {
                            let mut frame = Vec::with_capacity(FRAME_SAMPLES);
                            for _ in 0..FRAME_SAMPLES {
                                frame.push(pending.pop_front().unwrap_or(0.0));
                            }
                            let rms = f32_rms(&frame);
                            rms_c.store(
                                (rms.clamp(0.0, 1.0) * 1000.0).round() as u32,
                                Ordering::Relaxed,
                            );
                            if rms >= PLAYING_RMS_THRESHOLD {
                                act_c.store(
                                    now.saturating_duration_since(epoch).as_millis() as u64,
                                    Ordering::Relaxed,
                                );
                            }
                            if let Ok(mut g) = store_c.lock() {
                                g.push_frame_f32(&frame, rms, now);
                            }

                            let vad_hint = if let Some(v) = vad.as_mut() {
                                v.accept_waveform(&frame);
                                while v.pop_segment().is_some() {}
                                Some(v.is_detected())
                            } else {
                                None
                            };

                            let emitted = seg.feed_frame(&frame, vad_hint, now);
                            dispatch_chunk(emitted);
                        }

                        if flush_c.swap(false, Ordering::AcqRel) {
                            let emitted = seg.flush(now);
                            dispatch_chunk(emitted);
                        }
                    }
                });
        }

        // Background async ASR worker task (only runs when non-silent speech bursts arrive).
        {
            let store_w = store.clone();
            let in_flight_w = in_flight_asr.clone();
            let notify_w = transcript_notify.clone();
            let cancel_w = cancel.clone();
            let asr_w = asr.clone();
            tokio::spawn(async move {
                // Pre-warm the configured ASR engine once on monitor startup (zero GPU for local
                // SenseVoice ONNX) so the very first spoken utterance transcribes in ~50-100 ms
                // instead of stalling on a cold model load mid-task.
                match asr_w.ensure_started(false).await {
                    Ok(ms) if ms > 0 => {
                        tracing::info!("system_audio ASR pre-warmed in {}ms", ms);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::debug!("system_audio ASR pre-warm deferred: {}", e);
                    }
                }
                loop {
                    let chunk = tokio::select! {
                        biased;
                        _ = cancel_w.cancelled() => break,
                        item = chunk_rx.recv() => match item {
                            Some(c) => c,
                            None => break,
                        }
                    };
                    let res = asr_w
                        .transcribe(&chunk.pcm_s16le, false, cancel_w.clone())
                        .await;
                    match res {
                        Ok(asr_res) => {
                            let cleaned = clean_asr_text(&asr_res.text);
                            if !cleaned.is_empty() {
                                tracing::info!(
                                    "system_audio transcribed ({}ms, rms={:.3}, asr={}ms): {:?}",
                                    chunk.duration_ms,
                                    chunk.rms,
                                    asr_res.ms,
                                    cleaned
                                );
                                if let Ok(mut g) = store_w.lock() {
                                    g.push_transcript(
                                        chunk.started_at,
                                        chunk.ended_at,
                                        chunk.duration_ms,
                                        chunk.rms,
                                        cleaned,
                                    );
                                }
                                notify_w.notify_waiters();
                            }
                        }
                        Err(e) => {
                            tracing::debug!("system_audio ASR failed: {}", e);
                        }
                    }
                    in_flight_w.fetch_sub(1, Ordering::AcqRel);
                    notify_w.notify_waiters();
                }
            });
        }

        tracing::info!(
            "system_audio monitor started (backend={}, audio_dir={})",
            backend_label,
            cfg.audio_dir.display()
        );

        Arc::new(Self {
            reference,
            store,
            backend_label,
            flush_req,
            in_flight_asr,
            last_rms_milli,
            last_activity_ms,
            epoch,
            transcript_notify,
            cancel,
        })
    }

    pub fn is_active(&self) -> bool {
        self.reference.is_active()
    }

    pub fn backend_name(&self) -> &str {
        &self.backend_label
    }

    pub fn current_rms(&self) -> f32 {
        self.last_rms_milli.load(Ordering::Relaxed) as f32 / 1000.0
    }

    /// Non-blocking poll of any newly transcribed desktop-audio segments with `seq > last_seq`.
    pub fn poll_transcripts_since(&self, last_seq: u64) -> Vec<SystemAudioSegment> {
        self.store
            .lock()
            .map(|g| g.poll_since(last_seq, Some(Duration::from_secs(120))))
            .unwrap_or_default()
    }

    /// Recall recent desktop-audio transcripts (`duration_ms == 0`) or actively listen for
    /// `300..=10_000 ms` of live system audio (exiting early once at least one new spoken
    /// phrase finishes and audio settles silent for >= 600 ms).
    pub async fn listen(
        &self,
        duration_ms: u64,
        recall_secs: u64,
        include_wav: bool,
        cancel: CancellationToken,
    ) -> SystemAudioSnapshot {
        let t0 = Instant::now();
        let start_seq = self
            .store
            .lock()
            .map(|g| g.next_seq)
            .unwrap_or(0);

        if duration_ms > 0 {
            let max_wait = Duration::from_millis(duration_ms.clamp(300, 10_000));
            let deadline = t0 + max_wait;
            let start_act = self.last_activity_ms.load(Ordering::Relaxed);
            let mut saw_new_transcript = false;
            loop {
                let now = Instant::now();
                if now >= deadline || cancel.is_cancelled() || self.cancel.is_cancelled() {
                    break;
                }
                let cur_seq = self.store.lock().map(|g| g.next_seq).unwrap_or(start_seq);
                if cur_seq > start_seq {
                    saw_new_transcript = true;
                }
                let now_ms = now.saturating_duration_since(self.epoch).as_millis() as u64;
                let last_act = self.last_activity_ms.load(Ordering::Relaxed);
                let in_flight = self.in_flight_asr.load(Ordering::Acquire);
                if saw_new_transcript && in_flight == 0 && now_ms.saturating_sub(last_act) >= SILENCE_TAIL_MS {
                    break;
                }
                // If speech already occurred earlier in this session (`start_seq > 0`) and the
                // speaker stays completely silent for >= 1.8s with no ASR in flight, exit early
                // instead of blocking the agent for 5-10s waiting on a finished audio stream.
                if !saw_new_transcript
                    && start_seq > 0
                    && in_flight == 0
                    && last_act <= start_act
                    && t0.elapsed() >= Duration::from_millis(1800)
                    && now_ms.saturating_sub(last_act) >= 1800
                {
                    break;
                }
                let step = (deadline - now).min(Duration::from_millis(120));
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = self.cancel.cancelled() => break,
                    _ = self.transcript_notify.notified() => {}
                    _ = tokio::time::sleep(step) => {}
                }
            }
        }

        // Flush any in-progress speech segment (>= 240ms) and wait for ASR completion
        // (allow up to 6s so even a cold first-ever local ONNX model load finishes cleanly).
        self.flush_req.store(true, Ordering::Release);
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = tokio::time::sleep(Duration::from_millis(64)) => {}
        }
        let asr_deadline = Instant::now() + Duration::from_millis(6000);
        while self.in_flight_asr.load(Ordering::Acquire) > 0
            && Instant::now() < asr_deadline
            && !cancel.is_cancelled()
            && !self.cancel.is_cancelled()
        {
            let rem = asr_deadline.saturating_duration_since(Instant::now());
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = self.cancel.cancelled() => break,
                _ = self.transcript_notify.notified() => {}
                _ = tokio::time::sleep(rem.min(Duration::from_millis(100))) => {}
            }
        }

        let recall_window = Duration::from_secs(recall_secs.clamp(1, 30));
        let now = Instant::now();
        let (is_playing, peak_rms, segments, wav_base64) = match self.store.lock() {
            Ok(g) => {
                let playing = g.is_playing_now(now);
                let peak = g.recent_peak_rms;
                let segs = g.recent_segments(recall_window);
                let wav = if include_wav {
                    let pcm = g.tail_pcm_s16le(recall_secs.min(10));
                    if pcm.is_empty() {
                        None
                    } else {
                        let wav_bytes = encode_wav_pcm16_16k(&pcm);
                        Some(base64::engine::general_purpose::STANDARD.encode(wav_bytes))
                    }
                } else {
                    None
                };
                (playing, peak, segs, wav)
            }
            Err(_) => (false, 0.0, Vec::new(), None),
        };

        SystemAudioSnapshot {
            active: self.is_active(),
            backend: self.backend_label.clone(),
            is_playing,
            listened_ms: t0.elapsed().as_millis() as u64,
            peak_rms,
            segments,
            wav_base64,
        }
    }

    pub fn shutdown(&self) {
        self.cancel.cancel();
    }
}

impl Drop for SystemAudioMonitor {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_tone_frame(amp: f32) -> Vec<f32> {
        (0..FRAME_SAMPLES)
            .map(|i| amp * ((i as f32 * 0.17).sin()))
            .collect()
    }

    #[test]
    fn segmenter_ignores_silence_and_emits_speech_burst_with_preroll() {
        let mut seg = SystemAudioSegmenter::new();
        let t0 = Instant::now();
        let silence = vec![0.0f32; FRAME_SAMPLES];
        let speech = synth_tone_frame(0.25);

        // Pure silence produces nothing.
        for i in 0..20u64 {
            assert!(seg
                .feed_frame(&silence, None, t0 + Duration::from_millis(i * FRAME_MS))
                .is_none());
        }

        // 12 frames (~384 ms) of speech followed by 20 frames (~640 ms) of silence.
        let mut emitted = None;
        for i in 0..12u64 {
            assert!(seg
                .feed_frame(&speech, None, t0 + Duration::from_millis((20 + i) * FRAME_MS))
                .is_none());
        }
        for i in 0..20u64 {
            if let Some(res) = seg.feed_frame(
                &silence,
                None,
                t0 + Duration::from_millis((32 + i) * FRAME_MS),
            ) {
                emitted = Some(res);
                break;
            }
        }
        let (pcm, _st, _en, dur_ms, rms) = emitted.expect("expected emitted speech segment");
        assert!(pcm.len() > FRAME_SAMPLES * 12 * 2, "should include pre-roll + speech");
        assert!(dur_ms >= 384);
        assert!(rms > 0.05);
    }

    #[test]
    fn segmenter_flushes_long_continuous_speech_at_max_chunk() {
        let mut seg = SystemAudioSegmenter::new();
        let t0 = Instant::now();
        let speech = synth_tone_frame(0.2);
        let mut chunks = 0usize;
        for i in 0..260u64 {
            if seg
                .feed_frame(&speech, Some(true), t0 + Duration::from_millis(i * FRAME_MS))
                .is_some()
            {
                chunks += 1;
            }
        }
        assert!(chunks >= 1, "long continuous speech must stream-flush at MAX_CHUNK_MS");
    }

    #[test]
    fn store_caps_pcm_ring_and_polls_incrementally_by_seq() {
        let mut store = SystemAudioStore::new();
        let t0 = Instant::now();
        let loud = synth_tone_frame(0.2);
        // Push 32 seconds of audio and verify ring caps at 30 seconds.
        for _ in 0..1000 {
            store.push_frame_f32(&loud, 0.14, t0);
        }
        assert_eq!(store.pcm_ring.len(), MAX_PCM_RING_SAMPLES);
        assert!(store.is_playing_now(t0 + Duration::from_millis(100)));
        assert!(!store.is_playing_now(t0 + Duration::from_secs(2)));

        let s1 = store.push_transcript(t0, t0, 1200, 0.12, "把 Q3 预算改成 15 万".into());
        let s2 = store.push_transcript(t0, t0, 900, 0.11, "今天下午三点前发掉".into());
        assert_eq!(s1.seq, 1);
        assert_eq!(s2.seq, 2);

        let all = store.poll_since(0, None);
        assert_eq!(all.len(), 2);
        let only_new = store.poll_since(1, None);
        assert_eq!(only_new.len(), 1);
        assert_eq!(only_new[0].text, "今天下午三点前发掉");
        assert!(store.poll_since(2, None).is_empty());

        let wav_pcm = store.tail_pcm_s16le(2);
        assert_eq!(wav_pcm.len(), SAMPLE_RATE * 2 * 2);
    }

    #[test]
    fn loopback_drain_available_preserves_contiguous_samples() {
        let lr = LoopbackReference::new();
        let (empty, idle) = lr.drain_available();
        assert!(empty.is_empty());
        assert!(idle);

        let chunk_a: Vec<f32> = (0..752).map(|i| i as f32 * 0.001).collect();
        let chunk_b: Vec<f32> = (752..1200).map(|i| i as f32 * 0.001).collect();
        lr.push_samples(&chunk_a);
        lr.push_samples(&chunk_b);

        let (drained, idle2) = lr.drain_available();
        assert!(!idle2);
        assert_eq!(drained.len(), 1200);
        assert!((drained[751] - 0.751).abs() < 1e-5);
        assert!((drained[1199] - 1.199).abs() < 1e-5);
    }
}
