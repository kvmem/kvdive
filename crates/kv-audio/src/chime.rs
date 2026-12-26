//! Ultra-subtle procedural macOS/AirPods-inspired glass chimes (pure math synthesis,
//! zero audio asset files, zero extra crate dependencies, completely non-blocking).

use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SOUND_ENABLED: AtomicBool = AtomicBool::new(true);
static CHIME_ECHO_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Temporarily suppress idle VAD speech-start detection for `duration_ms` so acoustic
/// feedback from our own chime playback over desktop speakers cannot self-trigger listening.
pub fn mark_chime_echo_guard(duration_ms: u64) {
    let target = now_epoch_ms().saturating_add(duration_ms);
    let _ = CHIME_ECHO_UNTIL_MS.fetch_max(target, Ordering::SeqCst);
}

/// Returns true while a recently played chime may still be decaying in the room microphone.
pub fn is_chime_echo_guard_active() -> bool {
    now_epoch_ms() < CHIME_ECHO_UNTIL_MS.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChimeKind {
    /// Soft 75ms crystalline droplet ping when voice listening starts.
    ListenStart,
    /// Gentle 145ms rising two-note crystal interval when a turn finishes.
    Done,
    /// Muted warm double-tap when a high-risk confirmation card appears.
    Alert,
}

/// Initialize global sound preference from `DIVE_SOUND` (`0` / `false` disables chimes).
pub fn init_sound_from_env() {
    if let Ok(v) = std::env::var("DIVE_SOUND") {
        let low = v.trim().to_ascii_lowercase();
        if low == "0" || low == "false" || low == "off" {
            SOUND_ENABLED.store(false, Ordering::SeqCst);
        }
    }
}

pub fn set_sound_enabled(enabled: bool) {
    SOUND_ENABLED.store(enabled, Ordering::SeqCst);
}

pub fn is_sound_enabled() -> bool {
    SOUND_ENABLED.load(Ordering::Relaxed)
}

/// Synthesize mono floating-point PCM (`-1.0..1.0`) for a gentle, non-intrusive glass chime.
pub fn synthesize_chime(kind: ChimeKind, sample_rate: u32) -> Vec<f32> {
    let sr = sample_rate.max(8000) as f32;
    let tone = |out: &mut [f32], start_s: f32, dur_s: f32, freq: f32, gain: f32| {
        let i0 = (start_s * sr) as usize;
        let len = (dur_s * sr) as usize;
        for i in 0..len {
            let idx = i0 + i;
            if idx >= out.len() {
                break;
            }
            let t = i as f32 / sr;
            // Smooth 6ms raised-cosine attack + natural exponential glass decay
            let attack = (t / 0.006).min(1.0);
            let env = (0.5 - 0.5 * (PI * attack).cos()) * (-t / (dur_s * 0.34)).exp();
            let s = (2.0 * PI * freq * t).sin() + 0.18 * (2.0 * PI * (freq * 2.0) * t).sin();
            out[idx] = (out[idx] + s * env * gain).clamp(-0.95, 0.95);
        }
    };

    match kind {
        ChimeKind::ListenStart => {
            let mut buf = vec![0.0f32; (0.095 * sr) as usize];
            tone(&mut buf, 0.0, 0.090, 587.33, 0.095); // D5 soft glass droplet
            buf
        }
        ChimeKind::Done => {
            let mut buf = vec![0.0f32; (0.190 * sr) as usize];
            tone(&mut buf, 0.0, 0.095, 523.25, 0.080); // C5
            tone(&mut buf, 0.055, 0.130, 659.25, 0.088); // E5 gentle lift
            buf
        }
        ChimeKind::Alert => {
            let mut buf = vec![0.0f32; (0.210 * sr) as usize];
            tone(&mut buf, 0.0, 0.075, 440.0, 0.095); // A4
            tone(&mut buf, 0.095, 0.095, 440.0, 0.085); // soft double-tap
            buf
        }
    }
}

/// Play a subtle chime asynchronously on a detached thread; silently no-ops if muted,
/// disabled via `DIVE_SOUND=0`, or no audio output device exists.
pub fn play_chime_async(kind: ChimeKind) {
    if !is_sound_enabled() {
        return;
    }
    // Acoustic echo guard: tone duration + ~150 ms room decay prevents open speakers
    // from re-triggering Silero VAD when the chime finishes.
    let guard_ms = match kind {
        ChimeKind::ListenStart => 220,
        ChimeKind::Done => 340,
        ChimeKind::Alert => 360,
    };
    mark_chime_echo_guard(guard_ms);
    let _ = std::thread::Builder::new()
        .name("kv-chime".into())
        .spawn(move || {
            let _ = std::panic::catch_unwind(|| {
                play_chime_blocking(kind);
            });
        });
}

#[cfg(not(target_os = "linux"))]
fn play_chime_blocking(kind: ChimeKind) {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        return;
    };
    let Ok(cfg) = device.default_output_config() else {
        return;
    };
    let sr = cfg.sample_rate();
    let channels = cfg.channels() as usize;
    let mono = synthesize_chime(kind, sr);
    let dur_ms = ((mono.len() as f32 / sr.max(1) as f32) * 1000.0) as u64 + 60;
    let mut pos = 0usize;

    let stream = match cfg.sample_format() {
        cpal::SampleFormat::F32 => device.build_output_stream(
            cfg.into(),
            move |data: &mut [f32], _| {
                for frame in data.chunks_mut(channels.max(1)) {
                    let s = mono.get(pos).copied().unwrap_or(0.0);
                    pos = pos.saturating_add(1);
                    for sample in frame.iter_mut() {
                        *sample = s;
                    }
                }
            },
            |_| {},
            None,
        ),
        cpal::SampleFormat::I16 => device.build_output_stream(
            cfg.into(),
            move |data: &mut [i16], _| {
                for frame in data.chunks_mut(channels.max(1)) {
                    let s = (mono.get(pos).copied().unwrap_or(0.0) * 32767.0) as i16;
                    pos = pos.saturating_add(1);
                    for sample in frame.iter_mut() {
                        *sample = s;
                    }
                }
            },
            |_| {},
            None,
        ),
        _ => return,
    };

    if let Ok(s) = stream {
        if s.play().is_ok() {
            std::thread::sleep(std::time::Duration::from_millis(dur_ms));
        }
    }
}

