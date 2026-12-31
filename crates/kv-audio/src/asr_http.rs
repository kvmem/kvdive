//! Pluggable HTTP ASR engines (`openai-audio` multipart transcription & `omni-chat`
//! multimodal audio chat completions) plus zero-dependency RIFF/WAVE decoding and resampling.
//!
//! Uses only existing workspace crates (`reqwest`, `serde_json`, `base64`, `uuid`, `tokio`)
//! so `Cargo.lock` stays completely unchanged.

use crate::asr::{clean_asr_text, encode_wav_pcm16_16k, AsrResult};
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use reqwest::Client;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Supported ASR backend selectors (`DIVE_ASR_BACKEND`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsrBackendKind {
    /// Automatic selection: local SenseVoice-Small ONNX if present, else local Qwen3-ASR GGUF.
    Auto,
    /// Local zero-VRAM SenseVoice-Small INT8 ONNX via sherpa-onnx C-API.
    SenseVoice,
    /// Local Qwen3-ASR GGUF via `llama-server`.
    LlamaQwen3,
    /// OpenAI-compatible `POST {url}/v1/audio/transcriptions` multipart WAV upload
    /// (OpenAI Whisper, Groq Whisper, local `whisper.cpp` / `faster-whisper-server` / vLLM).
    OpenAiAudio,
    /// Multimodal audio-input `POST {url}/v1/chat/completions` (`input_audio` base64 WAV)
    /// for Qwen-Omni / MiniCPM-o style servers, with graceful fallback to local SenseVoice.
    OmniChat,
}

impl AsrBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::SenseVoice => "sensevoice",
            Self::LlamaQwen3 => "qwen3",
            Self::OpenAiAudio => "openai-audio",
            Self::OmniChat => "omni-chat",
        }
    }

    pub fn parse_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sensevoice" | "sense-voice" | "sherpa" | "onnx" => Self::SenseVoice,
            "qwen" | "qwen3" | "llama" | "llama-server" => Self::LlamaQwen3,
            "openai-audio" | "openai_audio" | "openai" | "whisper" | "http-whisper" => {
                Self::OpenAiAudio
            }
            "omni-chat" | "omni_chat" | "omni" | "multimodal" => Self::OmniChat,
            _ => Self::Auto,
        }
    }

    pub fn from_env() -> Self {
        std::env::var("DIVE_ASR_BACKEND")
            .ok()
            .map(|v| Self::parse_str(&v))
            .unwrap_or(Self::Auto)
    }
}

/// Whether HTTP ASR backends should fall back to local SenseVoice when assets exist.
pub fn asr_fallback_enabled_from_env() -> bool {
    match std::env::var("DIVE_ASR_FALLBACK") {
        Ok(v) => {
            let t = v.trim();
            t.is_empty()
                || (t != "0" && !t.eq_ignore_ascii_case("false") && !t.eq_ignore_ascii_case("off"))
        }
        Err(_) => true,
    }
}

/// Resolve an OpenAI-compatible audio transcriptions endpoint URL cleanly from a base or full URL.
pub fn resolve_transcriptions_url(raw_base: &str) -> String {
    let trimmed = raw_base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return "https://api.openai.com/v1/audio/transcriptions".to_string();
    }
    if trimmed.ends_with("/audio/transcriptions") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{}/audio/transcriptions", trimmed)
    } else {
        format!("{}/v1/audio/transcriptions", trimmed)
    }
}

/// Resolve an OpenAI-compatible chat completions endpoint URL cleanly from a base or full URL.
pub fn resolve_chat_completions_url(raw_base: &str) -> String {
    let trimmed = raw_base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return "http://127.0.0.1:18200/v1/chat/completions".to_string();
    }
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{}/chat/completions", trimmed)
    } else {
        format!("{}/v1/chat/completions", trimmed)
    }
}

fn is_loopback_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("http://[::1]")
}

