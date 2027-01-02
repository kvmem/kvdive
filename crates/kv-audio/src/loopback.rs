//! Cross-platform OS speaker loopback reference capture (16 kHz mono `f32`) for AEC.
//!
//! - **Windows**: Uses `cpal`'s native WASAPI loopback (`AUDCLNT_STREAMFLAGS_LOOPBACK` when
//!   opening the default output `eRender` device as an input stream), requiring zero extra
//!   dependencies and zero admin privileges. Automatically rebinds if the default speaker changes.
//! - **Linux**: Reads `pactl get-default-sink` and spawns `parec -d <sink>.monitor` with
//!   `PR_SET_PDEATHSIG(SIGKILL)` so the helper never leaks on parent exit.
//! - **Other platforms**: Clean no-op (AEC gracefully falls back to pass-through).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const MAX_REF_QUEUE_SAMPLES: usize = 16000; // 1.0 s max buffered far-end reference
const LOOPBACK_SILENCE_TIMEOUT: Duration = Duration::from_millis(200);

struct SharedRefState {
    queue: VecDeque<f32>,
    last_push: Option<Instant>,
}

/// Thread-safe bridge between the background OS loopback capture thread and the audio pipeline.
#[derive(Clone)]
pub struct LoopbackReference {
    state: Arc<Mutex<SharedRefState>>,
    active: Arc<AtomicBool>,
}

impl Default for LoopbackReference {
    fn default() -> Self {
        Self::new()
    }
}

impl LoopbackReference {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(SharedRefState {
                queue: VecDeque::with_capacity(4096),
                last_push: None,
            })),
            active: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }

    /// Push newly captured 16 kHz mono reference samples (`-1.0..1.0`).
    pub fn push_samples(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for &s in samples {
            if g.queue.len() >= MAX_REF_QUEUE_SAMPLES {
                g.queue.pop_front();
            }
            g.queue.push_back(s);
        }
        g.last_push = Some(Instant::now());
    }

    /// Drain up to `n` synchronized 16 kHz reference samples matching one mic frame.
    ///
    /// On Windows WASAPI loopback, packets pause whenever nothing is playing on the system;
    /// if no packet arrived in the last 200 ms, returns `n` zeros so the AEC cleanly detects
    /// speaker silence without stalling. If the queue built up excess backlog (> 4 frames),
    /// trims stale head samples to keep reference alignment tight.
    pub fn drain_frame(&self, n: usize) -> Vec<f32> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let stale = g
            .last_push
            .map(|t| t.elapsed() > LOOPBACK_SILENCE_TIMEOUT)
            .unwrap_or(true);
        if stale && g.queue.is_empty() {
            return vec![0.0; n];
        }
        // Keep latency bounded if loopback thread ran slightly ahead of mic consumer.
        let max_backlog = n.saturating_mul(4).max(2048);
        if g.queue.len() > max_backlog {
            let drop_cnt = g.queue.len() - n * 2;
            g.queue.drain(..drop_cnt);
        }
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            if let Some(s) = g.queue.pop_front() {
                out.push(s);
            } else {
                out.push(0.0);
            }
        }
        out
    }

    /// Drain all currently queued 16 kHz mono reference samples without inserting artificial
    /// zero-padding or dropping mid-speech backlog frames.
    ///
    /// Returns `(samples, is_idle)` where `is_idle` is `true` when the queue is empty and
    /// no loopback packet has arrived for more than `LOOPBACK_SILENCE_TIMEOUT` (e.g. Windows
    /// WASAPI loopback pausing packets while the system speaker is silent).
    pub fn drain_available(&self) -> (Vec<f32>, bool) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let stale = g
            .last_push
            .map(|t| t.elapsed() > LOOPBACK_SILENCE_TIMEOUT)
            .unwrap_or(true);
        if g.queue.is_empty() {
            return (Vec::new(), stale);
        }
        let out: Vec<f32> = g.queue.drain(..).collect();
        (out, false)
    }
}

