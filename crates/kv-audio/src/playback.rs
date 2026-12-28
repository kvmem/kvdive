//! Low-latency playback for streamed Qwen-Omni audio fragments.
//!
//! The decoder accepts the WAV fragments emitted by the OpenAI-compatible API
//! and also tolerates raw signed-16 PCM fragments. A single output worker keeps
//! the device open across fragments so SSE audio is heard while the response is
//! still being generated.

use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

#[derive(Clone)]
pub struct AudioPlayback {
    tx: mpsc::Sender<AudioPacket>,
}

struct AudioPacket {
    data: Vec<u8>,
    first: bool,
    last: bool,
}

pub fn start_audio_playback() -> AudioPlayback {
    let (tx, rx) = mpsc::channel::<AudioPacket>();
    let _ = thread::Builder::new()
        .name("kv-omni-playback".into())
        .spawn(move || playback_worker(rx));
    AudioPlayback { tx }
}

impl AudioPlayback {
    pub fn push(&self, data: Vec<u8>, first: bool, last: bool) {
        if !crate::is_sound_enabled() {
            return;
        }
        let _ = self.tx.send(AudioPacket { data, first, last });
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

fn parse_wav_header(bytes: &[u8]) -> Option<(usize, u32, usize, u16)> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut sample_rate = None;
    let mut channels = None;
    let mut bits = None;
    while pos + 8 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let start = pos + 8;
        let end = start.checked_add(size)?;
        if end > bytes.len() {
            return None;
        }
        match &bytes[pos..pos + 4] {
            b"fmt " if size >= 16 => {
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
            b"data" => {
                return Some((start, sample_rate?, channels?, bits?));
            }
            _ => {}
        }
        pos = end + (size & 1);
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn playback_worker(rx: mpsc::Receiver<AudioPacket>) {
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
    for packet in rx {
        if packet.first {
            decoder.reset();
        }
        let samples = decoder.decode(&packet.data, output_rate);
        if let Ok(mut output) = queue.lock() {
            output.extend(samples);
        }
        if packet.last {
            // The device callback drains the queue concurrently. Keeping the
            // stream open avoids a click between adjacent SSE responses.
            thread::yield_now();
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
            let sample = (q.pop_front().unwrap_or(0.0) * 32767.0) as i16;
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
            let sample = ((q.pop_front().unwrap_or(0.0) * 0.5 + 0.5) * 65535.0) as u16;
            frame.fill(sample);
        }
    } else {
        data.fill(32768);
    }
}

#[cfg(target_os = "linux")]
fn playback_worker(rx: mpsc::Receiver<AudioPacket>) {
    use std::io::Write;
    use std::process::{Child, ChildStdin, Command, Stdio};

    let mut decoder = PcmDecoder::default();
    let mut child: Option<(Child, ChildStdin)> = None;
    for packet in rx {
        if packet.first {
            decoder.reset();
        }
        let samples = decoder.decode(&packet.data, 24_000);
        if !samples.is_empty() {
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
                let _ = stdin.write_all(&bytes);
                let _ = stdin.flush();
            }
        }
        let _ = packet.last;
    }
    if let Some((mut child, stdin)) = child {
        drop(stdin);
        let _ = child.wait();
    }
}

#[cfg(target_os = "linux")]
fn spawn_linux_player() -> Option<(std::process::Child, std::process::ChildStdin)> {
    use std::process::{Command, Stdio};
    for (program, args) in [
        (
            "paplay",
            vec![
                "--raw",
                "--format=s16le",
                "--rate=24000",
                "--channels=1",
                "--client-name=KV-Dive",
            ],
        ),
        (
            "aplay",
            vec!["-q", "-f", "S16_LE", "-r", "24000", "-c", "1"],
        ),
    ] {
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .spawn()
        else {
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
    fn raw_chunks_default_to_qwen_sample_rate() {
        let mut decoder = PcmDecoder::default();
        let samples = decoder.decode(&[0, 0, 0xff, 0x7f], 24_000);
        assert_eq!(decoder.sample_rate, 24_000);
        assert_eq!(samples.len(), 2);
    }
}