fn build_http_client(base_url: &str, timeout_secs: u64) -> Client {
    let mut b = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(timeout_secs.clamp(3, 120)));
    if is_loopback_url(base_url) {
        b = b.no_proxy();
    }
    b.build().unwrap_or_else(|_| Client::new())
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn sanitize_header_field(raw: &str) -> String {
    raw.replace(['\r', '\n', '"'], " ")
}

/// Combine static `DIVE_ASR_PROMPT` and dynamic per-utterance screen-vocab prompt bias.
pub fn merge_asr_prompt(base_prompt: Option<&str>, extra_prompt: Option<&str>) -> Option<String> {
    let a = base_prompt.map(str::trim).filter(|s| !s.is_empty());
    let b = extra_prompt.map(str::trim).filter(|s| !s.is_empty());
    let merged = match (a, b) {
        (Some(p1), Some(p2)) => format!("{} {}", p1, p2),
        (Some(p1), None) => p1.to_string(),
        (None, Some(p2)) => p2.to_string(),
        (None, None) => return None,
    };
    let clipped: String = merged.chars().take(600).collect();
    Some(clipped)
}

/// Construct a standard RFC 7578 `multipart/form-data` payload for `/v1/audio/transcriptions`.
pub fn build_multipart_wav_body(
    boundary: &str,
    wav_bytes: &[u8],
    model: &str,
    language: Option<&str>,
    prompt: Option<&str>,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav_bytes.len() + 512);

    let push_text_field = |buf: &mut Vec<u8>, name: &str, value: &str| {
        buf.extend_from_slice(b"--");
        buf.extend_from_slice(boundary.as_bytes());
        buf.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        buf.extend_from_slice(sanitize_header_field(name).as_bytes());
        buf.extend_from_slice(b"\"\r\n\r\n");
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    };

    push_text_field(&mut body, "model", model);
    push_text_field(&mut body, "response_format", "json");
    if let Some(lang) = language
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("auto"))
    {
        push_text_field(&mut body, "language", lang);
    }
    if let Some(p) = prompt.map(str::trim).filter(|s| !s.is_empty()) {
        push_text_field(&mut body, "prompt", p);
    }

    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(
        b"\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(b"\r\n--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"--\r\n");
    body
}

/// Runtime ASR overrides (persisted in `KV-Dive.settings.json` and hot-swapped from the HUD).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AsrRuntimeConfig {
    pub backend: Option<AsrBackendKind>,
    pub url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub language: Option<String>,
    pub prompt: Option<String>,
}

/// Configuration for `DIVE_ASR_BACKEND=openai-audio`.
#[derive(Debug, Clone)]
pub struct OpenAiAudioConfig {
    pub url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub language: Option<String>,
    pub prompt: Option<String>,
    pub timeout_secs: u64,
}

impl OpenAiAudioConfig {
    pub fn from_env() -> Self {
        Self::from_runtime(&AsrRuntimeConfig::default(), true)
    }

    pub fn from_runtime(cfg: &AsrRuntimeConfig, env_override: bool) -> Self {
        let pick = |env_k: &str, cfg_v: &Option<String>| -> Option<String> {
            let clean_cfg = cfg_v
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if env_override {
                env_non_empty(env_k).or(clean_cfg)
            } else {
                clean_cfg.or_else(|| env_non_empty(env_k))
            }
        };
        let base =
            pick("DIVE_ASR_URL", &cfg.url).unwrap_or_else(|| "https://api.openai.com".to_string());
        let url = resolve_transcriptions_url(&base);
        let model = pick("DIVE_ASR_MODEL", &cfg.model).unwrap_or_else(|| "whisper-1".to_string());
        let api_key = pick("DIVE_ASR_API_KEY", &cfg.api_key).or_else(|| {
            if url.starts_with("https://api.openai.com") {
                env_non_empty("OPENAI_API_KEY")
            } else {
                None
            }
        });
        let language =
            pick("DIVE_ASR_LANG", &cfg.language).filter(|l| !l.eq_ignore_ascii_case("auto"));
        let prompt = pick("DIVE_ASR_PROMPT", &cfg.prompt);
        let timeout_secs = std::env::var("DIVE_ASR_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(18)
            .clamp(3, 120);
        Self {
            url,
            model,
            api_key,
            language,
            prompt,
            timeout_secs,
        }
    }
}

/// Pluggable HTTP ASR backend speaking OpenAI `/v1/audio/transcriptions` multipart WAV upload.
pub struct OpenAiAudioBackend {
    cfg: OpenAiAudioConfig,
    http: Client,
}

impl OpenAiAudioBackend {
    pub fn new(cfg: OpenAiAudioConfig) -> Self {
        let http = build_http_client(&cfg.url, cfg.timeout_secs);
        Self { cfg, http }
    }

