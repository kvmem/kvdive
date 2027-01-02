//! Native full-duplex MiniCPM-o 5.5 streaming mode (`--omni-duplex` and
//! deterministic `--omni-duplex-wav <PATH>`) wired directly into KV-Dive's
//! cross-platform `DesktopEngine` (preserving Hybrid safe file tools, `calc`,
//! `DIVE_READ_ONLY`, closed-loop click verification, pre-open GUI `undo`
//! snapshots, and pluggable slow-brain workers).

use anyhow::{anyhow, Context, Result};
use kv_audio::capture::spawn_mic_capture;
use kv_audio::{decode_wav_to_pcm16_16k, pcm_s16le_rms, start_audio_playback};
use kv_client::{
    decode_data_url_bytes, MiniCpmDuplexConfig, MiniCpmDuplexEvent, MiniCpmDuplexSession,
    MiniCpmDuplexUnit,
};
use kv_core::runtime::engine::DesktopEngine;
use kv_core::runtime::intent::is_fast_cancel_text;
use kv_core::types::DesktopBackend;
use serde::Serialize;
use serde_json::json;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const SAMPLES_PER_UNIT_16K: usize = 16_000;
const BARGE_IN_RMS_THRESHOLD: f32 = 0.018;
const DEFAULT_OMNI_WS_URL: &str = "ws://127.0.0.1:18080/backend";
const DEFAULT_OMNI_SCREEN_EDGE: u32 = 1280;

/// Resolve the configured MiniCPM-o native full-duplex WebSocket endpoint.
pub fn resolve_omni_ws_url() -> String {
    std::env::var("DIVE_OMNI_WS")
        .or_else(|_| std::env::var("MINICPM_OMNI_WS"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_OMNI_WS_URL.to_string())
}

/// Convert 16 kHz mono s16le PCM bytes into normalized `f32` samples (`-1.0..=1.0`).
pub(crate) fn pcm16_bytes_to_f32(pcm: &[u8]) -> Vec<f32> {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c) as f32 / 32768.0)
        .collect()
}

/// Extract an optional `[ACTION: ...]` directive emitted by the full-duplex
/// foreground model when it wants the desktop engine to act on screen.
pub(crate) fn extract_duplex_action_directive(reply: &str) -> Option<String> {
    let lower = reply.to_ascii_lowercase();
    let start = lower.find("[action:")?;
    let rest = &reply[start + "[action:".len()..];
    let end = rest.find(']').unwrap_or(rest.len());
    let cmd = rest[..end].trim();
    if cmd.is_empty() {
        None
    } else {
        Some(cmd.to_string())
    }
}

#[derive(Debug, Serialize)]
pub struct OmniDuplexUnitReport {
    pub unit: usize,
    pub elapsed_ms: u64,
    pub audio_samples: usize,
    pub attached_screen: bool,
    pub force_listen: bool,
    pub is_listen: bool,
    pub reason: String,
    pub text: String,
    pub audio_wav_bytes: usize,
}

#[derive(Debug, Serialize)]
pub struct OmniDuplexWavReport {
    pub ok: bool,
    pub ws_url: String,
    pub session_id: String,
    pub connect_ms: u64,
    pub total_ms: u64,
    pub units_sent: usize,
    pub total_audio_wav_bytes: usize,
    pub reply_text: String,
    pub action_directive: Option<String>,
    pub units: Vec<OmniDuplexUnitReport>,
}

