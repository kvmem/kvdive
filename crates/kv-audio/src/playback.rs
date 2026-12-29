//! Low-latency playback for streamed Qwen-Omni audio fragments.
//!
//! The decoder accepts streamed WAV fragments (including streaming headers whose
//! declared `data` chunk size exceeds the first fragment or uses `0xFFFFFFFF`)
//! and also tolerates raw signed-16 PCM fragments. Call [`AudioPlayback::stop`]
//! on barge-in, manual takeover, or emergency stop to flush buffered audio
//! immediately without leaving orphaned playback processes.

#[cfg(not(target_os = "linux"))]
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
#[cfg(not(target_os = "linux"))]
use std::sync::Mutex;
use std::thread;

#[derive(Clone)]
pub struct AudioPlayback {
    tx: mpsc::Sender<PlaybackCommand>,
    generation: Arc<AtomicU64>,
}

enum PlaybackCommand {
    Packet {
        generation: u64,
        data: Vec<u8>,
        first: bool,
        last: bool,
    },
    Stop,
}

pub fn start_audio_playback() -> AudioPlayback {
    let (tx, rx) = mpsc::channel::<PlaybackCommand>();
    let generation = Arc::new(AtomicU64::new(0));
    let worker_gen = Arc::clone(&generation);
    let _ = thread::Builder::new()
        .name("kv-omni-playback".into())
        .spawn(move || playback_worker(rx, worker_gen));
    AudioPlayback { tx, generation }
}

impl AudioPlayback {
    pub fn push(&self, data: Vec<u8>, first: bool, last: bool) {
        if !crate::is_sound_enabled() {
            return;
        }
        let generation = self.generation.load(Ordering::Acquire);
        let _ = self.tx.send(PlaybackCommand::Packet {
            generation,
            data,
            first,
            last,
        });
    }

    /// Immediately halt any in-flight spoken playback and discard queued chunks
    /// (called on barge-in, manual takeover, or emergency stop).
    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let _ = self.tx.send(PlaybackCommand::Stop);
    }

    #[cfg(test)]
    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

#[derive(Debug, Default)]
struct PcmDecoder {
    pending: Vec<u8>,
    initialized: bool,
    sample_rate: u32,
    channels: usize,
    bits_per_sample: u16,
}

impl PcmDecoder {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn decode(&mut self, data: &[u8], output_rate: u32) -> Vec<f32> {
        self.pending.extend_from_slice(data);
        if !self.initialized {
            if self.pending.starts_with(b"RIFF") {
                let Some((data_start, sample_rate, channels, bits)) =
                    parse_wav_header(&self.pending)
                else {
                    return Vec::new();
                };
                self.pending.drain(..data_start);
                self.sample_rate = sample_rate;
                self.channels = channels.max(1);
                self.bits_per_sample = bits;
                self.initialized = true;
            } else {
                self.sample_rate = 24_000;
                self.channels = 1;
                self.bits_per_sample = 16;
                self.initialized = true;
            }
        }
        if self.bits_per_sample != 16 || self.channels == 0 {
            self.pending.clear();
            return Vec::new();
        }
        let frame_bytes = self.channels * 2;
        let usable = self.pending.len() / frame_bytes * frame_bytes;
        let mut mono = Vec::with_capacity(usable / frame_bytes);
        for frame in self.pending[..usable].chunks_exact(frame_bytes) {
            let mut sum = 0.0f32;
            for channel in 0..self.channels {
                let i = channel * 2;
                sum += i16::from_le_bytes([frame[i], frame[i + 1]]) as f32 / 32768.0;
            }
            mono.push(sum / self.channels as f32);
        }
        self.pending.drain(..usable);
        resample_nearest(&mono, self.sample_rate, output_rate.max(1))
    }
}

fn resample_nearest(samples: &[f32], source_rate: u32, output_rate: u32) -> Vec<f32> {
    if samples.is_empty() || source_rate == output_rate {
        return samples.to_vec();
    }
    let out_len = ((samples.len() as u64 * output_rate as u64) / source_rate as u64) as usize;
    (0..out_len)
        .map(|i| {
            let source = ((i as u64 * source_rate as u64) / output_rate as u64) as usize;
            samples[source.min(samples.len() - 1)]
        })
        .collect()
}