    pub fn config(&self) -> &OpenAiAudioConfig {
        &self.cfg
    }

    pub async fn transcribe(
        &self,
        pcm: &[u8],
        prompt_override: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<AsrResult> {
        if cancel.is_cancelled() {
            return Err(anyhow!("ASR cancelled"));
        }
        if pcm.is_empty() {
            return Ok(AsrResult {
                text: String::new(),
                ms: 0,
                audio_ms: 0,
            });
        }
        let t0 = Instant::now();
        let audio_ms = (pcm.len() / 32) as u64;
        let wav = encode_wav_pcm16_16k(pcm);
        let boundary = format!("----kvdive-asr-{}", uuid::Uuid::new_v4().simple());
        let merged_prompt = merge_asr_prompt(self.cfg.prompt.as_deref(), prompt_override);
        let body = build_multipart_wav_body(
            &boundary,
            &wav,
            &self.cfg.model,
            self.cfg.language.as_deref(),
            merged_prompt.as_deref(),
        );

        let mut req = self
            .http
            .post(&self.cfg.url)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={}", boundary),
            )
            .timeout(Duration::from_secs(self.cfg.timeout_secs))
            .body(body);

        if let Some(ref key) = self.cfg.api_key {
            req = req.header("authorization", format!("Bearer {}", key));
        }

        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("ASR cancelled")),
            r = req.send() => r.context("openai-audio HTTP request failed")?,
        };
        let status = resp.status();
        let raw_body = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("ASR cancelled")),
            b = resp.text() => b.context("openai-audio response read failed")?,
        };
        if !status.is_success() {
            let preview: String = raw_body.chars().take(180).collect();
            return Err(anyhow!("openai-audio HTTP {}: {}", status, preview));
        }

        let text = parse_openai_audio_response(&raw_body);
        Ok(AsrResult {
            text: clean_asr_text(&text),
            ms: t0.elapsed().as_millis() as u64,
            audio_ms,
        })
    }
}

pub fn parse_openai_audio_response(raw_body: &str) -> String {
    let trimmed = raw_body.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(t) = val.get("text").and_then(|v| v.as_str()) {
            return t.trim().to_string();
        }
        if let Some(t) = val
            .get("result")
            .and_then(|r| r.get("text"))
            .and_then(|v| v.as_str())
        {
            return t.trim().to_string();
        }
    }
    trimmed.to_string()
}

/// Configuration for `DIVE_ASR_BACKEND=omni-chat` (multimodal `input_audio` chat completions).
#[derive(Debug, Clone)]
pub struct OmniChatConfig {
    pub url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub prompt: Option<String>,
    pub timeout_secs: u64,
}

impl OmniChatConfig {
    pub fn from_env() -> Self {
        Self::from_runtime(&AsrRuntimeConfig::default(), true)
    }

