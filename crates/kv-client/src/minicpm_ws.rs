//! Pure-Rust async RFC 6455 WebSocket client for OpenBMB `llama-omni-server`
//! (`semantic-v5` `/backend`), enabling native full-duplex MiniCPM-o 5.5
//! streaming (16 kHz mic PCM + adaptive screen JPEG in, text + 24 kHz Token2Wav
//! audio deltas out, and instant barge-in / `force_listen` control) with zero
//! extra crate dependencies.

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use serde_json::{json, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Session initialization parameters for `llama-omni-server` `/backend`.
#[derive(Debug, Clone)]
pub struct MiniCpmDuplexConfig {
    pub ws_url: String,
    pub system_prompt: String,
    pub use_tts: bool,
    pub max_slice_nums: u8,
    pub ref_audio_b64: Option<String>,
}

impl Default for MiniCpmDuplexConfig {
    fn default() -> Self {
        Self {
            ws_url: "ws://127.0.0.1:18080/backend".into(),
            system_prompt: "You are KV-Dive, a concise real-time bilingual desktop assistant. Answer briefly when chatting; when the user asks you to perform a computer action, acknowledge concisely while the desktop engine executes it.".into(),
            use_tts: true,
            max_slice_nums: 2,
            ref_audio_b64: None,
        }
    }
}

/// One streaming full-duplex input unit (~1 second of 16 kHz mono audio plus an
/// optional desktop JPEG frame).
#[derive(Debug, Clone)]
pub struct MiniCpmDuplexUnit {
    pub input_id: String,
    pub audio_f32_16k: Vec<f32>,
    pub frame_jpeg: Option<Vec<u8>>,
    pub max_slice_nums: Option<u8>,
    pub force_listen: bool,
}

/// Typed events received from `llama-omni-server` during a full-duplex session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MiniCpmDuplexEvent {
    SessionCreated {
        session_id: String,
    },
    UnitStarted,
    TextDelta(String),
    /// 24 kHz mono 16-bit PCM WAV stream chunk (first chunk of a spoken turn
    /// includes a streaming RIFF/WAVE header so `kv_audio` can play it directly).
    AudioWavDelta {
        data: Vec<u8>,
        first: bool,
    },
    SpokenEnd,
    UnitDone {
        text: String,
        reason: String,
        is_listen: bool,
    },
    SessionClosed {
        reason: String,
        message: String,
    },
    Other(String),
}

/// Decode a `data:<mime>;base64,<payload>` URI or raw base64 string into bytes.
pub fn decode_data_url_bytes(raw: &str) -> Option<Vec<u8>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let b64 = if let Some(rest) = trimmed.strip_prefix("data:") {
        rest.split_once(";base64,").map(|(_, d)| d).unwrap_or(trimmed)
    } else {
        trimmed
    };
    base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()
}

