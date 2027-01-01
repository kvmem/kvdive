use crate::asr_http::{
    asr_fallback_enabled_from_env, AsrBackendKind, AsrRuntimeConfig, OmniChatBackend,
    OmniChatConfig, OpenAiAudioBackend, OpenAiAudioConfig,
};
use crate::vad::{find_sherpa_lib, SherpaLib, SherpaOfflineApi};
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use reqwest::Client;
use serde_json::{json, Value};
use std::ffi::{c_char, c_void, CStr, CString};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[derive(Debug, Clone)]
pub struct AsrResult {
    pub text: String,
    pub ms: u64,
    pub audio_ms: u64,
}

pub fn find_sensevoice_assets(audio_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let dir = audio_dir.join("sense-voice");
    let tokens = dir.join("tokens.txt");
    if !tokens.is_file() {
        return None;
    }
    let model = ["model.int8.onnx", "model.onnx"]
        .into_iter()
        .map(|name| dir.join(name))
        .find(|p| p.is_file())?;
    Some((model, tokens))
}

pub fn has_qwen_asr_assets(audio_dir: &Path) -> bool {
    let exe = audio_dir.join("gg").join(if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    });
    exe.is_file()
        && audio_dir.join("gg/Qwen3-ASR-0.6B-Q8_0.gguf").is_file()
        && audio_dir
            .join("gg/mmproj-Qwen3-ASR-0.6B-Q8_0.gguf")
            .is_file()
}

// ---------------------------------------------------------------------------
// In-process SenseVoice-Small INT8 ONNX via sherpa-onnx >= 2.0 C-API
// Exact layout matches sherpa-onnx v2.0.4 c-api.h (verified by unit test).
// ---------------------------------------------------------------------------

