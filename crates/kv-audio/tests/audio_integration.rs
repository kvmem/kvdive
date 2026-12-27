use kv_audio::aec::{EchoCanceller, EchoSuppressMode, AEC_FRAME_SAMPLES};
use kv_audio::asr::{clean_asr_text, encode_wav_pcm16_16k};
use kv_audio::vad::{UtteranceDetector, VadBackend, VadOutput, VadSegment};
use std::collections::VecDeque;

struct SimpleVad {
    min_silence_frames: usize,
    total: usize,
    in_speech: bool,
    start: usize,
    silence_run: usize,
    buf: Vec<f32>,
    queue: VecDeque<VadSegment>,
}

impl SimpleVad {
    fn new(min_silence_frames: usize) -> Self {
        Self {
            min_silence_frames,
            total: 0,
            in_speech: false,
            start: 0,
            silence_run: 0,
            buf: Vec::new(),
            queue: VecDeque::new(),
        }
    }
}

impl VadBackend for SimpleVad {
    fn accept_waveform(&mut self, samples: &[f32]) {
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        if rms > 0.08 {
            if !self.in_speech {
                self.in_speech = true;
                self.start = self.total;
                self.buf.clear();
            }
            self.silence_run = 0;
            self.buf.extend_from_slice(samples);
        } else if self.in_speech {
            self.buf.extend_from_slice(samples);
            self.silence_run += 1;
            if self.silence_run >= self.min_silence_frames {
                self.in_speech = false;
                self.queue.push_back(VadSegment {
                    start: self.start,
                    samples: std::mem::take(&mut self.buf),
                });
            }
        }
        self.total += samples.len();
    }
    fn is_detected(&self) -> bool {
        self.in_speech
    }
    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    fn pop_segment(&mut self) -> Option<VadSegment> {
        self.queue.pop_front()
    }
}

#[test]
fn vad_followup_utterance_receives_preroll_via_trailing_silence_walkback() {
    let mut det = UtteranceDetector::new(
        Some(Box::new(SimpleVad::new(3))),
        Box::new(SimpleVad::new(8)),
        128, // 4 frames pre-roll
        Some(384),
    );
    let quiet = vec![0u8; 1024];
    let loud: Vec<u8> = (0..512).flat_map(|_| (10000i16).to_le_bytes()).collect();

    let mut finals = Vec::new();
    // Utterance 1: 6 quiet + 4 loud + 8 quiet
    for _ in 0..6 {
        det.feed(&quiet);
    }
    for _ in 0..4 {
        det.feed(&loud);
    }
    for _ in 0..8 {
        for ev in det.feed(&quiet) {
            if let VadOutput::Final(b) = ev {
                finals.push(b);
            }
        }
    }
    // Utterance 2 right away (2 quiet frames later!): trailing-silence walkback ensures pre-roll still attaches!
    for _ in 0..2 {
        det.feed(&quiet);
    }
    for _ in 0..4 {
        det.feed(&loud);
    }
    for _ in 0..8 {
        for ev in det.feed(&quiet) {
            if let VadOutput::Final(b) = ev {
                finals.push(b);
            }
        }
    }
    assert_eq!(finals.len(), 2);
    // Both utterances must contain pre-roll frames (> 12 frames = 4 loud + 8 trailing quiet)
    assert!(finals[0].len() > 12 * 1024);
    assert!(finals[1].len() > 12 * 1024);
}

#[test]
fn wav_and_asr_text_cleaning_edge_cases() {
    assert_eq!(
        clean_asr_text("<asr_text>language Chinese 你好世界"),
        "你好世界"
    );
    assert_eq!(clean_asr_text("plain text"), "plain text");
    let wav = encode_wav_pcm16_16k(&vec![1u8; 3200]);
    assert_eq!(wav.len(), 3244);
    assert_eq!(
        u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]),
        16000
    );
    assert_eq!(
        u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]),
        3200
    );
}