#[cfg(target_os = "linux")]
fn play_chime_blocking(kind: ChimeKind) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let sr = 24000u32;
    let mono = synthesize_chime(kind, sr);
    let mut bytes = Vec::with_capacity(mono.len() * 2);
    for s in mono {
        let v = (s * 32767.0).clamp(-32768.0, 32767.0) as i16;
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    let try_cmd = |prog: &str, args: &[&str]| -> bool {
        let Ok(mut child) = Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&bytes);
        }
        let _ = child.wait();
        true
    };
    if !try_cmd(
        "paplay",
        &[
            "--raw",
            "--format=s16le",
            "--rate=24000",
            "--channels=1",
            "--client-name=KV-Dive",
        ],
    ) {
        let _ = try_cmd("aplay", &["-q", "-f", "S16_LE", "-r", "24000", "-c", "1"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesize_chimes_stay_bounded_and_non_empty() {
        for kind in [ChimeKind::ListenStart, ChimeKind::Done, ChimeKind::Alert] {
            let buf = synthesize_chime(kind, 24000);
            assert!(buf.len() >= 1000);
            let peak = buf.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
            assert!(peak > 0.02 && peak < 0.35, "chime peak out of gentle range: {peak}");
        }
    }

    #[test]
    fn chime_echo_guard_activates_and_expires() {
        CHIME_ECHO_UNTIL_MS.store(0, Ordering::SeqCst);
        assert!(!is_chime_echo_guard_active());
        mark_chime_echo_guard(80);
        assert!(is_chime_echo_guard_active());
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!is_chime_echo_guard_active());
    }
}