#[repr(C)]
struct SherpaOnnxFeatureConfig {
    sample_rate: i32,
    feature_dim: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineTransducerModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    joiner: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineParaformerModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineNemoEncDecCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineWhisperModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    language: *const c_char,
    task: *const c_char,
    tail_paddings: i32,
    enable_token_timestamps: i32,
    enable_segment_timestamps: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineTdnnModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineSenseVoiceModelConfig {
    model: *const c_char,
    language: *const c_char,
    use_itn: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineMoonshineModelConfig {
    preprocessor: *const c_char,
    encoder: *const c_char,
    uncached_decoder: *const c_char,
    cached_decoder: *const c_char,
    merged_decoder: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineFireRedAsrModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineDolphinModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineZipformerCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineCanaryModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    src_lang: *const c_char,
    tgt_lang: *const c_char,
    use_pnc: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineWenetCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineOmnilingualAsrCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineMedAsrCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineFunASRNanoModelConfig {
    encoder_adaptor: *const c_char,
    llm: *const c_char,
    embedding: *const c_char,
    tokenizer: *const c_char,
    system_prompt: *const c_char,
    user_prompt: *const c_char,
    max_new_tokens: i32,
    temperature: f32,
    top_p: f32,
    seed: i32,
    language: *const c_char,
    itn: i32,
    hotwords: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineFireRedAsrCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineQwen3ASRModelConfig {
    conv_frontend: *const c_char,
    encoder: *const c_char,
    decoder: *const c_char,
    tokenizer: *const c_char,
    max_total_len: i32,
    max_new_tokens: i32,
    temperature: f32,
    top_p: f32,
    seed: i32,
    hotwords: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineCohereTranscribeModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    language: *const c_char,
    use_punct: i32,
    use_itn: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineW2vBertCtcModelConfig {
    model: *const c_char,
}

#[repr(C)]
struct SherpaOnnxKaldiModelConfig {
    model_dir: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineModelConfig {
    transducer: SherpaOnnxOfflineTransducerModelConfig,
    paraformer: SherpaOnnxOfflineParaformerModelConfig,
    nemo_ctc: SherpaOnnxOfflineNemoEncDecCtcModelConfig,
    whisper: SherpaOnnxOfflineWhisperModelConfig,
    tdnn: SherpaOnnxOfflineTdnnModelConfig,
    tokens: *const c_char,
    num_threads: i32,
    debug: i32,
    provider: *const c_char,
    model_type: *const c_char,
    modeling_unit: *const c_char,
    bpe_vocab: *const c_char,
    telespeech_ctc: *const c_char,
    sense_voice: SherpaOnnxOfflineSenseVoiceModelConfig,
    moonshine: SherpaOnnxOfflineMoonshineModelConfig,
    fire_red_asr: SherpaOnnxOfflineFireRedAsrModelConfig,
    dolphin: SherpaOnnxOfflineDolphinModelConfig,
    zipformer_ctc: SherpaOnnxOfflineZipformerCtcModelConfig,
    canary: SherpaOnnxOfflineCanaryModelConfig,
    wenet_ctc: SherpaOnnxOfflineWenetCtcModelConfig,
    omnilingual: SherpaOnnxOfflineOmnilingualAsrCtcModelConfig,
    medasr: SherpaOnnxOfflineMedAsrCtcModelConfig,
    funasr_nano: SherpaOnnxOfflineFunASRNanoModelConfig,
    fire_red_asr_ctc: SherpaOnnxOfflineFireRedAsrCtcModelConfig,
    qwen3_asr: SherpaOnnxOfflineQwen3ASRModelConfig,
    cohere_transcribe: SherpaOnnxOfflineCohereTranscribeModelConfig,
    w2v_bert_ctc: SherpaOnnxOfflineW2vBertCtcModelConfig,
    kaldi: SherpaOnnxKaldiModelConfig,
}

#[repr(C)]
struct SherpaOnnxOfflineLMConfig {
    model: *const c_char,
    scale: f32,
}

#[repr(C)]
struct SherpaOnnxHomophoneReplacerConfig {
    dict_dir: *const c_char,
    lexicon: *const c_char,
    rule_fsts: *const c_char,
}

#[repr(C)]
struct SherpaOnnxOfflineCtcFstDecoderConfig {
    graph: *const c_char,
    max_active: i32,
}

#[repr(C)]
struct SherpaOnnxOfflineRecognizerConfig {
    feat_config: SherpaOnnxFeatureConfig,
    model_config: SherpaOnnxOfflineModelConfig,
    lm_config: SherpaOnnxOfflineLMConfig,
    decoding_method: *const c_char,
    max_active_paths: i32,
    hotwords_file: *const c_char,
    hotwords_score: f32,
    rule_fsts: *const c_char,
    rule_fars: *const c_char,
    blank_penalty: f32,
    hr: SherpaOnnxHomophoneReplacerConfig,
    ctc_fst_decoder_config: SherpaOnnxOfflineCtcFstDecoderConfig,
}

struct SenseVoiceHandle {
    _lib: Arc<SherpaLib>,
    api: SherpaOfflineApi,
    recognizer: *mut c_void,
}

unsafe impl Send for SenseVoiceHandle {}

impl Drop for SenseVoiceHandle {
    fn drop(&mut self) {
        if !self.recognizer.is_null() {
            unsafe {
                (self.api.destroy_recognizer)(self.recognizer);
            }
        }
    }
}

impl SenseVoiceHandle {
    fn create(
        lib: Arc<SherpaLib>,
        model_path: &Path,
        tokens_path: &Path,
        language: Option<&str>,
    ) -> Result<Self> {
        if !lib.is_v2() {
            return Err(anyhow!(
                "SenseVoice in-process ASR requires sherpa-onnx >= 2.0 (found '{}')",
                lib.version()
            ));
        }
        let api = lib
            .offline_api()
            .ok_or_else(|| anyhow!("sherpa-onnx library missing offline recognizer symbols"))?;

        let model_c = CString::new(model_path.to_string_lossy().as_bytes())?;
        let tokens_c = CString::new(tokens_path.to_string_lossy().as_bytes())?;
        let lang = language
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                std::env::var("DIVE_ASR_LANG")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "auto".into());
        let lang_c = CString::new(lang)?;
        let provider_c = CString::new("cpu")?;
        let decoding_c = CString::new("greedy_search")?;
        let threads = std::env::var("DIVE_ASR_THREADS")
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(4)
            .clamp(1, 16);

        let mut cfg: SherpaOnnxOfflineRecognizerConfig = unsafe { std::mem::zeroed() };
        cfg.feat_config.sample_rate = 16000;
        cfg.feat_config.feature_dim = 80;
        cfg.model_config.sense_voice.model = model_c.as_ptr();
        cfg.model_config.sense_voice.language = lang_c.as_ptr();
        cfg.model_config.sense_voice.use_itn = 1;
        cfg.model_config.tokens = tokens_c.as_ptr();
        cfg.model_config.num_threads = threads;
        cfg.model_config.debug = 0;
        cfg.model_config.provider = provider_c.as_ptr();
        cfg.decoding_method = decoding_c.as_ptr();

        let recognizer = unsafe {
            (api.create_recognizer)((&cfg as *const SherpaOnnxOfflineRecognizerConfig).cast())
        };
        if recognizer.is_null() {
            return Err(anyhow!(
                "SherpaOnnxCreateOfflineRecognizer returned null for {}",
                model_path.display()
            ));
        }
        Ok(Self {
            _lib: lib,
            api,
            recognizer,
        })
    }

    fn decode_pcm16(&self, pcm: &[u8]) -> Result<String> {
        let n = pcm.len() / 2;
        let mut samples = Vec::with_capacity(n);
        for i in 0..n {
            samples.push(i16::from_le_bytes([pcm[2 * i], pcm[2 * i + 1]]) as f32 / 32768.0);
        }
        if samples.is_empty() {
            return Ok(String::new());
        }
        unsafe {
            let stream = (self.api.create_stream)(self.recognizer);
            if stream.is_null() {
                return Err(anyhow!("SherpaOnnxCreateOfflineStream returned null"));
            }
            (self.api.accept_waveform)(stream, 16000, samples.as_ptr(), samples.len() as i32);
            (self.api.decode_stream)(self.recognizer, stream);
            let json_ptr = (self.api.get_result_json)(stream);
            let raw_json = if json_ptr.is_null() {
                String::new()
            } else {
                let s = CStr::from_ptr(json_ptr).to_string_lossy().into_owned();
                (self.api.destroy_result_json)(json_ptr);
                s
            };
            (self.api.destroy_stream)(stream);

            let text = serde_json::from_str::<Value>(&raw_json)
                .ok()
                .and_then(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_owned))
                .unwrap_or(raw_json);
            Ok(clean_asr_text(&text))
        }
    }
}

struct SenseVoiceBackend {
    audio_dir: PathBuf,
    model_path: PathBuf,
    tokens_path: PathBuf,
    language: Option<String>,
    shared_lib: Option<Arc<SherpaLib>>,
    handle: Arc<StdMutex<Option<SenseVoiceHandle>>>,
}

impl SenseVoiceBackend {
    async fn ensure_loaded(&self, force_reload: bool) -> Result<u64> {
        {
            let guard = self
                .handle
                .lock()
                .map_err(|_| anyhow!("SenseVoice mutex poisoned"))?;
            if !force_reload && guard.is_some() {
                return Ok(0);
            }
        }
        let audio_dir = self.audio_dir.clone();
        let model_path = self.model_path.clone();
        let tokens_path = self.tokens_path.clone();
        let language = self.language.clone();
        let shared_lib = self.shared_lib.clone();
        let handle_slot = self.handle.clone();
        tokio::task::spawn_blocking(move || -> Result<u64> {
            let mut guard = handle_slot
                .lock()
                .map_err(|_| anyhow!("SenseVoice mutex poisoned"))?;
            if !force_reload && guard.is_some() {
                return Ok(0);
            }
            *guard = None;
            let t0 = Instant::now();
            let lib = match shared_lib {
                Some(l) => l,
                None => {
                    let lib_path = find_sherpa_lib(&audio_dir).ok_or_else(|| {
                        anyhow!(
                            "sherpa-onnx C-API shared library not found under {}",
                            audio_dir.display()
                        )
                    })?;
                    SherpaLib::load(&lib_path)?
                }
            };
            let handle =
                SenseVoiceHandle::create(lib, &model_path, &tokens_path, language.as_deref())?;
            *guard = Some(handle);
            Ok(t0.elapsed().as_millis() as u64)
        })
        .await
        .context("SenseVoice loader task panicked")?
    }

    async fn transcribe(&self, pcm: &[u8], cancel: CancellationToken) -> Result<AsrResult> {
        if cancel.is_cancelled() {
            return Err(anyhow!("ASR cancelled"));
        }
        self.ensure_loaded(false).await?;
        let handle = self.handle.clone();
        let pcm_owned = pcm.to_vec();
        let audio_ms = (pcm.len() / 32) as u64;
        let t0 = Instant::now();
        let decode_fut = tokio::task::spawn_blocking(move || {
            let guard = handle
                .lock()
                .map_err(|_| anyhow!("SenseVoice mutex poisoned"))?;
            let h = guard
                .as_ref()
                .ok_or_else(|| anyhow!("SenseVoice recognizer not loaded"))?;
            h.decode_pcm16(&pcm_owned)
        });
        let text = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("ASR cancelled")),
            res = decode_fut => res.context("SenseVoice worker panicked")??,
        };
        Ok(AsrResult {
            text,
            ms: t0.elapsed().as_millis() as u64,
            audio_ms,
        })
    }

    fn shutdown(&self) {
        if let Ok(mut guard) = self.handle.lock() {
            *guard = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Qwen3-ASR via local llama-server HTTP backend (Windows / GGUF fallback)
// ---------------------------------------------------------------------------

struct ServerInner {
    child: Option<Child>,
    host: Option<String>,
    req_count: usize,
}

impl Drop for ServerInner {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct LlamaAsrBackend {
    gg_dir: PathBuf,
    api_key: String,
    recycle_after: usize,
    http: Client,
    inner: Arc<Mutex<ServerInner>>,
}

impl LlamaAsrBackend {
    fn new(gg_dir: PathBuf) -> Self {
        let recycle_after = std::env::var("DIVE_ASR_RECYCLE_REQS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(80usize)
            .max(20);
        let http = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(4))
            .build()
            .expect("asr http client");
        Self {
            gg_dir,
            api_key: uuid::Uuid::new_v4().to_string(),
            recycle_after,
            http,
            inner: Arc::new(Mutex::new(ServerInner {
                child: None,
                host: None,
                req_count: 0,
            })),
        }
    }

    fn kill_inner(st: &mut ServerInner) {
        st.host = None;
        if let Some(mut c) = st.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    async fn ensure_started(&self, force_restart: bool) -> Result<u64> {
        let mut st = self.inner.lock().await;
        if !force_restart {
            if let Some(c) = st.child.as_mut() {
                if c.try_wait().ok().flatten().is_none() && st.host.is_some() {
                    return Ok(0);
                }
            }
        }
        Self::kill_inner(&mut st);

        let exe = self.gg_dir.join(if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        });
        if !exe.is_file() {
            return Err(anyhow!("ASR server binary missing: {}", exe.display()));
        }

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        drop(listener);

        let dev = std::env::var("DIVE_ASR_DEV").unwrap_or_else(|_| "Vulkan0".into());
        let mut cmd = Command::new(&exe);
        cmd.current_dir(&self.gg_dir)
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "-m",
                "Qwen3-ASR-0.6B-Q8_0.gguf",
                "--mmproj",
                "mmproj-Qwen3-ASR-0.6B-Q8_0.gguf",
                "-dev",
                &dev,
                "-ngl",
                "99",
                "-np",
                "1",
                "-c",
                "512",
                "-b",
                "256",
                "-ub",
                "128",
                "-cram",
                "0",
                "--no-webui",
                "-t",
                "3",
            ])
            .env("LLAMA_API_KEY", &self.api_key)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let t0 = Instant::now();
        let mut child = cmd.spawn().context("Failed to spawn llama-server")?;
        let host = format!("http://127.0.0.1:{}", port);

        while t0.elapsed() < Duration::from_secs(80) {
            if child.try_wait().ok().flatten().is_some() {
                return Err(anyhow!("llama-server exited during startup"));
            }
            if let Ok(r) = self
                .http
                .get(format!("{}/health", host))
                .timeout(Duration::from_millis(600))
                .send()
                .await
            {
                if r.status().is_success() {
                    st.child = Some(child);
                    st.host = Some(host);
                    st.req_count = 0;
                    return Ok(t0.elapsed().as_millis() as u64);
                }
            }
            tokio::time::sleep(Duration::from_millis(180)).await;
        }
        let _ = child.kill();
        Err(anyhow!("llama-server health timeout"))
    }

    async fn transcribe(
        &self,
        pcm: &[u8],
        preview: bool,
        cancel: CancellationToken,
    ) -> Result<AsrResult> {
        let should_recycle = {
            let st = self.inner.lock().await;
            !preview && st.req_count >= self.recycle_after
        };
        self.ensure_started(should_recycle).await?;

        match self.transcribe_once(pcm, cancel.clone()).await {
            Ok(r) => Ok(r),
            Err(e) if !preview && !cancel.is_cancelled() => {
                tracing::warn!(
                    "ASR error ({}), restarting llama-server and retrying once",
                    e
                );
                self.ensure_started(true).await?;
                self.transcribe_once(pcm, cancel).await
            }
            Err(e) => Err(e),
        }
    }

    async fn transcribe_once(&self, pcm: &[u8], cancel: CancellationToken) -> Result<AsrResult> {
        let host = {
            let st = self.inner.lock().await;
            st.host
                .clone()
                .ok_or_else(|| anyhow!("ASR host unavailable"))?
        };
        let t0 = Instant::now();
        let wav_b64 = base64::engine::general_purpose::STANDARD.encode(encode_wav_pcm16_16k(pcm));
        let payload = json!({
            "model": "asr",
            "temperature": 0,
            "max_tokens": 90,
            "stream": false,
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "input_audio",
                    "input_audio": { "data": wav_b64, "format": "wav" }
                }]
            }]
        });

        let req = self
            .http
            .post(format!("{}/v1/chat/completions", host))
            .header("authorization", format!("Bearer {}", self.api_key))
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(16))
            .json(&payload)
            .send();

        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("ASR cancelled")),
            r = req => r.context("ASR HTTP failed")?,
        };
        if !resp.status().is_success() {
            return Err(anyhow!("ASR HTTP {}", resp.status()));
        }
        let data: Value = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("ASR cancelled")),
            b = resp.json() => b.context("ASR JSON decode failed")?,
        };
        if data["choices"][0]["finish_reason"].as_str() == Some("length") {
            return Err(anyhow!("ASR truncated"));
        }
        {
            let mut st = self.inner.lock().await;
            st.req_count += 1;
        }
        let raw = data["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("");
        let text = clean_asr_text(raw);
        Ok(AsrResult {
            text,
            ms: t0.elapsed().as_millis() as u64,
            audio_ms: (pcm.len() / 32) as u64,
        })
    }

    async fn shutdown(&self) {
        let mut st = self.inner.lock().await;
        Self::kill_inner(&mut st);
    }
}