/// Stream a local WAV file (plus optional live desktop screenshot) into
/// `MiniCPM-o 5.5` over native full-duplex WebSocket `/backend`, verifying
/// 16 kHz audio streaming, optional screen streaming, 24 kHz Token2Wav output,
/// and optional `force_listen` barge-in handling deterministically.
pub async fn run_omni_duplex_wav_probe(
    wav_path: &Path,
    backend: Option<Arc<dyn DesktopBackend>>,
    headless: bool,
    barge_in_after_unit: Option<usize>,
) -> Result<OmniDuplexWavReport> {
    let raw_wav = std::fs::read(wav_path)
        .with_context(|| format!("Failed to read WAV file '{}'", wav_path.display()))?;
    let decoded = decode_wav_to_pcm16_16k(&raw_wav)
        .map_err(|e| anyhow!("Failed to decode WAV '{}': {}", wav_path.display(), e))?;
    let mut all_samples = pcm16_bytes_to_f32(&decoded.pcm16_16k);
    if all_samples.is_empty() {
        return Err(anyhow!("WAV '{}' contained zero audio samples", wav_path.display()));
    }

    // Pad with 2 seconds of trailing silence so full-duplex turn-taking can
    // complete speaking its response cleanly.
    all_samples.resize(all_samples.len() + SAMPLES_PER_UNIT_16K * 2, 0.0);

    let ws_url = resolve_omni_ws_url();
    let max_slices = std::env::var("DIVE_OMNI_SLICES")
        .ok()
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(2)
        .clamp(1, 9);
    let use_tts = std::env::var("DIVE_OMNI_TTS")
        .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
        .unwrap_or(true);

    let screen_jpeg = if !headless {
        if let Some(ref b) = backend {
            b.capture_screen(DEFAULT_OMNI_SCREEN_EDGE)
                .await
                .ok()
                .and_then(|cap| decode_data_url_bytes(&cap.image_data_url))
        } else {
            None
        }
    } else {
        None
    };

    let t_total = Instant::now();
    let t_conn = Instant::now();
    let cfg = MiniCpmDuplexConfig {
        ws_url: ws_url.clone(),
        use_tts,
        max_slice_nums: max_slices,
        ..Default::default()
    };
    let mut sess = MiniCpmDuplexSession::connect(&cfg).await?;
    let connect_ms = t_conn.elapsed().as_millis() as u64;
    let session_id = sess.session_id().to_string();

    let mut reports = Vec::new();
    let mut combined_text = String::new();
    let mut total_audio_bytes = 0usize;

    for (idx, chunk) in all_samples.chunks(SAMPLES_PER_UNIT_16K).enumerate() {
        let mut unit_audio = chunk.to_vec();
        if unit_audio.len() < SAMPLES_PER_UNIT_16K {
            unit_audio.resize(SAMPLES_PER_UNIT_16K, 0.0);
        }
        let attach_frame = idx == 0 && screen_jpeg.is_some();
        let force_listen = barge_in_after_unit.is_some_and(|u| idx >= u);
        let t_unit = Instant::now();
        sess.send_unit(&MiniCpmDuplexUnit {
            input_id: format!("wav-u{}", idx),
            audio_f32_16k: unit_audio,
            frame_jpeg: if attach_frame {
                screen_jpeg.clone()
            } else {
                None
            },
            max_slice_nums: if attach_frame { Some(max_slices) } else { None },
            force_listen,
        })
        .await?;

        let mut unit_text = String::new();
        let mut unit_audio_bytes = 0usize;
        let mut unit_reason = String::new();
        let mut unit_is_listen = true;

        loop {
            let ev = tokio::time::timeout(Duration::from_secs(45), sess.next_event())
                .await
                .map_err(|_| anyhow!("Timed out waiting for MiniCPM-o duplex unit {}", idx))??;
            match ev {
                Some(MiniCpmDuplexEvent::TextDelta(t)) => {
                    unit_text.push_str(&t);
                }
                Some(MiniCpmDuplexEvent::AudioWavDelta { data, .. }) => {
                    unit_audio_bytes += data.len();
                }
                Some(MiniCpmDuplexEvent::UnitDone {
                    text,
                    reason,
                    is_listen,
                }) => {
                    if unit_text.is_empty() && !text.trim().is_empty() && text.trim() != "<|listen|>"
                    {
                        unit_text = text;
                    }
                    unit_reason = reason;
                    unit_is_listen = is_listen;
                    break;
                }
                Some(MiniCpmDuplexEvent::SessionClosed { reason, message }) => {
                    return Err(anyhow!(
                        "MiniCPM-o closed session mid-stream ({}): {}",
                        reason,
                        message
                    ));
                }
                None => break,
                _ => {}
            }
        }

        if !unit_text.trim().is_empty() {
            if !combined_text.is_empty() {
                combined_text.push(' ');
            }
            combined_text.push_str(unit_text.trim());
        }
        total_audio_bytes += unit_audio_bytes;
        reports.push(OmniDuplexUnitReport {
            unit: idx,
            elapsed_ms: t_unit.elapsed().as_millis() as u64,
            audio_samples: SAMPLES_PER_UNIT_16K,
            attached_screen: attach_frame,
            force_listen,
            is_listen: unit_is_listen,
            reason: unit_reason,
            text: unit_text,
            audio_wav_bytes: unit_audio_bytes,
        });
    }

    sess.close().await;
    let action_directive = extract_duplex_action_directive(&combined_text);
    Ok(OmniDuplexWavReport {
        ok: true,
        ws_url,
        session_id,
        connect_ms,
        total_ms: t_total.elapsed().as_millis() as u64,
        units_sent: reports.len(),
        total_audio_wav_bytes: total_audio_bytes,
        reply_text: combined_text,
        action_directive,
        units: reports,
    })
}