    pub fn from_runtime(cfg: &AsrRuntimeConfig, env_override: bool) -> Self {
        let pick = |env_k: &str, cfg_v: &Option<String>| -> Option<String> {
            let clean_cfg = cfg_v
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if env_override {
                env_non_empty(env_k).or(clean_cfg)
            } else {
                clean_cfg.or_else(|| env_non_empty(env_k))
            }
        };
        let base = pick("DIVE_ASR_URL", &cfg.url)
            .or_else(|| env_non_empty("KVMEM_URL"))
            .or_else(|| env_non_empty("DIVE_KVMEM_URL"))
            .unwrap_or_else(|| "http://127.0.0.1:18200".to_string());
        let url = resolve_chat_completions_url(&base);
        let model = pick("DIVE_ASR_MODEL", &cfg.model)
            .or_else(|| env_non_empty("KVMEM_MODEL"))
            .unwrap_or_else(|| "qwen-omni".to_string());
        let api_key = pick("DIVE_ASR_API_KEY", &cfg.api_key);
        let prompt = pick("DIVE_ASR_PROMPT", &cfg.prompt);
        let timeout_secs = std::env::var("DIVE_ASR_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(18)
            .clamp(3, 120);
        Self {
            url,
            model,
            api_key,
            prompt,
            timeout_secs,
        }
    }
}

/// Build the OpenAI-compatible multimodal `input_audio` payload for Qwen-Omni / MiniCPM-o servers.
pub fn build_omni_chat_payload(wav_bytes: &[u8], model: &str, prompt: Option<&str>) -> Value {
    let wav_b64 = base64::engine::general_purpose::STANDARD.encode(wav_bytes);
    let instruction = match prompt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(extra) => format!(
            "Transcribe the user's speech verbatim without extra commentary. Context vocabulary: {}",
            extra
        ),
        None => "Transcribe the user's speech verbatim without extra commentary.".to_string(),
    };
    json!({
        "model": model,
        "temperature": 0,
        "max_tokens": 256,
        "stream": false,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": instruction },
                {
                    "type": "input_audio",
                    "input_audio": { "data": wav_b64, "format": "wav" }
                }
            ]
        }]
    })
}

/// Parse text content from an OpenAI-compatible `/v1/chat/completions` JSON response.
pub fn parse_omni_chat_response(val: &Value) -> Result<String> {
    let content = &val["choices"][0]["message"]["content"];
    if let Some(s) = content.as_str() {
        return Ok(clean_asr_text(s));
    }
    if let Some(parts) = content.as_array() {
        let mut out = String::new();
        for part in parts {
            if let Some(txt) = part.get("text").and_then(|t| t.as_str()) {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(txt.trim());
            }
        }
        return Ok(clean_asr_text(&out));
    }
    Err(anyhow!(
        "omni-chat response missing choices[0].message.content"
    ))
}

/// Pluggable HTTP ASR backend using multimodal `input_audio` in `/v1/chat/completions`.
pub struct OmniChatBackend {
    cfg: OmniChatConfig,
    http: Client,
}

impl OmniChatBackend {
    pub fn new(cfg: OmniChatConfig) -> Self {
        let http = build_http_client(&cfg.url, cfg.timeout_secs);
        Self { cfg, http }
    }

    pub fn config(&self) -> &OmniChatConfig {
        &self.cfg
    }

    pub async fn transcribe(
        &self,
        pcm: &[u8],
        prompt_override: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<AsrResult> {
        if cancel.is_cancelled() {
            return Err(anyhow!("ASR cancelled"));
        }
        if pcm.is_empty() {
            return Ok(AsrResult {
                text: String::new(),
                ms: 0,
                audio_ms: 0,
            });
        }
        let t0 = Instant::now();
        let audio_ms = (pcm.len() / 32) as u64;
        let wav = encode_wav_pcm16_16k(pcm);
        let merged_prompt = merge_asr_prompt(self.cfg.prompt.as_deref(), prompt_override);
        let payload = build_omni_chat_payload(&wav, &self.cfg.model, merged_prompt.as_deref());

        let mut req = self
            .http
            .post(&self.cfg.url)
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(self.cfg.timeout_secs))
            .json(&payload);
        if let Some(ref key) = self.cfg.api_key {
            req = req.header("authorization", format!("Bearer {}", key));
        }

        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("ASR cancelled")),
            r = req.send() => r.context("omni-chat HTTP request failed")?,
        };
        let status = resp.status();
        let raw_body = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("ASR cancelled")),
            b = resp.text() => b.context("omni-chat response read failed")?,
        };
        if !status.is_success() {
            let preview: String = raw_body.chars().take(180).collect();
            return Err(anyhow!("omni-chat HTTP {}: {}", status, preview));
        }
        let val: Value = serde_json::from_str(&raw_body).context("omni-chat JSON decode failed")?;
        let text = parse_omni_chat_response(&val)?;
        Ok(AsrResult {
            text,
            ms: t0.elapsed().as_millis() as u64,
            audio_ms,
        })
    }
}

