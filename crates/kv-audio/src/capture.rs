use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

pub fn select_device<T>(devices: Vec<(String, String, T)>, key: &str) -> Result<T> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Empty input device name"));
    }
    let mut matches = devices
        .into_iter()
        .filter(|(id, name, _)| trimmed == id || trimmed.eq_ignore_ascii_case(name));
    let (_, _, dev) = matches
        .next()
        .ok_or_else(|| anyhow!("Input not found. Run --list-inputs and check inputDevice."))?;
    if matches.next().is_some() {
        return Err(anyhow!("Ambiguous input name. Select the device by ID."));
    }
    Ok(dev)
}

#[cfg(not(target_os = "linux"))]
mod cpal_backend {
    use super::*;
    use cpal::{
        traits::{DeviceTrait, HostTrait, StreamTrait},
        FromSample, Sample, SampleFormat, SizedSample,
    };

    pub fn list_inputs() -> Result<Vec<(String, String)>> {
        let host = cpal::default_host();
        let mut out = Vec::new();
        for d in host.input_devices()? {
            if let (Ok(id), Ok(desc)) = (d.id(), d.description()) {
                out.push((desc.name().to_owned(), id.to_string()));
            }
        }
        Ok(out)
    }

    fn build_stream<T: SizedSample>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        muted: Arc<AtomicBool>,
        tx: Sender<Vec<u8>>,
        err_flag: Arc<AtomicBool>,
    ) -> Result<cpal::Stream>
    where
        f32: FromSample<T>,
    {
        let channels = usize::from(config.channels).max(1);
        let hz = config.sample_rate;
        let mut buf = Vec::with_capacity(1024);
        let mut sum = 0.0f32;
        let mut remaining = hz;

        let stream = device.build_input_stream(
            config,
            move |data: &[T], _| {
                if muted.load(Ordering::Relaxed) {
                    buf.clear();
                    sum = 0.0;
                    remaining = hz;
                    return;
                }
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
                            let s16 = (32767.0 * sum / hz as f32).clamp(-32768.0, 32767.0) as i16;
                            buf.extend_from_slice(&s16.to_le_bytes());
                            remaining = hz;
                            sum = 0.0;
                            if buf.len() == 1024 {
                                let _ = tx.try_send(std::mem::replace(
                                    &mut buf,
                                    Vec::with_capacity(1024),
                                ));
                            }
                        }
                    }
                }
            },
            move |err| {
                if err.kind() != cpal::ErrorKind::Xrun {
                    tracing::warn!("Audio stream error: {}", err);
                    err_flag.store(true, Ordering::SeqCst);
                }
            },
            None,
        )?;
        Ok(stream)
    }

    fn open_device(device_key: Option<&str>) -> Result<(cpal::Device, String)> {
        let host = cpal::default_host();
        let dev = if let Some(key) = device_key.filter(|k| !k.trim().is_empty()) {
            let mut list = Vec::new();
            for d in host.input_devices()? {
                if let (Ok(id), Ok(desc)) = (d.id(), d.description()) {
                    list.push((id.to_string(), desc.name().to_owned(), d));
                }
            }
            select_device(list, key)?
        } else {
            host.default_input_device()
                .ok_or_else(|| anyhow!("No default audio input device found"))?
        };
        let name = dev
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| "default".into());
        Ok((dev, name))
    }

    pub fn spawn_mic_capture(
        device_key: Option<String>,
        muted: Arc<AtomicBool>,
        tx: Sender<Vec<u8>>,
        cancel: CancellationToken,
        on_device_name: Arc<dyn Fn(String) + Send + Sync>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::Builder::new()
            .name("kv-mic-capture".into())
            .spawn(move || {
                while !cancel.is_cancelled() {
                    let opened = open_device(device_key.as_deref());
                    let (dev, name) = match opened {
                        Ok(v) => v,
                        Err(e) => {
                            tracing::warn!("Mic open failed ({}), retrying in 1.5s", e);
                            std::thread::sleep(Duration::from_millis(1500));
                            continue;
                        }
                    };
                    let Ok(cfg) = dev.default_input_config() else {
                        std::thread::sleep(Duration::from_millis(1500));
                        continue;
                    };
                    let err_flag = Arc::new(AtomicBool::new(false));
                    let stream_res = match cfg.sample_format() {
                        SampleFormat::F32 => build_stream::<f32>(
                            &dev,
                            cfg.config(),
                            muted.clone(),
                            tx.clone(),
                            err_flag.clone(),
                        ),
                        SampleFormat::I16 => build_stream::<i16>(
                            &dev,
                            cfg.config(),
                            muted.clone(),
                            tx.clone(),
                            err_flag.clone(),
                        ),
                        SampleFormat::I32 => build_stream::<i32>(
                            &dev,
                            cfg.config(),
                            muted.clone(),
                            tx.clone(),
                            err_flag.clone(),
                        ),
                        other => Err(anyhow!("Unsupported sample format: {:?}", other)),
                    };
                    let Ok(stream) = stream_res else {
                        std::thread::sleep(Duration::from_millis(1500));
                        continue;
                    };
                    if stream.play().is_err() {
                        std::thread::sleep(Duration::from_millis(1500));
                        continue;
                    }
                    on_device_name(name);
                    while !cancel.is_cancelled() && !err_flag.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(120));
                    }
                    drop(stream);
                    if !cancel.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(1000));
                    }
                }
            })
            .expect("spawn mic capture thread")
    }
}