/// Convert 16 kHz mono Float32 PCM samples into base64 little-endian f32 bytes
/// expected by `llama-omni-server` `input.append`.
pub fn encode_f32_16k_b64(samples: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for &s in samples {
        let clamped = if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        bytes.extend_from_slice(&clamped.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(&bytes)
}

/// Build a 44-byte streaming RIFF/WAVE header (24 kHz mono 16-bit PCM).
pub fn build_streaming_wav_header_24k() -> [u8; 44] {
    let sample_rate: u32 = 24_000;
    let channels: u16 = 1;
    let bits: u16 = 16;
    let byte_rate: u32 = sample_rate * u32::from(channels) * u32::from(bits / 8);
    let block_align: u16 = channels * (bits / 8);
    let data_size: u32 = 0x7FFF_FFFF - 36;
    let riff_size: u32 = data_size + 36;

    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    hdr[22..24].copy_from_slice(&channels.to_le_bytes());
    hdr[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&bits.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_size.to_le_bytes());
    hdr
}

/// Decode a base64 24 kHz Float32 PCM fragment from `llama-omni-server` into
/// 24 kHz mono s16le bytes (optionally prefixed with a streaming WAV header).
pub fn decode_omni_f32_24k_b64_to_wav(b64: &str, prepend_wav_header: bool) -> Result<Vec<u8>> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .context("invalid base64 in MiniCPM-o audio delta")?;
    let n = raw.len() / 4;
    if n == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(n * 2 + if prepend_wav_header { 44 } else { 0 });
    if prepend_wav_header {
        out.extend_from_slice(&build_streaming_wav_header_24k());
    }
    for chunk in raw.as_chunks::<4>().0 {
        let f = f32::from_le_bytes(*chunk);
        let clamped = if f.is_finite() {
            f.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let s16 = (clamped * 32767.0).round() as i16;
        out.extend_from_slice(&s16.to_le_bytes());
    }
    Ok(out)
}

/// Parse a `ws://host:port/path` URL (local/private TCP only; no TLS required
/// for local `llama-omni-server`).
fn parse_ws_url(url: &str) -> Result<(String, u16, String)> {
    let rest = url
        .trim()
        .strip_prefix("ws://")
        .ok_or_else(|| anyhow!("MiniCPM-o duplex WebSocket URL must start with ws:// (got '{}')", url))?;
    let (host_port, path_part) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{}", p)),
        None => (rest, "/backend".to_string()),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (
            h.trim().to_string(),
            p.parse::<u16>()
                .with_context(|| format!("invalid WebSocket port in '{}'", url))?,
        ),
        None => (host_port.trim().to_string(), 80u16),
    };
    if host.is_empty() {
        return Err(anyhow!("empty WebSocket host in '{}'", url));
    }
    Ok((host, port, path_part))
}

/// Minimal RFC 3174 SHA-1 implementation for RFC 6455 `Sec-WebSocket-Accept`
/// validation without adding a crate dependency.
fn sha1_digest(input: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn encode_ws_client_frame(opcode: u8, payload: &[u8], mask_seed: u32) -> Vec<u8> {
    let mask = mask_seed.to_le_bytes();
    let len = payload.len();
    let mut frame = Vec::with_capacity(len + 14);
    frame.push(0x80 | (opcode & 0x0F));
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len < 65536 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i & 3]);
    }
    frame
}

async fn read_exact_buffered(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    n: usize,
) -> Result<Vec<u8>> {
    while buf.len() < n {
        let mut tmp = [0u8; 8192];
        let got = stream.read(&mut tmp).await?;
        if got == 0 {
            return Err(anyhow!("MiniCPM-o WebSocket closed unexpectedly"));
        }
        buf.extend_from_slice(&tmp[..got]);
    }
    let rest = buf.split_off(n);
    let out = std::mem::replace(buf, rest);
    Ok(out)
}

/// Active `semantic-v5` full-duplex WebSocket session to `llama-omni-server`.
pub struct MiniCpmDuplexSession {
    stream: TcpStream,
    read_buf: Vec<u8>,
    session_id: String,
    frame_seq: u32,
    audio_emitted_in_turn: bool,
    closed: bool,
}

impl MiniCpmDuplexSession {
    /// Connect to `llama-omni-server` `/backend`, perform RFC 6455 handshake,
    /// send `session.init` (`mode="full_duplex"`), and await `session.created`.
    pub async fn connect(cfg: &MiniCpmDuplexConfig) -> Result<Self> {
        let (host, port, path) = parse_ws_url(&cfg.ws_url)?;
        let mut stream = tokio::time::timeout(
            DEFAULT_HANDSHAKE_TIMEOUT,
            TcpStream::connect((host.as_str(), port)),
        )
        .await
        .map_err(|_| anyhow!("Timed out connecting to MiniCPM-o WS at {}", cfg.ws_url))?
        .with_context(|| format!("Failed to connect to MiniCPM-o WS at {}", cfg.ws_url))?;
        let _ = stream.set_nodelay(true);

        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let key_bytes = now_ns.to_le_bytes();
        let ws_key = base64::engine::general_purpose::STANDARD.encode(key_bytes);
        let expected_accept = base64::engine::general_purpose::STANDARD
            .encode(sha1_digest(format!("{}{}", ws_key, WS_GUID).as_bytes()));

        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            path, host, port, ws_key
        );
        stream.write_all(req.as_bytes()).await?;