// ---------------------------------------------------------------------------
// Unified AsrServer facade (pluggable local ONNX / local GGUF / HTTP backends)
// ---------------------------------------------------------------------------

enum LocalFallback {
    SenseVoice(SenseVoiceBackend),
    #[cfg(test)]
    Static(String),
}

impl LocalFallback {
    async fn ensure_started(&self, force_restart: bool) -> Result<u64> {
        match self {
            Self::SenseVoice(sv) => sv.ensure_loaded(force_restart).await,
            #[cfg(test)]
            Self::Static(_) => Ok(0),
        }
    }

    async fn transcribe(&self, pcm: &[u8], cancel: CancellationToken) -> Result<AsrResult> {
        match self {
            Self::SenseVoice(sv) => sv.transcribe(pcm, cancel).await,
            #[cfg(test)]
            Self::Static(s) => Ok(AsrResult {
                text: s.clone(),
                ms: 1,
                audio_ms: (pcm.len() / 32) as u64,
            }),
        }
    }

    fn shutdown(&self) {
        match self {
            Self::SenseVoice(sv) => sv.shutdown(),
            #[cfg(test)]
            Self::Static(_) => {}
        }
    }
}

enum AsrBackend {
    SenseVoice(SenseVoiceBackend),
    Llama(LlamaAsrBackend),
    OpenAiAudio {
        remote: OpenAiAudioBackend,
        fallback: Option<LocalFallback>,
    },
    OmniChat {
        remote: OmniChatBackend,
        fallback: Option<LocalFallback>,
    },
}

