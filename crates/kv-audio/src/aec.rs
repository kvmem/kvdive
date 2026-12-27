//! Pure-Rust acoustic echo cancellation (delay-aligned NLMS) + residual echo suppression
//! driven by an OS speaker-loopback reference stream (WASAPI loopback on Windows,
//! PulseAudio/PipeWire `<default_sink>.monitor` on Linux).
//!
//! Design goals:
//! - Zero external C/C++ libraries or extra crate dependencies.
//! - Zero impact when system speakers are silent (instant bypass after a short reverb hangover).
//! - Suppresses speaker-to-mic bleed (videos, meetings, podcasts, music) so Silero VAD does not
//!   wake on computer playback, while preserving near-field human speech (double-talk) so users
//!   can still say "停 / 暂停 / 结束语音" over playing audio.

use std::collections::VecDeque;

/// 16 kHz mono frame size matching Silero VAD (`UtteranceDetector`).
pub const AEC_FRAME_SAMPLES: usize = 512;
const REF_HIST_LEN: usize = 3584; // 224 ms reference history at 16 kHz
const FILTER_TAPS: usize = 512; // 32 ms linear acoustic tail
const DECIM: usize = 4; // 4 kHz coarse delay search (0.25 ms resolution)
const MAX_DELAY_SAMPLES: usize = 2400; // up to 150 ms speaker->mic path delay
const PLAYBACK_ACTIVE_RMS: f32 = 0.003;
const PLAYBACK_HANGOVER_FRAMES: usize = 10; // ~320 ms room reverberation hangover

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoSuppressMode {
    /// Delay-aligned NLMS cancellation + calibrated residual echo gate (recommended default).
    Aec,
    /// Stricter playback suppression: runs NLMS and requires stronger near-field voice
    /// dominance during speaker playback (useful in loud conference/video rooms).
    Gate,
    /// Disabled (pass-through, e.g., when using headphones).
    Off,
}