#[test]
fn speaker_bleed_triggers_vad_without_aec_and_is_blocked_with_aec() {
    use std::f32::consts::PI;

    let frames = 50usize;
    let total = AEC_FRAME_SAMPLES * frames;
    let mut far = vec![0.0f32; total];
    // Frames 6..34 play rich speech-like audio over speakers, followed by silence to close VAD
    for (i, slot) in far
        .iter_mut()
        .enumerate()
        .take(AEC_FRAME_SAMPLES * 34)
        .skip(AEC_FRAME_SAMPLES * 6)
    {
        let t = i as f32 / 16000.0;
        let f0 = 155.0 + 30.0 * (2.0 * PI * 1.9 * t).sin();
        let env = 0.65 + 0.35 * (2.0 * PI * 3.2 * t).sin();
        *slot = ((2.0 * PI * f0 * t).sin() * 0.50
            + (2.0 * PI * (f0 * 2.17) * t + 0.5).sin() * 0.32
            + (2.0 * PI * (f0 * 3.41) * t + 1.1).sin() * 0.18)
            * env
            * 0.55;
    }
    // Simulate laptop speaker -> mic acoustic coupling (25 ms delay + 2 room reflections)
    let delay = 400usize;
    let mut mic_f = vec![0.0f32; total];
    for (i, slot) in mic_f.iter_mut().enumerate() {
        let mut s = 0.0f32;
        if i >= delay {
            s += 0.48 * far[i - delay];
        }
        if i >= delay + 41 {
            s += 0.14 * far[i - delay - 41];
        }
        *slot = s.clamp(-0.95, 0.95);
    }

    let to_pcm = |slice: &[f32]| -> Vec<u8> {
        let mut out = Vec::with_capacity(slice.len() * 2);
        for &s in slice {
            let v = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    };

    // 1. Reproduce bug with AEC disabled: speaker playback triggers VAD into a Final utterance!
    let mut det_off = UtteranceDetector::new(
        Some(Box::new(SimpleVad::new(3))),
        Box::new(SimpleVad::new(6)),
        64,
        None,
    );
    let mut aec_off = EchoCanceller::new(EchoSuppressMode::Off);
    let mut off_finals = 0usize;
    for f in 0..frames {
        let s = f * AEC_FRAME_SAMPLES;
        let pcm = to_pcm(&mic_f[s..s + AEC_FRAME_SAMPLES]);
        let (cleaned, _) = aec_off.process_pcm_i16(&pcm, &far[s..s + AEC_FRAME_SAMPLES]);
        for ev in det_off.feed(&cleaned) {
            if matches!(ev, VadOutput::Final(_)) {
                off_finals += 1;
            }
        }
    }
    assert!(
        off_finals >= 1,
        "expected raw speaker bleed to reproduce false VAD wake when AEC is Off"
    );

    // 2. Verify fix with AEC enabled: identical speaker bleed produces ZERO false VAD utterances!
    let mut det_on = UtteranceDetector::new(
        Some(Box::new(SimpleVad::new(3))),
        Box::new(SimpleVad::new(6)),
        64,
        None,
    );
    let mut aec_on = EchoCanceller::new(EchoSuppressMode::Aec);
    let mut on_finals = 0usize;
    for f in 0..frames {
        let s = f * AEC_FRAME_SAMPLES;
        let pcm = to_pcm(&mic_f[s..s + AEC_FRAME_SAMPLES]);
        let (cleaned, _) = aec_on.process_pcm_i16(&pcm, &far[s..s + AEC_FRAME_SAMPLES]);
        for ev in det_on.feed(&cleaned) {
            if matches!(ev, VadOutput::Final(_)) {
                on_finals += 1;
            }
        }
    }
    assert_eq!(
        on_finals, 0,
        "AEC must prevent speaker playback from triggering false voice commands"
    );
}

#[cfg(windows)]
#[test]
fn sherpa_native_dll_loads_sibling_ort_and_rejects_background_noise() {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let audio_dir = manifest.join("../../audio");
    if !audio_dir.join("silero_vad.onnx").is_file() {
        return;
    }
    let mut det = UtteranceDetector::from_sherpa(&audio_dir)
        .expect("SherpaLib must load sibling onnxruntime.dll without ORT version mismatch");
    // Feed 2 seconds of low-amplitude pseudo-random noise -> must emit 0 final utterances
    let mut seed: u64 = 4;
    let mut noise = Vec::with_capacity(64000);
    for _ in 0..32000 {
        seed = (seed * 16807) % 2147483647;
        let sample = (((seed as f64) / 2147483647.0 - 0.5) * 950.0).round() as i16;
        noise.extend_from_slice(&sample.to_le_bytes());
    }
    let mut finals = 0usize;
    for chunk in noise.chunks(1024) {
        for ev in det.feed(chunk) {
            if matches!(ev, VadOutput::Final(_)) {
                finals += 1;
            }
        }
    }
    assert_eq!(finals, 0, "low-level background noise must not trigger VAD");
}