// ---------------------------------------------------------------------------
// Clean RIFF/WAVE decoder + anti-aliased resampler to 16 kHz mono s16le PCM
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DecodedWav {
    pub input_sample_rate: u32,
    pub input_channels: u16,
    pub input_bits_per_sample: u16,
    pub input_duration_ms: u64,
    pub pcm16_16k: Vec<u8>,
}

/// Decode a RIFF/WAVE file (16-bit PCM or 32-bit float, mono or multi-channel, 16 kHz / 48 kHz /
/// arbitrary sample rate) into 16 kHz mono signed 16-bit little-endian PCM bytes.
pub fn decode_wav_to_pcm16_16k(bytes: &[u8]) -> Result<DecodedWav> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(anyhow!("Invalid WAV header (expected RIFF/WAVE)"));
    }

    let mut pos = 12usize;
    let mut audio_format: Option<u16> = None;
    let mut channels: Option<u16> = None;
    let mut sample_rate: Option<u32> = None;
    let mut bits_per_sample: Option<u16> = None;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let payload_start = pos + 8;
        let payload_end = payload_start.saturating_add(size).min(bytes.len());
        let payload = &bytes[payload_start..payload_end];

        if id == b"fmt " && payload.len() >= 16 {
            audio_format = Some(u16::from_le_bytes([payload[0], payload[1]]));
            channels = Some(u16::from_le_bytes([payload[2], payload[3]]));
            sample_rate = Some(u32::from_le_bytes([
                payload[4], payload[5], payload[6], payload[7],
            ]));
            bits_per_sample = Some(u16::from_le_bytes([payload[14], payload[15]]));
        } else if id == b"data" {
            data_slice = Some(payload);
        }

        // RIFF chunks are padded to even byte boundaries.
        let padded = size.saturating_add(size & 1);
        pos = payload_start.saturating_add(padded);
    }

    let fmt = audio_format.ok_or_else(|| anyhow!("WAV missing fmt chunk"))?;
    let ch = channels
        .filter(|&c| c >= 1)
        .ok_or_else(|| anyhow!("WAV invalid channel count"))?;
    let sr = sample_rate
        .filter(|r| (8000..=384_000).contains(r))
        .ok_or_else(|| anyhow!("WAV unsupported sample rate: {:?}", sample_rate))?;
    let bps = bits_per_sample.ok_or_else(|| anyhow!("WAV missing bits_per_sample"))?;
    let raw = data_slice.ok_or_else(|| anyhow!("WAV missing data chunk"))?;

    // Extract mono f32 samples in -1.0..=1.0
    let mono_f32: Vec<f32> = match (fmt, bps) {
        (1, 16) => {
            let bytes_per_frame = 2 * usize::from(ch);
            let frames = raw.len() / bytes_per_frame;
            let mut out = Vec::with_capacity(frames);
            for f in 0..frames {
                let mut acc = 0.0f32;
                for c in 0..usize::from(ch) {
                    let off = f * bytes_per_frame + c * 2;
                    let s = i16::from_le_bytes([raw[off], raw[off + 1]]) as f32 / 32768.0;
                    acc += s;
                }
                out.push(acc / f32::from(ch));
            }
            out
        }
        (3, 32) => {
            let bytes_per_frame = 4 * usize::from(ch);
            let frames = raw.len() / bytes_per_frame;
            let mut out = Vec::with_capacity(frames);
            for f in 0..frames {
                let mut acc = 0.0f32;
                for c in 0..usize::from(ch) {
                    let off = f * bytes_per_frame + c * 4;
                    let s =
                        f32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
                    acc += s.clamp(-1.0, 1.0);
                }
                out.push(acc / f32::from(ch));
            }
            out
        }
        _ => {
            return Err(anyhow!(
                "Unsupported WAV format={} bits_per_sample={} (expected PCM16 or IEEE Float32)",
                fmt,
                bps
            ));
        }
    };

    let input_duration_ms = if sr > 0 {
        ((mono_f32.len() as u64) * 1000) / u64::from(sr)
    } else {
        0
    };

    let resampled_16k = resample_mono_to_16k(&mono_f32, sr);
    let mut pcm16_16k = Vec::with_capacity(resampled_16k.len() * 2);
    for s in resampled_16k {
        let v = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        pcm16_16k.extend_from_slice(&v.to_le_bytes());
    }

    Ok(DecodedWav {
        input_sample_rate: sr,
        input_channels: ch,
        input_bits_per_sample: bps,
        input_duration_ms,
        pcm16_16k,
    })
}