/// Parse a RIFF/WAVE header up through the `data` chunk header.
///
/// Unlike a whole-file parser, `b"data"` returns immediately once its 8-byte chunk
/// header is present even when its declared size exceeds `bytes.len()` (or is
/// `0xFFFFFFFF`), so streamed WAV responses begin playing on the very first chunk.
fn parse_wav_header(bytes: &[u8]) -> Option<(usize, u32, usize, u16)> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut sample_rate = None;
    let mut channels = None;
    let mut bits = None;
    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let start = pos + 8;
        if chunk_id == b"data" {
            return Some((start, sample_rate?, channels?, bits?));
        }
        let end = start.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        if chunk_id == b"fmt " && size >= 16 {
            let format = u16::from_le_bytes(bytes[start..start + 2].try_into().ok()?);
            if format != 1 {
                return None;
            }
            channels =
                Some(u16::from_le_bytes(bytes[start + 2..start + 4].try_into().ok()?) as usize);
            sample_rate = Some(u32::from_le_bytes(
                bytes[start + 4..start + 8].try_into().ok()?,
            ));
            bits = Some(u16::from_le_bytes(
                bytes[start + 14..start + 16].try_into().ok()?,
            ));
        }
        pos = end.checked_add(size & 1)?;
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn playback_worker(rx: mpsc::Receiver<PlaybackCommand>, active_gen: Arc<AtomicU64>) {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        return;
    };
    let Ok(config) = device.default_output_config() else {
        return;
    };
    let output_rate = config.sample_rate().max(1);
    let output_channels = config.channels().max(1) as usize;
    let queue = Arc::new(Mutex::new(VecDeque::<f32>::new()));
    let callback_queue = queue.clone();
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_output_stream(
            config.into(),
            move |data: &mut [f32], _| fill_output(data, output_channels, &callback_queue),
            |_| {},
            None,
        ),
        cpal::SampleFormat::I16 => device.build_output_stream(
            config.into(),
            move |data: &mut [i16], _| fill_output_i16(data, output_channels, &callback_queue),
            |_| {},
            None,
        ),
        cpal::SampleFormat::I32 => device.build_output_stream(
            config.into(),
            move |data: &mut [i32], _| fill_output_i32(data, output_channels, &callback_queue),
            |_| {},
            None,
        ),
        cpal::SampleFormat::U16 => device.build_output_stream(
            config.into(),
            move |data: &mut [u16], _| fill_output_u16(data, output_channels, &callback_queue),
            |_| {},
            None,
        ),
        _ => return,
    };
    let Ok(stream) = stream else { return };
    if stream.play().is_err() {
        return;
    }

    let mut decoder = PcmDecoder::default();
    for cmd in rx {
        match cmd {
            PlaybackCommand::Stop => {
                decoder.reset();
                if let Ok(mut output) = queue.lock() {
                    output.clear();
                }
            }
            PlaybackCommand::Packet {
                generation,
                data,
                first,
                last,
            } => {
                if generation != active_gen.load(Ordering::Acquire) {
                    continue;
                }
                if first {
                    decoder.reset();
                }
                let samples = decoder.decode(&data, output_rate);
                if generation == active_gen.load(Ordering::Acquire) {
                    if let Ok(mut output) = queue.lock() {
                        output.extend(samples);
                    }
                }
                if last {
                    thread::yield_now();
                }
            }
        }
    }
    for _ in 0..100 {
        if queue.lock().map(|q| q.is_empty()).unwrap_or(true) {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(not(target_os = "linux"))]
fn fill_output(data: &mut [f32], channels: usize, queue: &Arc<Mutex<VecDeque<f32>>>) {
    if let Ok(mut q) = queue.lock() {
        for frame in data.chunks_mut(channels) {
            let sample = q.pop_front().unwrap_or(0.0);
            frame.fill(sample);
        }
    } else {
        data.fill(0.0);
    }
}

#[cfg(not(target_os = "linux"))]
fn fill_output_i16(data: &mut [i16], channels: usize, queue: &Arc<Mutex<VecDeque<f32>>>) {
    if let Ok(mut q) = queue.lock() {
        for frame in data.chunks_mut(channels) {
            let sample = (q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0) * 32767.0) as i16;
            frame.fill(sample);
        }
    } else {
        data.fill(0);
    }
}

#[cfg(not(target_os = "linux"))]
fn fill_output_i32(data: &mut [i32], channels: usize, queue: &Arc<Mutex<VecDeque<f32>>>) {
    if let Ok(mut q) = queue.lock() {
        for frame in data.chunks_mut(channels) {
            let sample =
                (q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0) as f64 * 2_147_483_647.0) as i32;
            frame.fill(sample);
        }
    } else {
        data.fill(0);
    }
}

#[cfg(not(target_os = "linux"))]
fn fill_output_u16(data: &mut [u16], channels: usize, queue: &Arc<Mutex<VecDeque<f32>>>) {
    if let Ok(mut q) = queue.lock() {
        for frame in data.chunks_mut(channels) {
            let sample = ((q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0) * 0.5 + 0.5) * 65535.0)
                as u16;
            frame.fill(sample);
        }
    } else {
        data.fill(32768);
    }
}