        let mut hdr_buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 2048];
        let hdr_end = tokio::time::timeout(DEFAULT_HANDSHAKE_TIMEOUT, async {
            loop {
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    return Err(anyhow!("MiniCPM-o WS closed during HTTP upgrade"));
                }
                hdr_buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    return Ok(pos + 4);
                }
                if hdr_buf.len() > 16_384 {
                    return Err(anyhow!("MiniCPM-o WS upgrade header too large"));
                }
            }
        })
        .await
        .map_err(|_| anyhow!("MiniCPM-o WS upgrade timed out"))??;

        let hdr_text = String::from_utf8_lossy(&hdr_buf[..hdr_end]);
        let first_line = hdr_text.lines().next().unwrap_or("");
        if !first_line.contains("101") {
            return Err(anyhow!("MiniCPM-o WS upgrade rejected: {}", first_line));
        }
        let mut got_accept = None;
        for line in hdr_text.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                    got_accept = Some(v.trim().to_string());
                }
            }
        }
        if got_accept.as_deref() != Some(expected_accept.as_str()) {
            return Err(anyhow!("MiniCPM-o WS Sec-WebSocket-Accept mismatch"));
        }
        let read_buf = hdr_buf.split_off(hdr_end);

        let mut sess = Self {
            stream,
            read_buf,
            session_id: String::new(),
            frame_seq: (now_ns as u32) ^ 0xA5A5_5A5A,
            audio_emitted_in_turn: false,
            closed: false,
        };

        let mut payload = json!({
            "protocol_version": "5",
            "mode": "full_duplex",
            "input_mode": "omni",
            "use_tts": cfg.use_tts,
            "fc_duplex": false,
            "generate_audio": cfg.use_tts,
            "system_prompt": cfg.system_prompt,
            "max_slice_nums": cfg.max_slice_nums.clamp(1, 9),
        });
        if let Some(ref ref_audio) = cfg.ref_audio_b64 {
            if !ref_audio.trim().is_empty() {
                payload["ref_audio"] = json!({
                    "source": "base64",
                    "format": "wav",
                    "data": ref_audio.trim(),
                });
            }
        }
        sess.send_json(&json!({
            "type": "session.init",
            "payload": payload,
        }))
        .await?;

        // Wait for `session.created` (cold model load can take up to 180s).
        let init_ev = tokio::time::timeout(Duration::from_secs(180), sess.next_event())
            .await
            .map_err(|_| anyhow!("Timed out waiting for MiniCPM-o session.created"))??
            .ok_or_else(|| anyhow!("MiniCPM-o closed before session.created"))?;

        match init_ev {
            MiniCpmDuplexEvent::SessionCreated { session_id } => {
                sess.session_id = session_id;
                Ok(sess)
            }
            MiniCpmDuplexEvent::SessionClosed { reason, message } => Err(anyhow!(
                "MiniCPM-o rejected session.init ({}): {}",
                reason,
                message
            )),
            other => Err(anyhow!(
                "Unexpected first MiniCPM-o event (expected session.created): {:?}",
                other
            )),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Reset per-turn WAV header tracking (call when barge-in interrupts playback).
    pub fn reset_audio_stream_turn(&mut self) {
        self.audio_emitted_in_turn = false;
    }

    async fn send_json(&mut self, obj: &Value) -> Result<()> {
        if self.closed {
            return Err(anyhow!("MiniCPM-o WS session already closed"));
        }
        let data = serde_json::to_vec(obj)?;
        self.frame_seq = self.frame_seq.wrapping_add(0x9E37_79B9);
        let frame = encode_ws_client_frame(0x1, &data, self.frame_seq);
        self.stream.write_all(&frame).await?;
        Ok(())
    }

    /// Stream one full-duplex audio (+ optional screen frame) unit to `llama-omni-server`.
    pub async fn send_unit(&mut self, unit: &MiniCpmDuplexUnit) -> Result<()> {
        let audio_b64 = encode_f32_16k_b64(&unit.audio_f32_16k);
        let mut input = json!({
            "input_id": unit.input_id,
            "sample_rate": 16000,
            "audio": audio_b64,
            "force_listen": unit.force_listen,
        });
        if let Some(ref jpeg) = unit.frame_jpeg {
            if !jpeg.is_empty() {
                let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
                input["video_frames"] = json!([b64]);
            }
        }
        if let Some(slices) = unit.max_slice_nums {
            input["max_slice_nums"] = json!(slices.clamp(1, 9));
        }
        self.send_json(&json!({
            "type": "input.append",
            "input": input,
        }))
        .await
    }

    /// Receive the next typed event from `llama-omni-server`. Returns `Ok(None)`
    /// cleanly on WebSocket EOF/Close.
    pub async fn next_event(&mut self) -> Result<Option<MiniCpmDuplexEvent>> {
        let mut accum: Vec<u8> = Vec::new();
        loop {
            let h2 = match read_exact_buffered(&mut self.stream, &mut self.read_buf, 2).await {
                Ok(b) => b,
                Err(_) if self.closed => return Ok(None),
                Err(e) => return Err(e),
            };
            let fin = (h2[0] & 0x80) != 0;
            let opcode = h2[0] & 0x0F;
            let masked = (h2[1] & 0x80) != 0;
            let mut len = (h2[1] & 0x7F) as usize;
            if len == 126 {
                let b = read_exact_buffered(&mut self.stream, &mut self.read_buf, 2).await?;
                len = u16::from_be_bytes([b[0], b[1]]) as usize;
            } else if len == 127 {
                let b = read_exact_buffered(&mut self.stream, &mut self.read_buf, 8).await?;
                len = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as usize;
            }
            if len > MAX_WS_FRAME_BYTES {
                return Err(anyhow!("MiniCPM-o WS frame too large: {} bytes", len));
            }
            let mask_key = if masked {
                let m = read_exact_buffered(&mut self.stream, &mut self.read_buf, 4).await?;
                Some([m[0], m[1], m[2], m[3]])
            } else {
                None
            };
            let mut data = if len > 0 {
                read_exact_buffered(&mut self.stream, &mut self.read_buf, len).await?
            } else {
                Vec::new()
            };
            if let Some(mk) = mask_key {
                for (i, b) in data.iter_mut().enumerate() {
                    *b ^= mk[i & 3];
                }
            }
            match opcode {
                0x8 => {
                    self.closed = true;
                    return Ok(None);
                }
                0x9 => {
                    self.frame_seq = self.frame_seq.wrapping_add(1);
                    let pong = encode_ws_client_frame(0xA, &data, self.frame_seq);
                    let _ = self.stream.write_all(&pong).await;
                }
                0xA => {}
                0x0..=0x2 => {
                    accum.extend_from_slice(&data);
                    if fin {
                        let val: Value = serde_json::from_slice(&accum)
                            .context("invalid JSON frame from MiniCPM-o WS")?;
                        accum.clear();
                        return Ok(Some(self.parse_event(&val)?));
                    }
                }
                _ => {}
            }
        }
    }

    fn parse_event(&mut self, val: &Value) -> Result<MiniCpmDuplexEvent> {
        let etype = val.get("type").and_then(Value::as_str).unwrap_or("");
        match etype {
            "session.created" => Ok(MiniCpmDuplexEvent::SessionCreated {
                session_id: val
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            }),
            "response.unit.started" => Ok(MiniCpmDuplexEvent::UnitStarted),
            "response.output.delta" => {
                let kind = val.get("kind").and_then(Value::as_str).unwrap_or("");
                if kind == "listen" {
                    Ok(MiniCpmDuplexEvent::UnitDone {
                        text: String::new(),
                        reason: "listen".to_string(),
                        is_listen: true,
                    })
                } else if kind == "audio" {
                    let b64 = val.get("audio").and_then(Value::as_str).unwrap_or("");
                    let first = !self.audio_emitted_in_turn;
                    let wav = decode_omni_f32_24k_b64_to_wav(b64, first)?;
                    if !wav.is_empty() {
                        self.audio_emitted_in_turn = true;
                    }
                    Ok(MiniCpmDuplexEvent::AudioWavDelta { data: wav, first })
                } else {
                    let text = val
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    Ok(MiniCpmDuplexEvent::TextDelta(text))
                }
            }
            "response.spoken.delta" => {
                let text = val
                    .get("text")
                    .or_else(|| val.get("delta"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                Ok(MiniCpmDuplexEvent::TextDelta(text))
            }
            "response.spoken.end" => {
                self.audio_emitted_in_turn = false;
                Ok(MiniCpmDuplexEvent::SpokenEnd)
            }
            "response.done" => {
                let text = val
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let reason = val
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let is_listen = reason.eq_ignore_ascii_case("listen")
                    || text.trim().eq_ignore_ascii_case("<|listen|>")
                    || (text.trim().is_empty() && !reason.eq_ignore_ascii_case("turn_end"));
                if !is_listen {
                    self.audio_emitted_in_turn = false;
                }
                Ok(MiniCpmDuplexEvent::UnitDone {
                    text,
                    reason,
                    is_listen,
                })
            }
            "session.closed" | "error" => {
                self.closed = true;
                Ok(MiniCpmDuplexEvent::SessionClosed {
                    reason: val
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or(etype)
                        .to_string(),
                    message: val
                        .get("message")
                        .or_else(|| val.get("error"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                })
            }
            other => Ok(MiniCpmDuplexEvent::Other(other.to_string())),
        }
    }

    /// Gracefully send `session.close` and a WebSocket Close frame.
    pub async fn close(mut self) {
        if !self.closed {
            let _ = self.send_json(&json!({"type": "session.close"})).await;
            self.frame_seq = self.frame_seq.wrapping_add(1);
            let close_frame = encode_ws_client_frame(0x8, &[], self.frame_seq);
            let _ = self.stream.write_all(&close_frame).await;
            self.closed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn encode_server_text(payload: &str) -> Vec<u8> {
        let bytes = payload.as_bytes();
        let mut frame = Vec::with_capacity(bytes.len() + 10);
        frame.push(0x81);
        if bytes.len() < 126 {
            frame.push(bytes.len() as u8);
        } else {
            frame.push(126);
            frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(bytes);
        frame
    }

    async fn read_client_ws_json(sock: &mut TcpStream, buf: &mut Vec<u8>) -> Value {
        let h2 = read_exact_buffered(sock, buf, 2).await.unwrap();
        let masked = (h2[1] & 0x80) != 0;
        let mut len = (h2[1] & 0x7F) as usize;
        if len == 126 {
            let b = read_exact_buffered(sock, buf, 2).await.unwrap();
            len = u16::from_be_bytes([b[0], b[1]]) as usize;
        } else if len == 127 {
            let b = read_exact_buffered(sock, buf, 8).await.unwrap();
            len = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as usize;
        }
        let mask = if masked {
            let m = read_exact_buffered(sock, buf, 4).await.unwrap();
            Some([m[0], m[1], m[2], m[3]])
        } else {
            None
        };
        let mut data = read_exact_buffered(sock, buf, len).await.unwrap();
        if let Some(mk) = mask {
            for (i, b) in data.iter_mut().enumerate() {
                *b ^= mk[i & 3];
            }
        }
        serde_json::from_slice(&data).unwrap()
    }

    #[test]
    fn sha1_matches_rfc6455_test_vector() {
        // RFC 6455 §1.3 official handshake example
        let accept = base64::engine::general_purpose::STANDARD.encode(sha1_digest(
            format!("dGhlIHNhbXBsZSBub25jZQ=={}", WS_GUID).as_bytes(),
        ));
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn f32_24k_audio_decodes_to_valid_wav_and_pcm() {
        let samples: [f32; 4] = [0.0, 0.5, -0.5, 1.5];
        let mut raw = Vec::new();
        for s in samples {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);

        let wav = decode_omni_f32_24k_b64_to_wav(&b64, true).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 8);
        assert_eq!(i16::from_le_bytes([wav[44], wav[45]]), 0);
        assert_eq!(i16::from_le_bytes([wav[50], wav[51]]), 32767);

        let cont = decode_omni_f32_24k_b64_to_wav(&b64, false).unwrap();
        assert_eq!(cont.len(), 8);
    }

    #[tokio::test]
    async fn full_duplex_session_streams_units_and_decodes_text_and_24k_audio() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let hdr_end = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let hdr = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
            let mut extra = buf.split_off(hdr_end);
            let ws_key = hdr
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                })
                .unwrap();
            let accept = base64::engine::general_purpose::STANDARD
                .encode(sha1_digest(format!("{}{}", ws_key, WS_GUID).as_bytes()));
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                accept
            );
            sock.write_all(resp.as_bytes()).await.unwrap();

            let init_msg = read_client_ws_json(&mut sock, &mut extra).await;
            assert_eq!(init_msg["type"], "session.init");
            assert_eq!(init_msg["payload"]["mode"], "full_duplex");
            sock.write_all(&encode_server_text(
                r#"{"type":"session.created","session_id":"sess-duplex-test"}"#,
            ))
            .await
            .unwrap();

            let listen_unit = read_client_ws_json(&mut sock, &mut extra).await;
            assert_eq!(listen_unit["type"], "input.append");
            sock.write_all(&encode_server_text(
                r#"{"type":"response.output.delta","kind":"listen"}"#,
            ))
            .await
            .unwrap();

            let unit_msg = read_client_ws_json(&mut sock, &mut extra).await;
            assert_eq!(unit_msg["type"], "input.append");
            assert_eq!(unit_msg["input"]["sample_rate"], 16000);
            assert!(!unit_msg["input"]["audio"].as_str().unwrap().is_empty());
            assert_eq!(unit_msg["input"]["video_frames"].as_array().unwrap().len(), 1);

            let audio_f32: [f32; 2] = [0.25, -0.25];
            let mut raw = Vec::new();
            for s in audio_f32 {
                raw.extend_from_slice(&s.to_le_bytes());
            }
            let audio_b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
            sock.write_all(&encode_server_text(
                r#"{"type":"response.output.delta","kind":"text","text":"好的，正在打开"}"#,
            ))
            .await
            .unwrap();
            sock.write_all(&encode_server_text(&format!(
                r#"{{"type":"response.output.delta","kind":"audio","audio":"{}"}}"#,
                audio_b64
            )))
            .await
            .unwrap();
            sock.write_all(&encode_server_text(
                r#"{"type":"response.done","reason":"turn_end","text":"好的，正在打开"}"#,
            ))
            .await
            .unwrap();

            let close_msg = read_client_ws_json(&mut sock, &mut extra).await;
            assert_eq!(close_msg["type"], "session.close");
            let _ = tokio::time::timeout(Duration::from_millis(200), sock.read(&mut tmp)).await;
        });

        let cfg = MiniCpmDuplexConfig {
            ws_url: format!("ws://127.0.0.1:{}/backend", port),
            ..Default::default()
        };
        let mut sess = MiniCpmDuplexSession::connect(&cfg).await.unwrap();
        assert_eq!(sess.session_id(), "sess-duplex-test");

        sess.send_unit(&MiniCpmDuplexUnit {
            input_id: "u0".into(),
            audio_f32_16k: vec![0.0; 160],
            frame_jpeg: None,
            max_slice_nums: None,
            force_listen: true,
        })
        .await
        .unwrap();
        assert_eq!(
            sess.next_event().await.unwrap(),
            Some(MiniCpmDuplexEvent::UnitDone {
                text: String::new(),
                reason: "listen".into(),
                is_listen: true,
            })
        );

        sess.send_unit(&MiniCpmDuplexUnit {
            input_id: "u1".into(),
            audio_f32_16k: vec![0.0; 160],
            frame_jpeg: Some(vec![0xFF, 0xD8, 0xFF, 0xD9]),
            max_slice_nums: Some(2),
            force_listen: false,
        })
        .await
        .unwrap();

        assert_eq!(
            sess.next_event().await.unwrap(),
            Some(MiniCpmDuplexEvent::TextDelta("好的，正在打开".into()))
        );
        match sess.next_event().await.unwrap() {
            Some(MiniCpmDuplexEvent::AudioWavDelta { data, first }) => {
                assert!(first);
                assert_eq!(&data[0..4], b"RIFF");
                assert_eq!(data.len(), 44 + 4);
            }
            other => panic!("expected AudioWavDelta, got {:?}", other),
        }
        assert_eq!(
            sess.next_event().await.unwrap(),
            Some(MiniCpmDuplexEvent::UnitDone {
                text: "好的，正在打开".into(),
                reason: "turn_end".into(),
                is_listen: false,
            })
        );
        sess.close().await;
        srv.await.unwrap();
    }
}