pub struct AsrServer {
    backend: AsrBackend,
}

impl AsrServer {
    pub fn new(gg_dir: PathBuf) -> Self {
        Self {
            backend: AsrBackend::Llama(LlamaAsrBackend::new(gg_dir)),
        }
    }

    /// Construct an `openai-audio` HTTP backend directly (with optional local SenseVoice fallback).
    pub fn from_openai_audio(cfg: OpenAiAudioConfig, audio_dir: Option<PathBuf>, shared_lib: Option<Arc<SherpaLib>>) -> Self {
        let lang = cfg.language.clone();
        let fallback = audio_dir.and_then(|dir| {
            find_sensevoice_assets(&dir).map(|(model_path, tokens_path)| {
                LocalFallback::SenseVoice(SenseVoiceBackend {
                    audio_dir: dir,
                    model_path,
                    tokens_path,
                    language: lang,
                    shared_lib,
                    handle: Arc::new(StdMutex::new(None)),
                })
            })
        });
        Self {
            backend: AsrBackend::OpenAiAudio {
                remote: OpenAiAudioBackend::new(cfg),
                fallback,
            },
        }
    }

    /// Construct an `omni-chat` multimodal HTTP backend directly (with optional local SenseVoice fallback).
    pub fn from_omni_chat(cfg: OmniChatConfig, audio_dir: Option<PathBuf>, shared_lib: Option<Arc<SherpaLib>>) -> Self {
        let fallback = audio_dir.and_then(|dir| {
            find_sensevoice_assets(&dir).map(|(model_path, tokens_path)| {
                LocalFallback::SenseVoice(SenseVoiceBackend {
                    audio_dir: dir,
                    model_path,
                    tokens_path,
                    language: None,
                    shared_lib,
                    handle: Arc::new(StdMutex::new(None)),
                })
            })
        });
        Self {
            backend: AsrBackend::OmniChat {
                remote: OmniChatBackend::new(cfg),
                fallback,
            },
        }
    }

