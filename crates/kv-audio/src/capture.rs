use anyhow::{anyhow, Result};
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, Sample, SampleFormat, SizedSample,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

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
                            let _ =
                                tx.try_send(std::mem::replace(&mut buf, Vec::with_capacity(1024)));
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

/// Captures 16 kHz mono PCM16 into `tx` and automatically reconnects if a
/// Bluetooth or USB microphone disconnects.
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
                    SampleFormat::F32 => {
                        build_stream::<f32>(&dev, cfg.config(), muted.clone(), tx.clone(), err_flag.clone())
                    }
                    SampleFormat::I16 => {
                        build_stream::<i16>(&dev, cfg.config(), muted.clone(), tx.clone(), err_flag.clone())
                    }
                    SampleFormat::I32 => {
                        build_stream::<i32>(&dev, cfg.config(), muted.clone(), tx.clone(), err_flag.clone())
                    }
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