#[cfg(target_os = "linux")]
mod linux_backend {
    use super::*;
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    extern "C" {
        fn prctl(option: std::ffi::c_int, ...) -> std::ffi::c_int;
        fn getppid() -> std::ffi::c_int;
    }

    fn bind_parent_death_sigkill(cmd: &mut Command) {
        let parent_pid = std::process::id() as std::ffi::c_int;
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
    }

    pub fn list_inputs() -> Result<Vec<(String, String)>> {
        if let Ok(out) = Command::new("pactl")
            .args(["list", "short", "sources"])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let mut rows = Vec::new();
                for line in text.lines() {
                    let cols: Vec<&str> = line.split('\t').collect();
                    if cols.len() >= 2 {
                        let name = cols[1].trim();
                        if !name.is_empty() {
                            rows.push((name.to_string(), name.to_string()));
                        }
                    }
                }
                if !rows.is_empty() {
                    return Ok(rows);
                }
            }
        }
        if let Ok(out) = Command::new("arecord").arg("-L").output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let mut rows = Vec::new();
                for line in text.lines() {
                    if !line.starts_with(' ') && !line.starts_with('\t') && !line.trim().is_empty()
                    {
                        let id = line.trim().to_string();
                        rows.push((id.clone(), id));
                    }
                }
                return Ok(rows);
            }
        }
        Ok(Vec::new())
    }

    fn spawn_recorder(device_key: Option<&str>) -> Result<(std::process::Child, String)> {
        let selected = if let Some(key) = device_key.filter(|k| !k.trim().is_empty()) {
            let devs: Vec<(String, String, String)> = list_inputs()?
                .into_iter()
                .map(|(n, id)| (id.clone(), n, id))
                .collect();
            Some(select_device(devs, key)?)
        } else {
            None
        };

        // Prefer PulseAudio / PipeWire parec; fall back to ALSA arecord (zero libasound2-dev needed).
        let mut parec = Command::new("parec");
        parec
            .env("PULSE_LATENCY_MSEC", "20")
            .args([
                "--format=s16le",
                "--rate=16000",
                "--channels=1",
                "--raw",
                "--latency-msec=20",
                "--process-time-msec=10",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(dev) = &selected {
            parec.args(["-d", dev]);
        }
        bind_parent_death_sigkill(&mut parec);
        if let Ok(child) = parec.spawn() {
            return Ok((child, selected.unwrap_or_else(|| "pulse-default".into())));
        }

        let mut arecord = Command::new("arecord");
        arecord
            .args(["-q", "-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "raw"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(dev) = &selected {
            arecord.args(["-D", dev]);
        }
        bind_parent_death_sigkill(&mut arecord);
        let child = arecord
            .spawn()
            .map_err(|e| anyhow!("Failed to launch parec or arecord on Linux: {}", e))?;
        Ok((child, selected.unwrap_or_else(|| "alsa-default".into())))
    }

    pub fn spawn_mic_capture(
        device_key: Option<String>,
        muted: Arc<AtomicBool>,
        tx: Sender<Vec<u8>>,
        cancel: CancellationToken,
        on_device_name: Arc<dyn Fn(String) + Send + Sync>,
    ) -> std::thread::JoinHandle<()> {
        let active_child: Arc<std::sync::Mutex<Option<std::process::Child>>> =
            Arc::new(std::sync::Mutex::new(None));
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let cancel_kill = cancel.clone();
            let child_kill = active_child.clone();
            rt.spawn(async move {
                cancel_kill.cancelled().await;
                if let Ok(mut guard) = child_kill.lock() {
                    if let Some(mut c) = guard.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
            });
        }
        std::thread::Builder::new()
            .name("kv-mic-capture-linux".into())
            .spawn(move || {
                while !cancel.is_cancelled() {
                    let (mut child, name) = match spawn_recorder(device_key.as_deref()) {
                        Ok(v) => v,
                        Err(e) => {
                            tracing::warn!("Linux mic capture unavailable ({}), retrying in 2s", e);
                            std::thread::sleep(Duration::from_millis(2000));
                            continue;
                        }
                    };
                    let stdout = child.stdout.take();
                    if let Ok(mut guard) = active_child.lock() {
                        *guard = Some(child);
                    }
                    on_device_name(name);
                    if let Some(mut stdout) = stdout {
                        let mut buf = vec![0u8; 1024];
                        while !cancel.is_cancelled() {
                            match stdout.read_exact(&mut buf) {
                                Ok(()) => {
                                    if !muted.load(Ordering::Relaxed) {
                                        let _ = tx.try_send(buf.clone());
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                    }
                    if let Ok(mut guard) = active_child.lock() {
                        if let Some(mut c) = guard.take() {
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                    }
                    if !cancel.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(1200));
                    }
                }
            })
            .expect("spawn linux mic capture thread")
    }
}

#[cfg(not(target_os = "linux"))]
pub use cpal_backend::{list_inputs, spawn_mic_capture};
#[cfg(target_os = "linux")]
pub use linux_backend::{list_inputs, spawn_mic_capture};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_exact_or_case_insensitive_and_rejects_ambiguous() {
        let items = vec![
            ("id1".into(), "USB".into(), 1),
            ("id2".into(), "USB".into(), 2),
            ("id3".into(), "会议麦克风".into(), 3),
        ];
        assert_eq!(select_device(items.clone(), "id2").unwrap(), 2);
        assert_eq!(select_device(items.clone(), "会议麦克风").unwrap(), 3);
        assert!(select_device(items.clone(), "usb").is_err());
        assert!(select_device(items, "missing").is_err());
    }
}