/// Interactive native full-duplex MiniCPM-o 5.5 desktop mode (`--omni-duplex`):
/// streams 16 kHz microphone + adaptive desktop frames into `llama-omni-server`
/// `/backend`, plays 24 kHz Token2Wav speech replies, interrupts both playback
/// and active GUI execution instantly on barge-in, and routes desktop tasks to
/// KV-Dive's full `DesktopEngine`.
pub async fn run_omni_duplex_mode(
    engine: Arc<DesktopEngine>,
    backend: Arc<dyn DesktopBackend>,
    headless: bool,
    input_device: Option<String>,
) -> Result<()> {
    let ws_url = resolve_omni_ws_url();
    let max_slices = std::env::var("DIVE_OMNI_SLICES")
        .ok()
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(2)
        .clamp(1, 9);
    let use_tts = std::env::var("DIVE_OMNI_TTS")
        .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
        .unwrap_or(true);
    let screen_every_n_units = std::env::var("DIVE_OMNI_SCREEN_STRIDE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(3)
        .max(1);

    println!("=== KV-Dive Native Full-Duplex Mode (MiniCPM-o 5.5) ===");
    println!("  WS endpoint : {}", ws_url);
    println!("  Planner     : {} ({})", engine.current_kvmem_url(), engine.current_model());
    println!(
        "  Audio output: {}",
        if use_tts {
            "MiniCPM-o 24 kHz Token2Wav"
        } else {
            "Text only (DIVE_OMNI_TTS=0)"
        }
    );

    let cfg = MiniCpmDuplexConfig {
        ws_url: ws_url.clone(),
        use_tts,
        max_slice_nums: max_slices,
        ..Default::default()
    };
    let mut sess = MiniCpmDuplexSession::connect(&cfg).await?;
    println!("  Connected   : session_id={}", sess.session_id());
    println!("  Ready! Speak naturally or type commands in this terminal (Ctrl+C to exit).");

    let playback = if use_tts {
        Some(start_audio_playback())
    } else {
        None
    };

    let cancel = CancellationToken::new();
    let muted = Arc::new(AtomicBool::new(false));
    let (mic_tx, mut mic_rx) = mpsc::channel::<Vec<u8>>(64);
    let _mic_thread = spawn_mic_capture(
        input_device,
        muted.clone(),
        mic_tx,
        cancel.clone(),
        Arc::new(|name| {
            println!("  Microphone  : {}", name);
        }),
    );

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim().to_string();
            if !trimmed.is_empty() && cmd_tx.send(trimmed).is_err() {
                break;
            }
        }
    });

    let mut pcm_accum: Vec<u8> = Vec::with_capacity(SAMPLES_PER_UNIT_16K * 2 * 2);
    let mut unit_idx = 0usize;
    let mut active_task: Option<tokio::task::JoinHandle<()>> = None;
    let speaking = Arc::new(AtomicBool::new(false));

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("\nShutting down MiniCPM-o full-duplex session...");
                break;
            }
            Some(typed_cmd) = cmd_rx.recv() => {
                if let Some(ref pb) = playback {
                    pb.stop();
                }
                sess.reset_audio_stream_turn();
                if is_fast_cancel_text(&typed_cmd) {
                    let _ = engine.interrupt("omni_duplex_cancel").await;
                    if let Some(h) = active_task.take() {
                        h.abort();
                    }
                    println!("[stopped] Active desktop action cancelled.");
                } else {
                    if engine.is_busy().await {
                        let _ = engine.interrupt("omni_duplex_new_goal").await;
                    }
                    if let Some(h) = active_task.take() {
                        h.abort();
                    }
                    let eng = engine.clone();
                    active_task = Some(tokio::spawn(async move {
                        let out = eng.run(&typed_cmd).await;
                        if let Some(err) = out.error {
                            eprintln!("[desktop error] {}", err);
                        } else {
                            println!("[desktop done] {}", out.reply);
                        }
                    }));
                }
            }
            Some(pcm_chunk) = mic_rx.recv() => {
                let rms = pcm_s16le_rms(&pcm_chunk);
                if rms >= BARGE_IN_RMS_THRESHOLD {
                    if speaking.swap(false, Ordering::SeqCst) {
                        if let Some(ref pb) = playback {
                            pb.stop();
                        }
                        sess.reset_audio_stream_turn();
                    }
                    if engine.is_busy().await && !engine.is_soft_held() {
                        engine.set_soft_hold(true);
                        let _ = engine.on_speech_start().await;
                    }
                }
                pcm_accum.extend_from_slice(&pcm_chunk);
                if pcm_accum.len() < SAMPLES_PER_UNIT_16K * 2 {
                    continue;
                }
                let unit_bytes: Vec<u8> = pcm_accum.drain(..SAMPLES_PER_UNIT_16K * 2).collect();
                let unit_rms = pcm_s16le_rms(&unit_bytes);
                let audio_f32 = pcm16_bytes_to_f32(&unit_bytes);

                let frame_jpeg = if !headless && unit_idx.is_multiple_of(screen_every_n_units) {
                    backend
                        .capture_screen(DEFAULT_OMNI_SCREEN_EDGE)
                        .await
                        .ok()
                        .and_then(|cap| decode_data_url_bytes(&cap.image_data_url))
                } else {
                    None
                };

                let force_listen = unit_rms >= BARGE_IN_RMS_THRESHOLD && speaking.load(Ordering::SeqCst);
                let send_res = sess
                    .send_unit(&MiniCpmDuplexUnit {
                        input_id: format!("live-u{}", unit_idx),
                        audio_f32_16k: audio_f32,
                        frame_jpeg,
                        max_slice_nums: Some(max_slices),
                        force_listen,
                    })
                    .await;
                if let Err(e) = send_res {
                    eprintln!("[omni-duplex] send failed: {}", e);
                    break;
                }

                let mut unit_reply = String::new();
                let mut closed_by_server = false;
                loop {
                    match tokio::time::timeout(Duration::from_secs(30), sess.next_event()).await {
                        Ok(Ok(Some(MiniCpmDuplexEvent::TextDelta(t)))) => {
                            if !t.is_empty() {
                                print!("{}", t);
                                unit_reply.push_str(&t);
                            }
                        }
                        Ok(Ok(Some(MiniCpmDuplexEvent::AudioWavDelta { data, first }))) => {
                            speaking.store(true, Ordering::SeqCst);
                            if let Some(ref pb) = playback {
                                pb.push(data, first, false);
                            }
                        }
                        Ok(Ok(Some(MiniCpmDuplexEvent::SpokenEnd))) => {
                            speaking.store(false, Ordering::SeqCst);
                        }
                        Ok(Ok(Some(MiniCpmDuplexEvent::UnitDone { is_listen, .. }))) => {
                            if !is_listen {
                                speaking.store(false, Ordering::SeqCst);
                                if !unit_reply.trim().is_empty() {
                                    println!();
                                }
                            }
                            break;
                        }
                        Ok(Ok(Some(MiniCpmDuplexEvent::SessionClosed { reason, message }))) => {
                            eprintln!("[omni-duplex] server closed ({}): {}", reason, message);
                            closed_by_server = true;
                            break;
                        }
                        Ok(Ok(None)) => {
                            closed_by_server = true;
                            break;
                        }
                        Ok(Err(e)) => {
                            eprintln!("[omni-duplex] protocol error: {}", e);
                            closed_by_server = true;
                            break;
                        }
                        Err(_) => {
                            eprintln!("[omni-duplex] unit {} timed out", unit_idx);
                            break;
                        }
                        Ok(Ok(Some(_))) => {}
                    }
                }
                if closed_by_server {
                    break;
                }

                if engine.is_soft_held() && unit_rms < BARGE_IN_RMS_THRESHOLD {
                    engine.set_soft_hold(false);
                }
                if let Some(action_cmd) = extract_duplex_action_directive(&unit_reply) {
                    if is_fast_cancel_text(&action_cmd) {
                        let _ = engine.interrupt("omni_duplex_voice_stop").await;
                    } else {
                        if engine.is_busy().await {
                            let _ = engine.interrupt("omni_duplex_voice_redirect").await;
                        }
                        let eng = engine.clone();
                        active_task = Some(tokio::spawn(async move {
                            let out = eng.run(&action_cmd).await;
                            if let Some(err) = out.error {
                                eprintln!("[desktop error] {}", err);
                            } else {
                                println!("[desktop done] {}", out.reply);
                            }
                        }));
                    }
                }
                unit_idx += 1;
            }
        }
    }

    cancel.cancel();
    if let Some(ref pb) = playback {
        pb.stop();
    }
    if let Some(h) = active_task {
        h.abort();
    }
    let _ = engine.interrupt("omni_duplex_exit").await;
    sess.close().await;
    let _ = json!({"units": unit_idx});
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_action_directives_cleanly() {
        assert_eq!(
            extract_duplex_action_directive("好的，马上帮你打开。[ACTION: 打开计算器算一下 12*8]"),
            Some("打开计算器算一下 12*8".into())
        );
        assert_eq!(extract_duplex_action_directive("只是闲聊一下"), None);
        assert_eq!(extract_duplex_action_directive("[action:   ]"), None);
    }

    #[test]
    fn converts_pcm16_bytes_to_normalized_f32() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0i16.to_le_bytes());
        bytes.extend_from_slice(&16384i16.to_le_bytes());
        bytes.extend_from_slice(&(-32768i16).to_le_bytes());
        let samples = pcm16_bytes_to_f32(&bytes);
        assert_eq!(samples.len(), 3);
        assert!((samples[0] - 0.0).abs() < 1e-6);
        assert!((samples[1] - 0.5).abs() < 1e-4);
        assert!((samples[2] - (-1.0)).abs() < 1e-6);
    }
}