    /// Select ASR backend from `DIVE_ASR_BACKEND` (env-only convenience wrapper).
    pub fn from_audio_dir(audio_dir: PathBuf, shared_lib: Option<Arc<SherpaLib>>) -> Self {
        Self::from_audio_dir_with_config(audio_dir, shared_lib, &AsrRuntimeConfig::default(), true)
    }

    /// Select ASR backend combining runtime/settings config with environment variables:
    /// - `env_override = true` (startup): `DIVE_ASR_*` env vars override persisted settings.
    /// - `env_override = false` (live HUD hot-swap): `cfg` takes precedence immediately.
    pub fn from_audio_dir_with_config(
        audio_dir: PathBuf,
        shared_lib: Option<Arc<SherpaLib>>,
        cfg: &AsrRuntimeConfig,
        env_override: bool,
    ) -> Self {
        let env_kind = std::env::var("DIVE_ASR_BACKEND")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| AsrBackendKind::parse_str(&v));
        let kind = if env_override {
            env_kind.or(cfg.backend).unwrap_or(AsrBackendKind::Auto)
        } else {
            cfg.backend.or(env_kind).unwrap_or(AsrBackendKind::Auto)
        };
        let env_lang = std::env::var("DIVE_ASR_LANG")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let cfg_lang = cfg
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let resolved_lang = if env_override {
            env_lang.or(cfg_lang)
        } else {
            cfg_lang.or(env_lang)
        };
        let allow_fallback = asr_fallback_enabled_from_env();
        let make_sensevoice_fallback =
            |dir: &Path, lib: Option<Arc<SherpaLib>>, lang: Option<String>| -> Option<LocalFallback> {
                if !allow_fallback {
                    return None;
                }
                find_sensevoice_assets(dir).map(|(model_path, tokens_path)| {
                    LocalFallback::SenseVoice(SenseVoiceBackend {
                        audio_dir: dir.to_path_buf(),
                        model_path,
                        tokens_path,
                        language: lang,
                        shared_lib: lib,
                        handle: Arc::new(StdMutex::new(None)),
                    })
                })
            };