#[cfg(windows)]
pub fn spawn_loopback_capture(
    reference: LoopbackReference,
    cancel: CancellationToken,
) -> Option<std::thread::JoinHandle<()>> {
    use cpal::{
        traits::{DeviceTrait, HostTrait, StreamTrait},
        FromSample, Sample, SampleFormat, SizedSample,
    };

    fn build_loopback_stream<T: SizedSample>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        reference: LoopbackReference,
        err_flag: Arc<AtomicBool>,
    ) -> anyhow::Result<cpal::Stream>
    where
        f32: FromSample<T>,
    {
        let channels = usize::from(config.channels).max(1);
        let hz = config.sample_rate;
        let mut out_buf = Vec::with_capacity(512);
        let mut sum = 0.0f32;
        let mut remaining = hz;

        let stream = device.build_input_stream(
            config,
            move |data: &[T], _| {
                for frame in data.chunks_exact(channels) {
                    let sample =
                        frame.iter().map(|x| f32::from_sample(*x)).sum::<f32>() / channels as f32;
                    let mut ticks = 16000;
                    while ticks > 0 {
                        let used = ticks.min(remaining);
                        ticks -= used;
                        remaining -= used;
                        sum += sample * used as f32;
                        if remaining == 0 {
                            out_buf.push((sum / hz as f32).clamp(-1.0, 1.0));
                            remaining = hz;
                            sum = 0.0;
                            if out_buf.len() >= 256 {
                                reference.push_samples(&out_buf);
                                out_buf.clear();
                            }
                        }
                    }
                }
                if !out_buf.is_empty() {
                    reference.push_samples(&out_buf);
                    out_buf.clear();
                }
            },
            move |err| {
                if err.kind() != cpal::ErrorKind::Xrun {
                    tracing::debug!("WASAPI loopback stream error: {}", err);
                    err_flag.store(true, Ordering::SeqCst);
                }
            },
            None,
        )?;
        Ok(stream)
    }

    let handle = std::thread::Builder::new()
        .name("kv-loopback-win".into())
        .spawn(move || {
            while !cancel.is_cancelled() {
                let host = cpal::default_host();
                let Some(dev) = host.default_output_device() else {
                    reference.set_active(false);
                    std::thread::sleep(Duration::from_millis(2000));
                    continue;
                };
                let cur_id = dev.id().ok().map(|id| id.to_string()).unwrap_or_default();
                let Ok(cfg) = dev.default_output_config() else {
                    reference.set_active(false);
                    std::thread::sleep(Duration::from_millis(2000));
                    continue;
                };
                let err_flag = Arc::new(AtomicBool::new(false));
                let stream_res = match cfg.sample_format() {
                    SampleFormat::F32 => build_loopback_stream::<f32>(
                        &dev,
                        cfg.config(),
                        reference.clone(),
                        err_flag.clone(),
                    ),
                    SampleFormat::I16 => build_loopback_stream::<i16>(
                        &dev,
                        cfg.config(),
                        reference.clone(),
                        err_flag.clone(),
                    ),
                    SampleFormat::I32 => build_loopback_stream::<i32>(
                        &dev,
                        cfg.config(),
                        reference.clone(),
                        err_flag.clone(),
                    ),
                    other => Err(anyhow::anyhow!("Unsupported loopback format: {:?}", other)),
                };
                let Ok(stream) = stream_res else {
                    reference.set_active(false);
                    std::thread::sleep(Duration::from_millis(2000));
                    continue;
                };
                if stream.play().is_err() {
                    reference.set_active(false);
                    std::thread::sleep(Duration::from_millis(2000));
                    continue;
                }
                reference.set_active(true);
                let mut last_dev_check = Instant::now();
                while !cancel.is_cancelled() && !err_flag.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(160));
                    if last_dev_check.elapsed() >= Duration::from_secs(3) {
                        last_dev_check = Instant::now();
                        let next_id = cpal::default_host()
                            .default_output_device()
                            .and_then(|d| d.id().ok())
                            .map(|id| id.to_string())
                            .unwrap_or_default();
                        if !next_id.is_empty() && next_id != cur_id {
                            // User switched output device (e.g. speakers <-> headphones/HDMI).
                            break;
                        }
                    }
                }
                drop(stream);
                reference.set_active(false);
                if !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(600));
                }
            }
        })
        .ok();
    handle
}