#[cfg(target_os = "linux")]
fn playback_worker(rx: mpsc::Receiver<PlaybackCommand>, active_gen: Arc<AtomicU64>) {
    use std::io::Write;
    use std::process::{Child, ChildStdin};

    let mut decoder = PcmDecoder::default();
    let mut child: Option<(Child, ChildStdin)> = None;

    let kill_child = |slot: &mut Option<(Child, ChildStdin)>| {
        if let Some((mut proc, stdin)) = slot.take() {
            drop(stdin);
            let _ = proc.kill();
            let _ = proc.wait();
        }
    };

    for cmd in rx {
        match cmd {
            PlaybackCommand::Stop => {
                decoder.reset();
                kill_child(&mut child);
            }
            PlaybackCommand::Packet {
                generation,
                data,
                first,
                last,
            } => {
                if generation != active_gen.load(Ordering::Acquire) {
                    continue;
                }
                if first {
                    decoder.reset();
                }
                let samples = decoder.decode(&data, 24_000);
                if !samples.is_empty() && generation == active_gen.load(Ordering::Acquire) {
                    if child.is_none() {
                        child = spawn_linux_player();
                    }
                    if let Some((_, stdin)) = child.as_mut() {
                        let mut bytes = Vec::with_capacity(samples.len() * 2);
                        for sample in samples {
                            bytes.extend_from_slice(
                                &((sample * 32767.0).clamp(-32768.0, 32767.0) as i16).to_le_bytes(),
                            );
                        }
                        if stdin.write_all(&bytes).is_err() || stdin.flush().is_err() {
                            kill_child(&mut child);
                        }
                    }
                }
                if last {
                    // Close stdin so paplay drains the finished utterance and exits instead
                    // of holding an idle PulseAudio/PipeWire sink-input open indefinitely.
                    if let Some((mut proc, stdin)) = child.take() {
                        drop(stdin);
                        let _ = thread::Builder::new()
                            .name("kv-omni-drain".into())
                            .spawn(move || {
                                let _ = proc.wait();
                            });
                    }
                }
            }
        }
    }
    kill_child(&mut child);
}

#[cfg(target_os = "linux")]
fn spawn_linux_player() -> Option<(std::process::Child, std::process::ChildStdin)> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    const PR_SET_PDEATHSIG: i32 = 1;
    const SIGKILL: i32 = 9;
    extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }

    for (program, args) in [
        (
            "paplay",
            vec![
                "--raw",
                "--format=s16le",
                "--rate=24000",
                "--channels=1",
                "--client-name=KV-Dive",
                "--stream-name=kvdive-omni",
            ],
        ),
        (
            "aplay",
            vec!["-q", "-f", "S16_LE", "-r", "24000", "-c", "1"],
        ),
    ] {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                let _ = prctl(PR_SET_PDEATHSIG, SIGKILL, 0, 0, 0);
                Ok(())
            });
        }
        let Ok(mut child) = cmd.spawn() else {
            continue;
        };
        if let Some(stdin) = child.stdin.take() {
            return Some((child, stdin));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_wav_header_and_resamples() {
        let wav = crate::asr::encode_wav_pcm16_16k(&[0, 0, 0xff, 0x7f]);
        let mut decoder = PcmDecoder::default();
        let samples = decoder.decode(&wav, 24_000);
        assert!(!samples.is_empty());
        assert!(samples.iter().any(|sample| *sample > 0.9));
    }

    #[test]
    fn decodes_streaming_wav_header_with_unbounded_data_size() {
        let mut wav = crate::asr::encode_wav_pcm16_16k(&[0, 0, 0xff, 0x7f]);
        // Simulate a streaming WAV header whose RIFF & data chunk sizes declare 0xFFFFFFFF
        wav[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        wav[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut decoder = PcmDecoder::default();
        let samples = decoder.decode(&wav, 24_000);
        assert!(
            !samples.is_empty(),
            "streaming WAV header with data size > chunk len must decode immediately"
        );
        assert!(samples.iter().any(|sample| *sample > 0.9));
    }

    #[test]
    fn raw_chunks_default_to_qwen_sample_rate() {
        let mut decoder = PcmDecoder::default();
        let samples = decoder.decode(&[0, 0, 0xff, 0x7f], 24_000);
        assert_eq!(decoder.sample_rate, 24_000);
        assert_eq!(samples.len(), 2);
    }

    #[test]
    fn stop_advances_playback_generation() {
        let (tx, _rx) = mpsc::channel::<PlaybackCommand>();
        let pb = AudioPlayback {
            tx,
            generation: Arc::new(AtomicU64::new(0)),
        };
        assert_eq!(pb.current_generation(), 0);
        pb.stop();
        assert_eq!(pb.current_generation(), 1);
    }
}