/// Resample mono `f32` audio from `src_hz` to 16 kHz.
/// Uses a clean 7-tap low-pass anti-aliasing FIR decimation filter for exact 48 kHz -> 16 kHz
/// (3:1 integer decimation) and an area-averaging fractional resampler for other sample rates.
pub fn resample_mono_to_16k(samples: &[f32], src_hz: u32) -> Vec<f32> {
    const TARGET_HZ: u32 = 16_000;
    if samples.is_empty() || src_hz == TARGET_HZ {
        return samples.to_vec();
    }
    if src_hz == 48_000 {
        // 7-tap symmetric low-pass kernel (cutoff ~7.2 kHz @ 48 kHz, sum = 1.0)
        const KERNEL: [f32; 7] = [0.05, 0.11, 0.21, 0.26, 0.21, 0.11, 0.05];
        let out_len = samples.len() / 3;
        let mut out = Vec::with_capacity(out_len);
        let n = samples.len() as isize;
        for i in 0..out_len {
            let center = (i * 3) as isize;
            let mut acc = 0.0f32;
            for (k_idx, &w) in KERNEL.iter().enumerate() {
                let idx = (center + k_idx as isize - 3).clamp(0, n - 1) as usize;
                acc += samples[idx] * w;
            }
            out.push(acc);
        }
        return out;
    }

    // General area-averaging resampler (same energy-preserving scheme as cpal capture)
    let est_len = ((samples.len() as u64) * u64::from(TARGET_HZ) / u64::from(src_hz)) as usize;
    let mut out = Vec::with_capacity(est_len + 2);
    let mut sum = 0.0f32;
    let mut remaining = src_hz;
    for &sample in samples {
        let mut ticks = TARGET_HZ;
        while ticks > 0 {
            let used = ticks.min(remaining);
            ticks -= used;
            remaining -= used;
            sum += sample * used as f32;
            if remaining == 0 {
                out.push(sum / src_hz as f32);
                remaining = src_hz;
                sum = 0.0;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_one_shot_http(
        status: &'static str,
        content_type: &'static str,
        body: String,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            loop {
                let n = sock.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if expected_total.is_none() {
                    if let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]).to_ascii_lowercase();
                        let cl = hdr_str
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        expected_total = Some(hdr_end + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total {
                    if buf.len() >= tot {
                        break;
                    }
                }
            }
            let resp = format!(
                "HTTP/1.1 {}\r\nContent-Type: {}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                status,
                content_type,
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            String::from_utf8_lossy(&buf).into_owned()
        });
        (format!("http://{}", addr), handle)
    }

    #[test]
    fn resolves_openai_and_omni_urls_cleanly() {
        assert_eq!(
            resolve_transcriptions_url("https://api.openai.com"),
            "https://api.openai.com/v1/audio/transcriptions"
        );
        assert_eq!(
            resolve_transcriptions_url("https://api.groq.com/openai/v1/"),
            "https://api.groq.com/openai/v1/audio/transcriptions"
        );
        assert_eq!(
            resolve_transcriptions_url("http://127.0.0.1:8000/v1/audio/transcriptions"),
            "http://127.0.0.1:8000/v1/audio/transcriptions"
        );
        assert_eq!(
            resolve_chat_completions_url("http://127.0.0.1:18200"),
            "http://127.0.0.1:18200/v1/chat/completions"
        );
        assert_eq!(
            resolve_chat_completions_url("http://127.0.0.1:18200/v1"),
            "http://127.0.0.1:18200/v1/chat/completions"
        );
        assert_eq!(
            resolve_chat_completions_url("http://127.0.0.1:18200/v1/chat/completions"),
            "http://127.0.0.1:18200/v1/chat/completions"
        );
    }

    #[test]
    fn multipart_wav_body_includes_model_prompt_lang_and_wav_payload() {
        let wav = encode_wav_pcm16_16k(&[1u8, 2, 3, 4]);
        let body = build_multipart_wav_body(
            "TESTBOUNDARY",
            &wav,
            "whisper-large-v3-turbo",
            Some("zh"),
            Some("3. Pending, Q4_Budget.xlsx"),
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("--TESTBOUNDARY\r\n"));
        assert!(text.contains("name=\"model\"\r\n\r\nwhisper-large-v3-turbo\r\n"));
        assert!(text.contains("name=\"language\"\r\n\r\nzh\r\n"));
        assert!(text.contains("name=\"prompt\"\r\n\r\n3. Pending, Q4_Budget.xlsx\r\n"));
        assert!(text.contains(
            "name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF"
        ));
        assert!(text.ends_with("--TESTBOUNDARY--\r\n"));
    }

    #[test]
    fn omni_chat_payload_encodes_input_audio_wav_and_vocab_prompt() {
        let wav = encode_wav_pcm16_16k(&[0u8; 32]);
        let payload = build_omni_chat_payload(&wav, "qwen-omni-test", Some("KV-Dive, 3. Pending"));
        assert_eq!(payload["model"], "qwen-omni-test");
        let content = payload["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert!(content[0]["text"]
            .as_str()
            .unwrap()
            .contains("KV-Dive, 3. Pending"));
        assert_eq!(content[1]["type"], "input_audio");
        assert_eq!(content[1]["input_audio"]["format"], "wav");
        let b64 = content[1]["input_audio"]["data"].as_str().unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        assert_eq!(decoded, wav);
    }

    #[tokio::test]
    async fn openai_audio_backend_posts_multipart_and_parses_json_response() {
        let (base, req_handle) = spawn_one_shot_http(
            "200 OK",
            "application/json",
            r#"{"text":"把 3. Pending 改成 3. Shipped"}"#.to_string(),
        )
        .await;
        let backend = OpenAiAudioBackend::new(OpenAiAudioConfig {
            url: resolve_transcriptions_url(&base),
            model: "whisper-large-v3-turbo".into(),
            api_key: Some("bearer-demo-token".into()),
            language: Some("zh".into()),
            prompt: Some("KV-Dive".into()),
            timeout_secs: 5,
        });
        let pcm = vec![0u8; 3200];
        let res = backend
            .transcribe(&pcm, Some("3. Pending"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(res.text, "把 3. Pending 改成 3. Shipped");
        assert_eq!(res.audio_ms, 100);

        let raw_req = req_handle.await.unwrap();
        assert!(raw_req.starts_with("POST /v1/audio/transcriptions HTTP/1.1"));
        assert!(raw_req
            .to_ascii_lowercase()
            .contains("authorization: bearer bearer-demo-token"));
        assert!(raw_req.contains("whisper-large-v3-turbo"));
        assert!(raw_req.contains("KV-Dive 3. Pending"));
    }

    #[tokio::test]
    async fn omni_chat_backend_posts_input_audio_and_parses_response() {
        let (base, req_handle) = spawn_one_shot_http(
            "200 OK",
            "application/json",
            r#"{"choices":[{"message":{"content":"<|zh|>打开设置页面"}}]}"#.to_string(),
        )
        .await;
        let backend = OmniChatBackend::new(OmniChatConfig {
            url: resolve_chat_completions_url(&base),
            model: "qwen-omni".into(),
            api_key: None,
            prompt: None,
            timeout_secs: 5,
        });
        let pcm = vec![0u8; 3200];
        let res = backend
            .transcribe(&pcm, None, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(res.text, "打开设置页面");

        let raw_req = req_handle.await.unwrap();
        assert!(raw_req.starts_with("POST /v1/chat/completions HTTP/1.1"));
        assert!(raw_req.contains("\"input_audio\""));
        assert!(raw_req.contains("\"qwen-omni\""));
    }

    #[tokio::test]
    async fn http_backends_return_err_on_500_for_fallback_handling() {
        let (base, _h) = spawn_one_shot_http(
            "500 Internal Server Error",
            "text/plain",
            "model overloaded".to_string(),
        )
        .await;
        let backend = OmniChatBackend::new(OmniChatConfig {
            url: resolve_chat_completions_url(&base),
            model: "qwen-omni".into(),
            api_key: None,
            prompt: None,
            timeout_secs: 5,
        });
        let err = backend
            .transcribe(&vec![0u8; 3200], None, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[test]
    fn decodes_and_resamples_48khz_mono_wav_to_16khz() {
        // Synthesize 0.5s of 440Hz sine at 48kHz mono PCM16 (24000 samples -> 8000 samples @ 16kHz)
        let n48 = 24_000usize;
        let mut pcm48 = Vec::with_capacity(n48 * 2);
        for i in 0..n48 {
            let t = i as f32 / 48_000.0;
            let s = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 16000.0) as i16;
            pcm48.extend_from_slice(&s.to_le_bytes());
        }
        let mut wav = Vec::with_capacity(44 + pcm48.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + pcm48.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&96_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm48.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm48);

        let dec = decode_wav_to_pcm16_16k(&wav).unwrap();
        assert_eq!(dec.input_sample_rate, 48_000);
        assert_eq!(dec.input_channels, 1);
        assert_eq!(dec.input_duration_ms, 500);
        assert_eq!(dec.pcm16_16k.len(), 8000 * 2);
        let rms = crate::pcm_s16le_rms(&dec.pcm16_16k);
        assert!(rms > 0.25 && rms < 0.45, "unexpected resampled RMS {}", rms);
    }

    #[test]
    fn runtime_asr_config_applies_url_model_lang_and_prompt() {
        let rt = AsrRuntimeConfig {
            backend: Some(AsrBackendKind::OpenAiAudio),
            url: Some("https://api.example.com/openai".into()),
            model: Some("whisper-large-v3-turbo".into()),
            api_key: Some("test-key-123".into()),
            language: Some("zh".into()),
            prompt: Some("KV-Dive, Excalidraw".into()),
        };
        let oa = OpenAiAudioConfig::from_runtime(&rt, false);
        assert_eq!(oa.url, "https://api.example.com/openai/v1/audio/transcriptions");
        assert_eq!(oa.model, "whisper-large-v3-turbo");
        assert_eq!(oa.api_key.as_deref(), Some("test-key-123"));
        assert_eq!(oa.language.as_deref(), Some("zh"));
        assert_eq!(oa.prompt.as_deref(), Some("KV-Dive, Excalidraw"));

        let auto_rt = AsrRuntimeConfig {
            language: Some("auto".into()),
            ..rt
        };
        let oa_auto = OpenAiAudioConfig::from_runtime(&auto_rt, false);
        assert!(oa_auto.language.is_none());
    }
}