        match kind {
            AsrBackendKind::OpenAiAudio => {
                let fallback = make_sensevoice_fallback(&audio_dir, shared_lib, resolved_lang);
                Self {
                    backend: AsrBackend::OpenAiAudio {
                        remote: OpenAiAudioBackend::new(OpenAiAudioConfig::from_runtime(
                            cfg,
                            env_override,
                        )),
                        fallback,
                    },
                }
            }
            AsrBackendKind::OmniChat => {
                let fallback = make_sensevoice_fallback(&audio_dir, shared_lib, resolved_lang);
                Self {
                    backend: AsrBackend::OmniChat {
                        remote: OmniChatBackend::new(OmniChatConfig::from_runtime(
                            cfg,
                            env_override,
                        )),
                        fallback,
                    },
                }
            }
            AsrBackendKind::LlamaQwen3 => Self::new(audio_dir.join("gg")),
            AsrBackendKind::SenseVoice | AsrBackendKind::Auto => {
                if let Some((model_path, tokens_path)) = find_sensevoice_assets(&audio_dir) {
                    return Self {
                        backend: AsrBackend::SenseVoice(SenseVoiceBackend {
                            audio_dir,
                            model_path,
                            tokens_path,
                            language: resolved_lang,
                            shared_lib,
                            handle: Arc::new(StdMutex::new(None)),
                        }),
                    };
                }
                Self::new(audio_dir.join("gg"))
            }
        }
    }

    pub fn backend_kind(&self) -> AsrBackendKind {
        match &self.backend {
            AsrBackend::SenseVoice(_) => AsrBackendKind::SenseVoice,
            AsrBackend::Llama(_) => AsrBackendKind::LlamaQwen3,
            AsrBackend::OpenAiAudio { .. } => AsrBackendKind::OpenAiAudio,
            AsrBackend::OmniChat { .. } => AsrBackendKind::OmniChat,
        }
    }

    /// Returns `true` when the active authoritative ASR backend is a remote HTTP/Omni engine
    /// (so local SenseVoice rolling previews must NOT replace the final authoritative remote pass).
    pub fn is_remote(&self) -> bool {
        matches!(
            self.backend,
            AsrBackend::OpenAiAudio { .. } | AsrBackend::OmniChat { .. }
        )
    }

    pub fn backend_name(&self) -> &'static str {
        match &self.backend {
            AsrBackend::SenseVoice(_) => "SenseVoice-Small (CPU ONNX)",
            AsrBackend::Llama(_) => "Qwen3-ASR (llama-server)",
            AsrBackend::OpenAiAudio { .. } => "OpenAI Audio HTTP",
            AsrBackend::OmniChat { .. } => "Omni Chat HTTP",
        }
    }

    pub async fn ensure_started(&self, force_restart: bool) -> Result<u64> {
        match &self.backend {
            AsrBackend::SenseVoice(sv) => sv.ensure_loaded(force_restart).await,
            AsrBackend::Llama(ll) => ll.ensure_started(force_restart).await,
            AsrBackend::OpenAiAudio { fallback, .. } | AsrBackend::OmniChat { fallback, .. } => {
                // Lazily warm local SenseVoice fallback if present (never fail startup if absent).
                if let Some(fb) = fallback {
                    if let Err(e) = fb.ensure_started(force_restart).await {
                        tracing::debug!("optional local ASR fallback warmup skipped: {}", e);
                    }
                }
                Ok(0)
            }
        }
    }

    pub async fn transcribe(
        &self,
        pcm: &[u8],
        preview: bool,
        cancel: CancellationToken,
    ) -> Result<AsrResult> {
        self.transcribe_with_prompt(pcm, preview, None, cancel)
            .await
    }

    /// Transcribe 16 kHz mono s16le PCM with an optional dynamic context prompt bias
    /// (forwarded as Whisper `prompt` on `openai-audio` or instruction vocab on `omni-chat`).
    pub async fn transcribe_with_prompt(
        &self,
        pcm: &[u8],
        preview: bool,
        prompt_hint: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<AsrResult> {
        match &self.backend {
            AsrBackend::SenseVoice(sv) => sv.transcribe(pcm, cancel).await,
            AsrBackend::Llama(ll) => ll.transcribe(pcm, preview, cancel).await,
            AsrBackend::OpenAiAudio { remote, fallback } => {
                // For low-latency rolling previews, use local SenseVoice when available so
                // preview calls don't incur remote HTTP round-trip cost.
                if preview {
                    if let Some(fb) = fallback {
                        if let Ok(r) = fb.transcribe(pcm, cancel.clone()).await {
                            return Ok(r);
                        }
                    }
                }
                match remote.transcribe(pcm, prompt_hint, cancel.clone()).await {
                    Ok(r) => Ok(r),
                    Err(e) if !cancel.is_cancelled() => {
                        if let Some(fb) = fallback {
                            tracing::warn!(
                                "openai-audio ASR failed ({}); falling back to local SenseVoice",
                                e
                            );
                            return fb.transcribe(pcm, cancel).await;
                        }
                        Err(e)
                    }
                    Err(e) => Err(e),
                }
            }
            AsrBackend::OmniChat { remote, fallback } => {
                if preview {
                    if let Some(fb) = fallback {
                        if let Ok(r) = fb.transcribe(pcm, cancel.clone()).await {
                            return Ok(r);
                        }
                    }
                }
                match remote.transcribe(pcm, prompt_hint, cancel.clone()).await {
                    Ok(r) => Ok(r),
                    Err(e) if !cancel.is_cancelled() => {
                        if let Some(fb) = fallback {
                            tracing::warn!(
                                "omni-chat ASR failed ({}); falling back to local SenseVoice",
                                e
                            );
                            return fb.transcribe(pcm, cancel).await;
                        }
                        Err(e)
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }

    pub async fn shutdown(&self) {
        match &self.backend {
            AsrBackend::SenseVoice(sv) => sv.shutdown(),
            AsrBackend::Llama(ll) => ll.shutdown().await,
            AsrBackend::OpenAiAudio { fallback, .. } | AsrBackend::OmniChat { fallback, .. } => {
                if let Some(fb) = fallback {
                    fb.shutdown();
                }
            }
        }
    }
}

pub fn encode_wav_pcm16_16k(pcm: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32 + pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&16000u32.to_le_bytes()); // sample rate
    out.extend_from_slice(&32000u32.to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

pub fn clean_asr_text(raw: &str) -> String {
    let after = raw.rsplit("<asr_text>").next().unwrap_or(raw).trim();
    // Strip SenseVoice inline metadata tags like <|zh|>, <|NEUTRAL|>, <|Speech|>, <|withitn|>
    let mut stripped = String::with_capacity(after.len());
    let mut rest = after;
    while let Some(start) = rest.find("<|") {
        stripped.push_str(&rest[..start]);
        if let Some(end) = rest[start + 2..].find("|>") {
            rest = &rest[start + 2 + end + 2..];
        } else {
            stripped.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    stripped.push_str(rest);
    let cleaned = stripped.trim();
    if let Some(after_lang) = cleaned.strip_prefix("language ") {
        if let Some(idx) = after_lang.find(char::is_whitespace) {
            return after_lang[idx..].trim().to_string();
        }
    }
    cleaned.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_qwen_and_sensevoice_prefixes_and_builds_valid_wav() {
        assert_eq!(
            clean_asr_text("language Chinese<asr_text>打开记事本"),
            "打开记事本"
        );
        assert_eq!(clean_asr_text("language English hello"), "hello");
        assert_eq!(
            clean_asr_text("<|zh|><|NEUTRAL|><|Speech|><|withitn|>打开计算器。"),
            "打开计算器。"
        );
        let wav = encode_wav_pcm16_16k(&[0u8; 64]);
        assert_eq!(wav.len(), 108);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[36..40], b"data");
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn sensevoice_ffi_layout_matches_sherpa_v204() {
        assert_eq!(std::mem::size_of::<SherpaOnnxOfflineModelConfig>(), 520);
        assert_eq!(
            std::mem::size_of::<SherpaOnnxOfflineRecognizerConfig>(),
            640
        );
        assert_eq!(
            std::mem::offset_of!(SherpaOnnxOfflineRecognizerConfig, model_config),
            8
        );
        assert_eq!(
            std::mem::offset_of!(SherpaOnnxOfflineModelConfig, tokens),
            96
        );
        assert_eq!(
            std::mem::offset_of!(SherpaOnnxOfflineModelConfig, sense_voice),
            152
        );
        assert_eq!(
            std::mem::offset_of!(SherpaOnnxOfflineRecognizerConfig, lm_config),
            528
        );
        assert_eq!(
            std::mem::offset_of!(SherpaOnnxOfflineRecognizerConfig, decoding_method),
            544
        );
    }

    #[tokio::test]
    async fn omni_chat_and_openai_audio_fall_back_gracefully_on_http_error() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let omni_srv = AsrServer {
            backend: AsrBackend::OmniChat {
                remote: OmniChatBackend::new(OmniChatConfig {
                    url: format!("http://{}/v1/chat/completions", addr),
                    model: "qwen-omni".into(),
                    api_key: None,
                    prompt: None,
                    timeout_secs: 4,
                }),
                fallback: Some(LocalFallback::Static("本地兜底转写".into())),
            },
        };
        assert_eq!(omni_srv.backend_kind(), AsrBackendKind::OmniChat);
        assert_eq!(omni_srv.backend_name(), "Omni Chat HTTP");
        let r1 = omni_srv
            .transcribe(&vec![0u8; 3200], false, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(r1.text, "本地兜底转写");

        let oai_srv = AsrServer {
            backend: AsrBackend::OpenAiAudio {
                remote: OpenAiAudioBackend::new(OpenAiAudioConfig {
                    url: format!("http://{}/v1/audio/transcriptions", addr),
                    model: "whisper-1".into(),
                    api_key: None,
                    language: None,
                    prompt: None,
                    timeout_secs: 4,
                }),
                fallback: Some(LocalFallback::Static("本地SenseVoice兜底".into())),
            },
        };
        assert_eq!(oai_srv.backend_kind(), AsrBackendKind::OpenAiAudio);
        let r2 = oai_srv
            .transcribe(&vec![0u8; 3200], false, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(r2.text, "本地SenseVoice兜底");
        let _ = srv.await;
    }

    #[test]
    fn asr_backend_kind_parses_all_aliases() {
        assert_eq!(AsrBackendKind::parse_str(""), AsrBackendKind::Auto);
        assert_eq!(AsrBackendKind::parse_str("sensevoice"), AsrBackendKind::SenseVoice);
        assert_eq!(AsrBackendKind::parse_str("qwen3"), AsrBackendKind::LlamaQwen3);
        assert_eq!(AsrBackendKind::parse_str("openai-audio"), AsrBackendKind::OpenAiAudio);
        assert_eq!(AsrBackendKind::parse_str("whisper"), AsrBackendKind::OpenAiAudio);
        assert_eq!(AsrBackendKind::parse_str("omni-chat"), AsrBackendKind::OmniChat);
        assert_eq!(AsrBackendKind::parse_str("omni"), AsrBackendKind::OmniChat);
    }
}