#[cfg(target_os = "linux")]
pub fn spawn_loopback_capture(
    reference: LoopbackReference,
    cancel: CancellationToken,
) -> Option<std::thread::JoinHandle<()>> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    extern "C" {
        fn prctl(option: std::ffi::c_int, ...) -> std::ffi::c_int;
        fn getppid() -> std::ffi::c_int;
    }

    fn default_sink_monitor() -> Option<String> {
        let out = Command::new("pactl")
            .args(["get-default-sink"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let sink = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if sink.is_empty() {
            return None;
        }
        Some(format!("{}.monitor", sink))
    }

    let active_child: Arc<Mutex<Option<std::process::Child>>> = Arc::new(Mutex::new(None));
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let cancel_kill = cancel.clone();
        let child_kill = active_child.clone();
        rt.spawn(async move {
            cancel_kill.cancelled().await;
            if let Ok(mut g) = child_kill.lock() {
                if let Some(mut c) = g.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        });
    }

    std::thread::Builder::new()
        .name("kv-loopback-linux".into())
        .spawn(move || {
            while !cancel.is_cancelled() {
                let Some(monitor) = default_sink_monitor() else {
                    reference.set_active(false);
                    std::thread::sleep(Duration::from_millis(2500));
                    continue;
                };
                let parent_pid = std::process::id() as std::ffi::c_int;
                let mut cmd = Command::new("parec");
                cmd.env("PULSE_LATENCY_MSEC", "20")
                    .args([
                        "--format=s16le",
                        "--rate=16000",
                        "--channels=1",
                        "--raw",
                        "--latency-msec=20",
                        "--process-time-msec=10",
                        "-d",
                        &monitor,
                    ])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                unsafe {
                    cmd.pre_exec(move || {
                        const PR_SET_PDEATHSIG: std::ffi::c_int = 1;
                        const SIGKILL: std::ffi::c_ulong = 9;
                        let _ = prctl(PR_SET_PDEATHSIG, SIGKILL, 0usize, 0usize, 0usize);
                        if getppid() != parent_pid {
                            std::process::exit(0);
                        }
                        Ok(())
                    });
                }
                let Ok(mut child) = cmd.spawn() else {
                    reference.set_active(false);
                    std::thread::sleep(Duration::from_millis(2500));
                    continue;
                };
                let stdout = child.stdout.take();
                if let Ok(mut g) = active_child.lock() {
                    *g = Some(child);
                }
                reference.set_active(true);
                if let Some(mut stdout) = stdout {
                    let mut raw = vec![0u8; 1024];
                    let mut fbuf = Vec::with_capacity(512);
                    let mut last_sink_check = Instant::now();
                    while !cancel.is_cancelled() {
                        match stdout.read_exact(&mut raw) {
                            Ok(()) => {
                                fbuf.clear();
                                for i in 0..512 {
                                    fbuf.push(
                                        i16::from_le_bytes([raw[2 * i], raw[2 * i + 1]]) as f32
                                            / 32768.0,
                                    );
                                }
                                reference.push_samples(&fbuf);
                                if last_sink_check.elapsed() >= Duration::from_secs(3) {
                                    last_sink_check = Instant::now();
                                    if let Some(next_mon) = default_sink_monitor() {
                                        if next_mon != monitor {
                                            // User switched default PulseAudio/PipeWire output sink;
                                            // rebind `parec` cleanly to the new monitor.
                                            break;
                                        }
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
                reference.set_active(false);
                if let Ok(mut g) = active_child.lock() {
                    if let Some(mut c) = g.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
                if !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(1500));
                }
            }
        })
        .ok()
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn spawn_loopback_capture(
    _reference: LoopbackReference,
    _cancel: CancellationToken,
) -> Option<std::thread::JoinHandle<()>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drains_pushed_samples_and_returns_zeros_when_silent() {
        let r = LoopbackReference::new();
        assert_eq!(r.drain_frame(4), vec![0.0; 4]);
        r.push_samples(&[0.25, -0.5, 0.75, 0.125]);
        assert_eq!(r.drain_frame(4), vec![0.25, -0.5, 0.75, 0.125]);
        assert_eq!(r.drain_frame(4), vec![0.0; 4]);
    }
}
