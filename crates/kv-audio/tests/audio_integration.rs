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