impl EchoSuppressMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aec => "aec",
            Self::Gate => "gate",
            Self::Off => "off",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "none" | "disable" | "disabled" => Self::Off,
            "gate" | "strict" | "duck" => Self::Gate,
            _ => Self::Aec,
        }
    }

    pub fn from_env() -> Self {
        std::env::var("DIVE_ECHO_SUPPRESS")
            .ok()
            .map(|v| Self::from_str_lossy(&v))
            .unwrap_or(Self::Aec)
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Aec => 0,
            Self::Gate => 1,
            Self::Off => 2,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Gate,
            2 => Self::Off,
            _ => Self::Aec,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AecFrameStats {
    pub playback_active: bool,
    pub suppressed: bool,
    pub double_talk: bool,
    pub est_delay_samples: usize,
    pub max_corr: f32,
    pub mic_rms: f32,
    pub ref_rms: f32,
    pub out_rms: f32,
}

pub struct EchoCanceller {
    mode: EchoSuppressMode,
    /// Sliding 16 kHz far-end reference buffer (newest samples at the back).
    ref_hist: Vec<f32>,
    /// NLMS adaptive FIR weights modeling speaker -> room -> mic path.
    weights: Vec<f32>,
    /// Estimated acoustic lag (samples) from far-end reference to mic capture.
    est_delay: usize,
    /// Smoothed estimate of the linear+nonlinear echo coupling gain (`mic_rms / ref_rms`).
    coupling_gain: f32,
    /// Frames remaining after playback stops to absorb room reverberation tail.
    hangover_frames: usize,
    /// Short sliding window of (mic_rms, ref_rms) for non-linear envelope correlation.
    env_hist: VecDeque<(f32, f32)>,
    /// Consecutive double-talk frames (prevents single-frame spikes from triggering falsely).
    dt_streak: usize,
}

impl Default for EchoCanceller {
    fn default() -> Self {
        Self::new(EchoSuppressMode::Aec)
    }
}

impl EchoCanceller {
    pub fn new(mode: EchoSuppressMode) -> Self {
        Self {
            mode,
            ref_hist: vec![0.0; REF_HIST_LEN],
            weights: vec![0.0; FILTER_TAPS],
            est_delay: 320, // 20 ms typical laptop acoustic + buffer latency
            coupling_gain: 0.45,
            hangover_frames: 0,
            env_hist: VecDeque::with_capacity(24),
            dt_streak: 0,
        }
    }

    pub fn mode(&self) -> EchoSuppressMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: EchoSuppressMode) {
        if self.mode != mode {
            self.mode = mode;
            if mode == EchoSuppressMode::Off {
                self.reset_state();
            }
        }
    }

    pub fn reset_state(&mut self) {
        self.weights.fill(0.0);
        self.hangover_frames = 0;
        self.env_hist.clear();
        self.dt_streak = 0;
    }

    /// Process one 512-sample (32 ms @ 16 kHz) mic PCM frame (`s16le`) against `ref_samples`
    /// (`f32` in `-1.0..1.0`, newest samples at the end). Returns cleaned `s16le` bytes of equal
    /// length plus diagnostic frame statistics.
    pub fn process_pcm_i16(&mut self, mic_pcm: &[u8], ref_samples: &[f32]) -> (Vec<u8>, AecFrameStats) {
        let n = mic_pcm.len() / 2;
        if n == 0 || self.mode == EchoSuppressMode::Off {
            let rms = pcm_i16_rms(mic_pcm);
            return (
                mic_pcm.to_vec(),
                AecFrameStats {
                    playback_active: false,
                    suppressed: false,
                    double_talk: false,
                    est_delay_samples: self.est_delay,
                    max_corr: 0.0,
                    mic_rms: rms,
                    ref_rms: 0.0,
                    out_rms: rms,
                },
            );
        }

        let mut mic_f = Vec::with_capacity(n);
        for i in 0..n {
            mic_f.push(i16::from_le_bytes([mic_pcm[2 * i], mic_pcm[2 * i + 1]]) as f32 / 32768.0);
        }
        let mut out_f = vec![0.0f32; n];
        let stats = self.process_f32(&mic_f, ref_samples, &mut out_f);

        let mut out_pcm = Vec::with_capacity(mic_pcm.len());
        for &s in &out_f {
            let v = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            out_pcm.extend_from_slice(&v.to_le_bytes());
        }
        if mic_pcm.len() % 2 == 1 {
            out_pcm.push(0);
        }
        (out_pcm, stats)
    }

    /// Process one `f32` frame (`mic.len() == out.len()`) against far-end `ref_samples`.
    pub fn process_f32(&mut self, mic: &[f32], ref_samples: &[f32], out: &mut [f32]) -> AecFrameStats {
        let n = mic.len().min(out.len());
        if n == 0 {
            return AecFrameStats {
                playback_active: false,
                suppressed: false,
                double_talk: false,
                est_delay_samples: self.est_delay,
                max_corr: 0.0,
                mic_rms: 0.0,
                ref_rms: 0.0,
                out_rms: 0.0,
            };
        }

        // Slide reference history by `n` samples (zero-pad if fewer reference samples arrived).
        let shift = n.min(REF_HIST_LEN);
        self.ref_hist.copy_within(shift.., 0);
        let dst_start = REF_HIST_LEN - shift;
        if ref_samples.len() >= shift {
            let src_start = ref_samples.len() - shift;
            self.ref_hist[dst_start..].copy_from_slice(&ref_samples[src_start..]);
        } else {
            let pad = shift - ref_samples.len();
            self.ref_hist[dst_start..dst_start + pad].fill(0.0);
            self.ref_hist[dst_start + pad..].copy_from_slice(ref_samples);
        }

        let mic_rms = slice_rms(&mic[..n]);
        // Evaluate far-end activity over the last ~128 ms so delayed room reflections stay covered.
        let recent_ref_len = (n * 4).min(REF_HIST_LEN);
        let ref_rms = slice_rms(&self.ref_hist[REF_HIST_LEN - recent_ref_len..]);
        let cur_ref_rms = slice_rms(&self.ref_hist[REF_HIST_LEN - shift..]);

        if self.mode == EchoSuppressMode::Off {
            out[..n].copy_from_slice(&mic[..n]);
            return AecFrameStats {
                playback_active: false,
                suppressed: false,
                double_talk: false,
                est_delay_samples: self.est_delay,
                max_corr: 0.0,
                mic_rms,
                ref_rms,
                out_rms: mic_rms,
            };
        }

        if ref_rms >= PLAYBACK_ACTIVE_RMS {
            self.hangover_frames = PLAYBACK_HANGOVER_FRAMES;
        } else if self.hangover_frames > 0 {
            self.hangover_frames -= 1;
        }

        let playback_active = ref_rms >= PLAYBACK_ACTIVE_RMS || self.hangover_frames > 0;
        if !playback_active {
            // Speakers silent: pass mic untouched for zero quality or CPU impact.
            out[..n].copy_from_slice(&mic[..n]);
            self.dt_streak = 0;
            return AecFrameStats {
                playback_active: false,
                suppressed: false,
                double_talk: false,
                est_delay_samples: self.est_delay,
                max_corr: 0.0,
                mic_rms,
                ref_rms,
                out_rms: mic_rms,
            };
        }

        // Track short-term energy envelope history for non-linear echo detection.
        if self.env_hist.len() >= 18 {
            self.env_hist.pop_front();
        }
        self.env_hist.push_back((mic_rms, cur_ref_rms.max(ref_rms * 0.5)));

        // Step 1: Coarse 4x-decimated cross-correlation to track speaker -> mic acoustic lag.
        let (best_lag, max_corr) = self.estimate_lag_and_corr(&mic[..n]);
        if max_corr >= 0.28 {
            // Smooth lag tracking (snap immediately if correlation is strong and lag jumped).
            let diff = best_lag.abs_diff(self.est_delay);
            if diff > 48 && max_corr >= 0.42 {
                self.est_delay = best_lag;
                // Re-centering a large lag shift invalidates old tap positions.
                self.weights.fill(0.0);
            } else if diff <= 48 {
                self.est_delay = ((self.est_delay * 3 + best_lag) / 4).min(MAX_DELAY_SAMPLES);
            }
        }

        // Align tap 0 slightly ahead of estimated peak so early reflections + jitter sit inside
        // the 512-tap (32 ms) FIR window.
        let delay_base = self
            .est_delay
            .saturating_sub(32)
            .min(REF_HIST_LEN - FILTER_TAPS - n);

        // Step 2: Dry-run linear prediction first to estimate residual energy & double-talk.
        let mut pred_sq = 0.0f64;
        let mut err_sq = 0.0f64;
        for i in 0..n {
            let base = REF_HIST_LEN - n + i - delay_base;
            let mut y = 0.0f32;
            for k in 0..FILTER_TAPS {
                y += self.weights[k] * self.ref_hist[base - k];
            }
            let e = mic[i] - y;
            out[i] = e;
            pred_sq += (y as f64) * (y as f64);
            err_sq += (e as f64) * (e as f64);
        }
        let pred_rms = (pred_sq / n as f64).sqrt() as f32;
        let pre_err_rms = (err_sq / n as f64).sqrt() as f32;

        // Estimate whether a near-field user is speaking simultaneously (double-talk).
        let expected_echo_rms = (self.coupling_gain * ref_rms).max(0.008);
        let env_corr = self.envelope_correlation();
        let strong_uncorrelated_voice =
            pre_err_rms > expected_echo_rms * 1.45 && pre_err_rms > 0.022 && max_corr < 0.62;
        let double_talk = strong_uncorrelated_voice
            || (pre_err_rms > pred_rms * 1.35 && pre_err_rms > expected_echo_rms * 1.25 && pre_err_rms > 0.025);

        if double_talk {
            self.dt_streak = self.dt_streak.saturating_add(1);
        } else {
            self.dt_streak = 0;
        }

        // Step 3: NLMS adaptive filter update (fast convergence on pure echo, frozen/slow on double-talk).
        let mu = if double_talk {
            0.0 // Freeze weights during double-talk so human voice is never cancelled.
        } else if max_corr >= 0.25 {
            0.45
        } else {
            0.22
        };

        if mu > 0.0 {
            let mut err2_sq = 0.0f64;
            for i in 0..n {
                let base = REF_HIST_LEN - n + i - delay_base;
                let mut y = 0.0f32;
                let mut norm = 1e-4f32;
                for k in 0..FILTER_TAPS {
                    let xk = self.ref_hist[base - k];
                    y += self.weights[k] * xk;
                    norm += xk * xk;
                }
                let e = mic[i] - y;
                out[i] = e;
                err2_sq += (e as f64) * (e as f64);
                let step = (mu * e) / norm;
                for k in 0..FILTER_TAPS {
                    let xk = self.ref_hist[base - k];
                    self.weights[k] = (self.weights[k] * 0.99998 + step * xk).clamp(-4.0, 4.0);
                }
            }
            let post_err_rms = (err2_sq / n as f64).sqrt() as f32;
            // Update slow acoustic coupling gain tracker only during echo-only frames.
            if ref_rms > 0.01 && mic_rms > 0.004 {
                let instant_gain = (mic_rms / ref_rms).clamp(0.05, 2.5);
                self.coupling_gain = self.coupling_gain * 0.94 + instant_gain * 0.06;
            }
            let erle = mic_rms / (post_err_rms + 1e-6);
            return self.apply_residual_gate(
                out,
                n,
                mic_rms,
                ref_rms,
                post_err_rms,
                erle,
                max_corr,
                env_corr,
                false,
            );
        }

        let erle = mic_rms / (pre_err_rms + 1e-6);
        self.apply_residual_gate(
            out,
            n,
            mic_rms,
            ref_rms,
            pre_err_rms,
            erle,
            max_corr,
            env_corr,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_residual_gate(
        &self,
        out: &mut [f32],
        n: usize,
        mic_rms: f32,
        ref_rms: f32,
        err_rms: f32,
        erle: f32,
        max_corr: f32,
        env_corr: f32,
        double_talk: bool,
    ) -> AecFrameStats {
        let expected_echo = (self.coupling_gain * ref_rms).max(0.008);

        let suppress = match self.mode {
            EchoSuppressMode::Off => false,
            EchoSuppressMode::Gate => {
                // Aggressive gate during speaker playback: pass only clear near-field double-talk.
                !(double_talk && err_rms > expected_echo * 1.35 && err_rms > 0.028)
            }
            EchoSuppressMode::Aec => {
                if double_talk && (self.dt_streak >= 1 && err_rms > expected_echo * 1.25) {
                    false
                } else {
                    // Suppress frame if any strong echo signature is present and residual does not
                    // clearly exceed the expected room-echo floor:
                    // 1) Linear NLMS reduced energy significantly (ERLE >= 1.45) or strong waveform corr.
                    // 2) Residual sits under the expected echo floor while playback is active.
                    // 3) Envelope tightly follows speaker playback (catches non-linear speaker distortion).
                    let linear_echo = (max_corr >= 0.28 || erle >= 1.45)
                        && err_rms < expected_echo * 1.15;
                    let low_residual_under_playback =
                        err_rms < expected_echo * 0.85 || err_rms < 0.014;
                    let envelope_echo = env_corr >= 0.55 && err_rms < expected_echo * 1.20;
                    linear_echo || low_residual_under_playback || envelope_echo
                }
            }
        };

        let out_rms = if suppress {
            out[..n].fill(0.0);
            0.0
        } else {
            err_rms
        };

        AecFrameStats {
            playback_active: true,
            suppressed: suppress,
            double_talk,
            est_delay_samples: self.est_delay,
            max_corr,
            mic_rms,
            ref_rms,
            out_rms,
        }
    }

    fn estimate_lag_and_corr(&self, mic: &[f32]) -> (usize, f32) {
        let m_len = mic.len() / DECIM;
        if m_len < 16 {
            return (self.est_delay, 0.0);
        }
        let mut m_dec = [0.0f32; AEC_FRAME_SAMPLES / DECIM];
        let mut m_energy = 0.0f32;
        for (i, dst) in m_dec.iter_mut().enumerate().take(m_len) {
            let base = i * DECIM;
            let v = 0.25 * (mic[base] + mic[base + 1] + mic[base + 2] + mic[base + 3]);
            *dst = v;
            m_energy += v * v;
        }
        if m_energy < 1e-6 {
            return (self.est_delay, 0.0);
        }
        let h_len = REF_HIST_LEN / DECIM;
        let mut r_dec = [0.0f32; REF_HIST_LEN / DECIM];
        for (i, dst) in r_dec.iter_mut().enumerate().take(h_len) {
            let base = i * DECIM;
            *dst = 0.25
                * (self.ref_hist[base]
                    + self.ref_hist[base + 1]
                    + self.ref_hist[base + 2]
                    + self.ref_hist[base + 3]);
        }

        let max_lag_d = (MAX_DELAY_SAMPLES / DECIM).min(h_len.saturating_sub(m_len + 1));
        let mut best_lag_d = self.est_delay / DECIM;
        let mut best_corr = 0.0f32;

        for lag in 0..=max_lag_d {
            let start = h_len - m_len - lag;
            let mut dot = 0.0f32;
            let mut r_energy = 0.0f32;
            for i in 0..m_len {
                let rv = r_dec[start + i];
                dot += m_dec[i] * rv;
                r_energy += rv * rv;
            }
            if r_energy < 1e-6 {
                continue;
            }
            let corr = dot.abs() / (m_energy * r_energy).sqrt();
            if corr > best_corr {
                best_corr = corr;
                best_lag_d = lag;
            }
        }
        (best_lag_d * DECIM, best_corr)
    }

    fn envelope_correlation(&self) -> f32 {
        let len = self.env_hist.len();
        if len < 6 {
            return 0.0;
        }
        let mut mean_m = 0.0f32;
        let mut mean_r = 0.0f32;
        for &(m, r) in &self.env_hist {
            mean_m += m;
            mean_r += r;
        }
        mean_m /= len as f32;
        mean_r /= len as f32;
        let mut cov = 0.0f32;
        let mut var_m = 0.0f32;
        let mut var_r = 0.0f32;
        for &(m, r) in &self.env_hist {
            let dm = m - mean_m;
            let dr = r - mean_r;
            cov += dm * dr;
            var_m += dm * dm;
            var_r += dr * dr;
        }
        if var_m < 1e-9 || var_r < 1e-9 {
            return 0.0;
        }
        (cov / (var_m * var_r).sqrt()).clamp(-1.0, 1.0)
    }
}

pub fn slice_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

pub fn pcm_i16_rms(pcm: &[u8]) -> f32 {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    /// Deterministic multi-formant speech-like test signal (varying pitch + syllables).
    fn synth_speech_like(total_samples: usize, seed_phase: f32, amp: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(total_samples);
        for i in 0..total_samples {
            let t = i as f32 / 16000.0;
            // Syllable envelope at ~3.5 Hz
            let env = (0.55 + 0.45 * (2.0 * PI * 3.5 * t + seed_phase).sin()).max(0.0);
            // Rich harmonic + pseudo-noise spectrum so correlation is unambiguous
            let f0 = 145.0 + 35.0 * (2.0 * PI * 1.7 * t + seed_phase).sin();
            let v = (2.0 * PI * f0 * t).sin() * 0.45
                + (2.0 * PI * (f0 * 2.13) * t + 0.7).sin() * 0.30
                + (2.0 * PI * (f0 * 3.47) * t + 1.3).sin() * 0.18
                + (2.0 * PI * (f0 * 5.19) * t + 2.1).sin() * 0.07;
            out.push((v * env * amp).clamp(-0.95, 0.95));
        }
        out
    }

    /// Simulate laptop speaker -> room -> mic acoustic coupling (delay + 3-tap reflection).
    fn simulate_room_echo(far_end: &[f32], delay: usize) -> Vec<f32> {
        let mut mic = vec![0.0f32; far_end.len()];
        for i in 0..far_end.len() {
            let mut s = 0.0f32;
            if i >= delay {
                s += 0.42 * far_end[i - delay];
            }
            if i >= delay + 37 {
                s += 0.16 * far_end[i - delay - 37];
            }
            if i >= delay + 109 {
                s += 0.07 * far_end[i - delay - 109];
            }
            mic[i] = s;
        }
        mic
    }

    #[test]
    fn suppresses_pure_speaker_bleed_with_delay_and_reverb() {
        let total = AEC_FRAME_SAMPLES * 45; // 1.44s of continuous speaker playback
        let far = synth_speech_like(total, 0.2, 0.55);
        let mic = simulate_room_echo(&far, 420); // 26.25 ms acoustic delay

        let mut aec = EchoCanceller::new(EchoSuppressMode::Aec);
        let mut suppressed_after_warmup = 0usize;
        let mut active_frames = 0usize;
        let mut out = vec![0.0f32; AEC_FRAME_SAMPLES];

        for frame_idx in 0..45 {
            let s = frame_idx * AEC_FRAME_SAMPLES;
            let stats = aec.process_f32(
                &mic[s..s + AEC_FRAME_SAMPLES],
                &far[s..s + AEC_FRAME_SAMPLES],
                &mut out,
            );
            if frame_idx >= 6 {
                active_frames += 1;
                if stats.suppressed || stats.out_rms < 0.015 {
                    suppressed_after_warmup += 1;
                }
            }
        }
        assert!(
            suppressed_after_warmup >= active_frames - 1,
            "expected speaker bleed to be suppressed ({}/{})",
            suppressed_after_warmup,
            active_frames
        );
        assert!(
            aec.est_delay.abs_diff(420) <= 64,
            "delay tracker missed 420 samples, got {}",
            aec.est_delay
        );
    }

    #[test]
    fn preserves_near_field_user_speech_during_double_talk() {
        let total = AEC_FRAME_SAMPLES * 50;
        let far = synth_speech_like(total, 0.0, 0.35);
        let echo = simulate_room_echo(&far, 360);
        // Near-field user speaks strongly in frames 25..42 with distinct frequencies
        let near = synth_speech_like(total, 2.3, 0.45);
        let mut mic = echo.clone();
        for i in (AEC_FRAME_SAMPLES * 25)..(AEC_FRAME_SAMPLES * 42) {
            mic[i] = (mic[i] + near[i]).clamp(-0.98, 0.98);
        }

        let mut aec = EchoCanceller::new(EchoSuppressMode::Aec);
        let mut out = vec![0.0f32; AEC_FRAME_SAMPLES];
        let mut echo_only_suppressed = 0usize;
        let mut double_talk_passed = 0usize;

        for frame_idx in 0..50 {
            let s = frame_idx * AEC_FRAME_SAMPLES;
            let stats = aec.process_f32(
                &mic[s..s + AEC_FRAME_SAMPLES],
                &far[s..s + AEC_FRAME_SAMPLES],
                &mut out,
            );
            if (8..24).contains(&frame_idx) && (stats.suppressed || stats.out_rms < 0.02) {
                echo_only_suppressed += 1;
            }
            if (27..41).contains(&frame_idx) && !stats.suppressed && stats.out_rms > 0.05 {
                double_talk_passed += 1;
            }
        }
        assert!(
            echo_only_suppressed >= 14,
            "echo-only frames should be suppressed: {}/16",
            echo_only_suppressed
        );
        assert!(
            double_talk_passed >= 10,
            "double-talk user voice must pass through: {}/14",
            double_talk_passed
        );
    }

    #[test]
    fn passes_mic_untouched_when_speakers_are_silent() {
        let near = synth_speech_like(AEC_FRAME_SAMPLES * 4, 1.1, 0.3);
        let silent_ref = vec![0.0f32; AEC_FRAME_SAMPLES];
        let mut aec = EchoCanceller::new(EchoSuppressMode::Aec);
        let mut out = vec![0.0f32; AEC_FRAME_SAMPLES];
        let stats = aec.process_f32(&near[..AEC_FRAME_SAMPLES], &silent_ref, &mut out);
        assert!(!stats.playback_active);
        assert!(!stats.suppressed);
        assert_eq!(&out[..], &near[..AEC_FRAME_SAMPLES]);
    }
}
