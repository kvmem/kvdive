use crate::anthropic;
use crate::omni::{self, AudioChunk};
use crate::openai_responses;
use crate::protocol::{
    extract_error_message, is_direct_local_or_private_url, is_loopback_url, join_endpoint_url,
    truncate_utf8, LlmApiMode,
};
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub const LANE_FAST: &str = "dive-fast";
pub const LANE_DSL: &str = "dive-dsl";
pub const LANE_COMPACT: &str = "dive-compact";
pub const LANE_COMPACT_LIVE: &str = "dive-compact-live";
pub const LANE_AGENT: &str = "dive-agent";
pub const LANE_AGENT_ANCHOR: &str = "dive-agent-anchor";
pub const LANE_AGENT_A: &str = "dive-agent-a";
pub const LANE_AGENT_B: &str = "dive-agent-b";
pub const LANE_AGENT_LIVE: &str = "dive-agent-live";
pub const LANE_REVIEW: &str = "dive-review";
pub const LANE_SPEC: &str = "dive-spec";
pub const LANE_STEER: &str = "dive-steer";
pub const LANE_VISION: &str = "dive-vision";

pub const AGENT_SEED_USER: &str = "Desktop assistant session initialized and ready.";
pub const FAST_SEED_USER: &str = r#"{"defaults":{},"state":{},"text":"算了，刚才说错了"}"#;
pub const COMPACT_SEED_USER: &str = r#"{"task":"等待桌面控制指令","screen":{"revision":0,"title":"","more":false,"order":[],"added":[],"removed":[]}}"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KvPriority {
    Interrupt,
    Interactive,
    Background,
}

impl KvPriority {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Interrupt => "interrupt",
            Self::Interactive => "interactive",
            Self::Background => "background",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerCapabilities {
    pub probed: bool,
    pub codesign_version: u32,
    pub priority_preempt: bool,
    #[serde(default)]
    pub priority_queue: bool,
    #[serde(default)]
    pub tenant_isolation: bool,
    pub prefill_only: bool,
    pub server_interrupt: bool,
    pub pin_registry: bool,
    #[serde(default)]
    pub kv_pin_native: bool,
    #[serde(default)]
    pub vision_preencode: bool,
    #[serde(default)]
    pub vision_available: Option<bool>,
    #[serde(default)]
    pub max_context: u64,
    #[serde(default)]
    pub kvmem_budget: u64,
    #[serde(default)]
    pub kvmem_sparse_paging: bool,
    #[serde(default)]
    pub expert_cache_pct: Option<u8>,
    #[serde(default)]
    pub tight_vram_moe: bool,
    #[serde(default)]
    pub stale_vision_eviction: bool,
}

impl ServerCapabilities {
    pub fn has_codesign(&self) -> bool {
        self.codesign_version >= 1
    }

    /// True unless the server explicitly reported `"images": false` on `/health`.
    pub fn vision_supported(&self) -> bool {
        self.vision_available != Some(false)
    }

    /// Effective logical context length reported by KVMem (falls back to 32768 when unknown).
    pub fn effective_max_context(&self) -> u64 {
        if self.max_context >= 4096 {
            self.max_context
        } else {
            32_768
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnKvStats {
    pub calls: usize,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub first_ttft_ms: u64,
    pub evictions: usize,
    pub speculative_hit: bool,
    pub codesign_active: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PrefillResult {
    pub status: String,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub prefill_ms: u64,
    pub preempted: bool,
}

impl PrefillResult {
    /// True only when the server confirmed a completed, non-preempted zero-decode prefill.
    pub fn is_ok(&self) -> bool {
        !self.preempted && matches!(self.status.as_str(), "ok" | "prefilled")
    }
}

#[derive(Debug, Clone, Default)]
pub struct StreamProgress {
    pub tool_name: String,
    pub args_bytes: usize,
    pub content_bytes: usize,
    pub reasoning_bytes: usize,
    pub elapsed_ms: u64,
}

const STREAM_FIRST_BYTE_MIN: Duration = Duration::from_secs(180);
const STREAM_FIRST_BYTE_LARGE_IDLE_FLOOR: Duration = Duration::from_secs(240);
const STREAM_FIRST_BYTE_MAX: Duration = Duration::from_secs(300);
const STREAM_TOTAL_MIN: Duration = Duration::from_secs(600);
const STREAM_PAYLOAD_BASE_BYTES: usize = 64 * 1024;
const STREAM_PAYLOAD_BYTES_PER_EXTRA_SEC: usize = 2 * 1024;
const STREAM_TEST_FIRST_BYTE_MULTIPLIER: u32 = 4;
const STREAM_TOTAL_IDLE_MULTIPLIER: u32 = 10;

/// Split timeout policy for SSE chat completion streams.
///
/// Unlike `reqwest::RequestBuilder::timeout` (which enforces a hard total
/// wall-clock cap from request send through full response body completion),
/// SSE streaming splits timeouts into three phases:
/// - `first_byte_timeout`: covers waiting for HTTP response headers and the
///   first non-empty SSE body bytes (tolerating model load, vision encoding,
///   queue admission, or silent cold prefill on backends without heartbeats).
/// - `idle_timeout`: per-chunk SSE read timeout once streaming starts; any
///   received non-empty bytes — including PolyStrata's `: keep-alive\n\n`
///   heartbeats and provider ping frames — reset this timer.
/// - `total_timeout`: generous overall safety cap for the entire request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamTimeouts {
    pub first_byte_timeout: Duration,
    pub idle_timeout: Duration,
    pub total_timeout: Duration,
}

impl StreamTimeouts {
    /// Compute split SSE timeouts from a caller's per-chunk `idle_timeout` and
    /// serialized JSON payload size in bytes.
    ///
    /// For normal requests (`idle_timeout >= 1s`):
    /// - `first_byte_timeout` scales across `180..=300s` with `payload_bytes`
    ///   (at least `240s` when `idle_timeout >= 60s`, and always `>= idle_timeout`).
    /// - `idle_timeout` is preserved verbatim as the per-chunk SSE read timeout.
    /// - `total_timeout` is `max(idle_timeout * 10, 600s)` and at least
    ///   `first_byte_timeout + idle_timeout`.
    ///
    /// For sub-second `idle_timeout` values (used in unit tests), `first_byte_timeout`
    /// (`4x`) and `total_timeout` (`10x`) scale proportionally so multi-heartbeat
    /// streams and timeout failure modes execute deterministically in milliseconds.
    pub fn for_request(idle_timeout: Duration, payload_bytes: usize) -> Self {
        let idle = idle_timeout.max(Duration::from_millis(1));
        if idle < Duration::from_secs(1) {
            return Self {
                first_byte_timeout: idle.saturating_mul(STREAM_TEST_FIRST_BYTE_MULTIPLIER),
                idle_timeout: idle,
                total_timeout: idle.saturating_mul(STREAM_TOTAL_IDLE_MULTIPLIER),
            };
        }
        let base_first_byte = idle
            .saturating_mul(4)
            .clamp(STREAM_FIRST_BYTE_MIN, STREAM_FIRST_BYTE_LARGE_IDLE_FLOOR);
        let extra_bytes = payload_bytes.saturating_sub(STREAM_PAYLOAD_BASE_BYTES);
        let extra_secs = (extra_bytes / STREAM_PAYLOAD_BYTES_PER_EXTRA_SEC) as u64;
        let first_byte = base_first_byte
            .saturating_add(Duration::from_secs(extra_secs))
            .min(STREAM_FIRST_BYTE_MAX)
            .max(idle);
        let total = idle
            .saturating_mul(STREAM_TOTAL_IDLE_MULTIPLIER)
            .max(STREAM_TOTAL_MIN)
            .max(first_byte.saturating_add(idle));
        Self {
            first_byte_timeout: first_byte,
            idle_timeout: idle,
            total_timeout: total,
        }
    }
}

struct StagedStreamTiming {
    label: &'static str,
    payload_bytes: usize,
    first_byte_timeout: Duration,
    idle_timeout: Duration,
    total_timeout: Duration,
    t0: Instant,
    tokio_t0: tokio::time::Instant,
    first_byte_deadline: tokio::time::Instant,
    total_deadline: tokio::time::Instant,
}

impl StagedStreamTiming {
    fn new(label: &'static str, payload_bytes: usize, timeouts: StreamTimeouts) -> Self {
        let first_byte_timeout = timeouts.first_byte_timeout.max(Duration::from_millis(1));
        let idle_timeout = timeouts.idle_timeout.max(Duration::from_millis(1));
        let total_timeout = timeouts.total_timeout.max(Duration::from_millis(1));
        let t0 = Instant::now();
        let tokio_t0 = tokio::time::Instant::now();
        Self {
            label,
            payload_bytes,
            first_byte_timeout,
            idle_timeout,
            total_timeout,
            t0,
            tokio_t0,
            first_byte_deadline: tokio_t0 + first_byte_timeout,
            total_deadline: tokio_t0 + total_timeout,
        }
    }

    fn into_reader<S>(self, stream: S) -> StagedSseReader<S> {
        StagedSseReader {
            stream,
            label: self.label,
            payload_bytes: self.payload_bytes,
            first_byte_timeout: self.first_byte_timeout,
            idle_timeout: self.idle_timeout,
            total_timeout: self.total_timeout,
            t0: self.t0,
            first_byte_deadline: self.first_byte_deadline,
            total_deadline: self.total_deadline,
            last_activity: self.tokio_t0,
            received_any_body_bytes: false,
            total_body_bytes: 0,
            raw_buf: Vec::new(),
        }
    }
}

struct StagedSseReader<S> {
    stream: S,
    label: &'static str,
    payload_bytes: usize,
    first_byte_timeout: Duration,
    idle_timeout: Duration,
    total_timeout: Duration,
    t0: Instant,
    first_byte_deadline: tokio::time::Instant,
    total_deadline: tokio::time::Instant,
    last_activity: tokio::time::Instant,
    received_any_body_bytes: bool,
    total_body_bytes: usize,
    raw_buf: Vec<u8>,
}

impl<S, B> StagedSseReader<S>
where
    S: futures_util::Stream<Item = std::result::Result<B, reqwest::Error>> + Unpin,
    B: AsRef<[u8]>,
{
    /// Read the next non-empty SSE transport chunk and drain any complete
    /// `\n`-terminated UTF-8 lines into `lines_out`. Returns `Ok(false)` on
    /// clean upstream EOF.
    async fn next_lines(
        &mut self,
        cancel: &CancellationToken,
        lines_out: &mut Vec<String>,
    ) -> Result<bool> {
        lines_out.clear();
        loop {
            let now = tokio::time::Instant::now();
            if now >= self.total_deadline {
                return Err(anyhow!(
                    "{} SSE total timeout: stream exceeded {} total limit ({} bytes received)",
                    self.label,
                    format_duration(self.total_timeout),
                    self.total_body_bytes,
                ));
            }
            let (step_deadline, waiting_first_byte, capped_by_total) =
                if !self.received_any_body_bytes {
                    if now >= self.first_byte_deadline {
                        return Err(anyhow!(
                            "{} prefill/first-byte timeout: no SSE data/heartbeat received within {} (payload {} bytes)",
                            self.label,
                            format_duration(self.first_byte_timeout),
                            self.payload_bytes,
                        ));
                    }
                    let capped = self.total_deadline < self.first_byte_deadline;
                    (
                        self.first_byte_deadline.min(self.total_deadline),
                        true,
                        capped,
                    )
                } else {
                    let idle_deadline = self.last_activity + self.idle_timeout;
                    if now >= idle_deadline {
                        return Err(anyhow!(
                            "{} SSE idle timeout: no data or keepalive received for {} (elapsed {:.1}s, {} bytes received)",
                            self.label,
                            format_duration(self.idle_timeout),
                            self.t0.elapsed().as_secs_f64(),
                            self.total_body_bytes,
                        ));
                    }
                    let capped = self.total_deadline < idle_deadline;
                    (idle_deadline.min(self.total_deadline), false, capped)
                };

            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
                res = tokio::time::timeout_at(step_deadline, self.stream.next()) => match res {
                    Ok(item) => item,
                    Err(_elapsed) => {
                        if capped_by_total {
                            return Err(anyhow!(
                                "{} SSE total timeout: stream exceeded {} total limit ({} bytes received)",
                                self.label,
                                format_duration(self.total_timeout),
                                self.total_body_bytes,
                            ));
                        }
                        if waiting_first_byte {
                            return Err(anyhow!(
                                "{} prefill/first-byte timeout: no SSE data/heartbeat received within {} (payload {} bytes)",
                                self.label,
                                format_duration(self.first_byte_timeout),
                                self.payload_bytes,
                            ));
                        }
                        return Err(anyhow!(
                            "{} SSE idle timeout: no data or keepalive received for {} (elapsed {:.1}s, {} bytes received)",
                            self.label,
                            format_duration(self.idle_timeout),
                            self.t0.elapsed().as_secs_f64(),
                            self.total_body_bytes,
                        ));
                    }
                }
            };

            let Some(chunk_res) = next else {
                return Ok(false);
            };
            let bytes = match chunk_res {
                Ok(b) => b,
                Err(e) => {
                    let detail = format_error_chain(&e);
                    let kind = if e.is_timeout() {
                        "timeout"
                    } else {
                        "upstream disconnect/read error"
                    };
                    return Err(anyhow::Error::new(e).context(format!(
                        "{} SSE {} after {:.1}s ({} bytes received): {}",
                        self.label,
                        kind,
                        self.t0.elapsed().as_secs_f64(),
                        self.total_body_bytes,
                        detail
                    )));
                }
            };
            let slice = bytes.as_ref();
            if slice.is_empty() {
                continue;
            }
            // Any non-empty received bytes — including SSE keepalive comment lines
            // (`: keep-alive\n\n`) — advance activity and reset the idle timer.
            self.received_any_body_bytes = true;
            self.total_body_bytes += slice.len();
            self.last_activity = tokio::time::Instant::now();

            self.raw_buf.extend_from_slice(slice);
            while let Some(nl) = self.raw_buf.iter().position(|&b| b == b'\n') {
                let drained = self.raw_buf.drain(..=nl);
                let line = String::from_utf8_lossy(drained.as_slice())
                    .trim()
                    .to_string();
                lines_out.push(line);
            }
            return Ok(true);
        }
    }

    fn total_body_bytes(&self) -> usize {
        self.total_body_bytes
    }
}

#[derive(Debug, Clone)]
pub struct ScreenAnchorInfo {
    pub window_id: String,
    pub window_title: String,
    pub screen_user_msg: String,
    pub prompt_tokens: u64,
    pub prefilled_at: Instant,
}

#[derive(Debug, Clone)]
pub struct AgentAnchorInfo {
    pub window_id: String,
    pub window_title: String,
    pub context_msg: String,
    pub prompt_tokens: u64,
    pub prefilled_at: Instant,
}

#[derive(Debug, Clone)]
pub struct ChatResult {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    /// Complete decoded audio returned by an Omni response, when present.
    pub audio: Option<Vec<u8>>,
    pub usage: Usage,
    pub finish_reason: Option<String>,
    pub elapsed_ms: u64,
    pub ttft_ms: u64,
}

type AudioSink = Arc<dyn Fn(AudioChunk) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MetricsLive {
    pub state: Option<String>,
    pub queued: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MetricsResponse {
    pub live: Option<MetricsLive>,
}

#[derive(Debug, Clone)]
struct LaneSeed {
    sys_hash: String,
    seed_fingerprint: String,
    seed_user: String,
    seed_assistant: String,
    warm_payload: Value,
}

#[derive(Debug, Clone)]
struct BgCompactControl {
    token: CancellationToken,
    /// True when cancelled by a foreground turn/interrupt (safe to notify server);
    /// false when superseded by another background task (e.g. SpeechStart prefill)
    /// so the dying task never broadcasts `scope="background"` and kills the newer prefill.
    interrupt_server_on_cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl BgCompactControl {
    fn new() -> Self {
        Self {
            token: CancellationToken::new(),
            interrupt_server_on_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn cancel_with_server_interrupt(&self, notify_server: bool) {
        self.interrupt_server_on_cancel
            .store(notify_server, std::sync::atomic::Ordering::Release);
        self.token.cancel();
    }

    fn should_notify_server(&self) -> bool {
        self.interrupt_server_on_cancel
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

#[derive(Debug, Default)]
struct CacheState {
    seeds: HashMap<String, LaneSeed>,
    seed_age: HashMap<String, u32>,
    needs_reseed: HashSet<String>,
    steering: bool,
    reasoning_budget_unsupported: bool,
    bg_cancel: Option<CancellationToken>,
    caps: ServerCapabilities,
    turn_stats: TurnKvStats,
    screen_anchor: Option<ScreenAnchorInfo>,
    agent_anchor: Option<AgentAnchorInfo>,
    bg_compact_cancel: Option<BgCompactControl>,
    thinking_flip_busts_prefix: bool,
}

#[derive(Clone)]
pub struct KvMemClient {
    http_direct: Client,
    http_proxied: Client,
    base_url: Arc<std::sync::RwLock<String>>,
    api_key: Arc<std::sync::RwLock<Option<String>>>,
    api_mode: Arc<std::sync::RwLock<LlmApiMode>>,
    enabled: bool,
    keepalive_enabled: bool,
    state: Arc<Mutex<CacheState>>,
    audio_sink: Arc<std::sync::RwLock<Option<AudioSink>>>,
}

impl KvMemClient {
    pub fn new(base_url: impl Into<String>, enabled: bool, keepalive_enabled: bool) -> Self {
        Self::new_with_api_mode(
            base_url,
            enabled,
            keepalive_enabled,
            LlmApiMode::from_env(),
        )
    }

    pub fn new_with_api_mode(
        base_url: impl Into<String>,
        enabled: bool,
        keepalive_enabled: bool,
        api_mode: LlmApiMode,
    ) -> Self {
        let http_direct = Client::builder()
            .no_proxy()
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .pool_idle_timeout(Some(Duration::from_secs(120)))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("reqwest direct client");
        let http_proxied = Client::builder()
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .pool_idle_timeout(Some(Duration::from_secs(120)))
            .connect_timeout(Duration::from_secs(15))
            .build()
            .expect("reqwest proxied client");
        Self {
            http_direct,
            http_proxied,
            base_url: Arc::new(std::sync::RwLock::new(
                base_url.into().trim_end_matches('/').to_string(),
            )),
            api_key: Arc::new(std::sync::RwLock::new(None)),
            api_mode: Arc::new(std::sync::RwLock::new(api_mode)),
            enabled,
            keepalive_enabled,
            state: Arc::new(Mutex::new(CacheState::default())),
            audio_sink: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    pub fn with_api_key(self, api_key: Option<String>) -> Self {
        let cleaned = api_key
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Ok(mut g) = self.api_key.write() {
            *g = cleaned;
        }
        self
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn api_mode(&self) -> LlmApiMode {
        self.api_mode
            .read()
            .map(|g| *g)
            .unwrap_or_default()
    }

    /// Install an optional sink for decoded Omni audio fragments. The callback
    /// is invoked from the SSE reader as soon as each fragment arrives.
    pub fn set_audio_sink(&self, sink: Option<AudioSink>) {
        if let Ok(mut guard) = self.audio_sink.write() {
            *guard = sink;
        }
    }

    fn emit_audio_chunk(&self, data: Vec<u8>, first: bool, last: bool) {
        let sink = self.audio_sink.read().ok().and_then(|guard| guard.clone());
        if let Some(sink) = sink {
            sink(AudioChunk { data, first, last });
        }
    }

    pub fn base_url(&self) -> String {
        self.base_url
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn http_client(&self) -> &Client {
        let base = self.base_url();
        if is_direct_local_or_private_url(&base) {
            &self.http_direct
        } else {
            &self.http_proxied
        }
    }

    pub fn has_api_key(&self) -> bool {
        self.api_key
            .read()
            .map(|g| g.as_ref().is_some_and(|s| !s.is_empty()))
            .unwrap_or(false)
    }

    fn auth_header(&self) -> String {
        self.api_key
            .read()
            .ok()
            .and_then(|g| g.clone())
            .filter(|s| !s.is_empty())
            .map(|k| format!("Bearer {}", k))
            .unwrap_or_else(|| "Bearer local".to_string())
    }

    fn endpoint_url(&self, path: &str) -> String {
        join_endpoint_url(&self.base_url(), path)
    }

    fn apply_auth(&self, mode: LlmApiMode, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match mode {
            LlmApiMode::AnthropicMessages => {
                let req = req.header("anthropic-version", "2023-06-01");
                if let Some(key) = self
                    .api_key
                    .read()
                    .ok()
                    .and_then(|g| g.clone())
                    .filter(|s| !s.is_empty())
                {
                    req.header("x-api-key", key)
                } else {
                    req
                }
            }
            LlmApiMode::OpenAiCompatible | LlmApiMode::OpenAiResponses => {
                req.header("authorization", self.auth_header())
            }
        }
    }

    /// Hot-reconfigure endpoint URL and optional API key at runtime (e.g. from the
    /// HUD Settings drawer) while preserving the current wire protocol mode.
    pub async fn reconfigure(&self, base_url: impl Into<String>, api_key: Option<String>) {
        self.reconfigure_with_mode(base_url, api_key, None).await;
    }

    /// Hot-reconfigure endpoint URL, optional API key, and optional wire protocol mode
    /// at runtime, invalidating cached capabilities and warm KV anchors.
    pub async fn reconfigure_with_mode(
        &self,
        base_url: impl Into<String>,
        api_key: Option<String>,
        api_mode: Option<LlmApiMode>,
    ) {
        let normalized = base_url.into().trim().trim_end_matches('/').to_string();
        if !normalized.is_empty() {
            if let Ok(mut g) = self.base_url.write() {
                *g = normalized;
            }
        }
        if let Ok(mut g) = self.api_key.write() {
            *g = api_key
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        if let Some(mode) = api_mode {
            if let Ok(mut g) = self.api_mode.write() {
                *g = mode;
            }
        }
        let mut st = self.state.lock().await;
        if let Some(tok) = st.bg_cancel.take() {
            tok.cancel();
        }
        if let Some(ctrl) = st.bg_compact_cancel.take() {
            ctrl.cancel_with_server_interrupt(false);
        }
        st.caps = ServerCapabilities::default();
        st.reasoning_budget_unsupported = false;
        st.seeds.clear();
        st.seed_age.clear();
        st.needs_reseed.clear();
        st.screen_anchor = None;
        st.agent_anchor = None;
        st.thinking_flip_busts_prefix = false;
    }

    /// Force the next `probe_capabilities()` call to re-query the server live.
    pub async fn reset_capabilities(&self) {
        let mut st = self.state.lock().await;
        st.caps = ServerCapabilities::default();
        st.reasoning_budget_unsupported = false;
    }

    /// True once the current endpoint has rejected `reasoning_budget_tokens`
    /// (for example because the server's chat template lacks thinking markers),
    /// causing subsequent requests to omit the budget field proactively.
    pub async fn reasoning_budget_unsupported(&self) -> bool {
        self.state.lock().await.reasoning_budget_unsupported
    }

    /// Check whether either a local KVMem server (`/health` / `/metrics`) or a standard
    /// remote endpoint (`/v1/models`) is reachable and authorized.
    pub async fn probe_health(&self, timeout: Duration) -> Result<bool> {
        let mode = self.api_mode();
        let http = self.http_client();
        let loopback = is_loopback_url(&self.base_url());
        match mode {
            LlmApiMode::AnthropicMessages => {
                let resp = self
                    .apply_auth(mode, http.get(self.endpoint_url("/v1/models")))
                    .timeout(timeout)
                    .send()
                    .await
                    .context("Anthropic endpoint unreachable")?;
                let status = resp.status();
                if status.is_success() || status.as_u16() == 404 {
                    // Anthropic gateways may not expose `/v1/models`; a 404 still confirms
                    // TLS, DNS, and routing worked without an auth failure.
                    return Ok(true);
                }
                if status.as_u16() == 401 || status.as_u16() == 403 {
                    return Err(anyhow!("API key rejected (HTTP {})", status.as_u16()));
                }
                return Ok(false);
            }
            LlmApiMode::OpenAiResponses => {
                match self
                    .apply_auth(mode, http.get(self.endpoint_url("/v1/models")))
                    .timeout(timeout)
                    .send()
                    .await
                {
                    Ok(resp) => {
                        let st = resp.status();
                        if st.is_success() {
                            return Ok(true);
                        }
                        if st.as_u16() == 401 || st.as_u16() == 403 {
                            return Err(anyhow!("API key rejected (HTTP {})", st.as_u16()));
                        }
                    }
                    Err(e) if loopback && e.is_connect() => {
                        return Err(anyhow!("Local endpoint {} unreachable: {}", self.base_url(), e));
                    }
                    Err(_) => {}
                }
                let resp = self
                    .apply_auth(mode, http.get(self.endpoint_url("/health")))
                    .timeout(timeout)
                    .send()
                    .await
                    .context("OpenAI Responses endpoint unreachable")?;
                return Ok(resp.status().is_success());
            }
            LlmApiMode::OpenAiCompatible => {}
        }

        match self
            .apply_auth(mode, http.get(self.endpoint_url("/health")))
            .timeout(timeout)
            .send()
            .await
        {
            Ok(resp) => {
                if resp.status().is_success() {
                    return Ok(true);
                }
            }
            Err(e) if loopback && e.is_connect() => {
                // Fast-fail on dead local port so Windows (~2s/SYN) never repeats 3× sequential probes.
                return Err(anyhow!("Local endpoint {} unreachable: {}", self.base_url(), e));
            }
            Err(_) => {}
        }
        if let Ok(resp) = self
            .apply_auth(mode, http.get(self.endpoint_url("/v1/models")))
            .timeout(timeout)
            .send()
            .await
        {
            let st = resp.status();
            if st.is_success() {
                return Ok(true);
            }
            if st.as_u16() == 401 || st.as_u16() == 403 {
                return Err(anyhow!("API key rejected (HTTP {})", st.as_u16()));
            }
        }
        let resp = self
            .apply_auth(mode, http.get(self.endpoint_url("/metrics")))
            .timeout(timeout)
            .send()
            .await
            .context("Endpoint unreachable")?;
        Ok(resp.status().is_success())
    }

    /// Fetch raw `/metrics` JSON body from a local KVMem server for `doctor` diagnostics.
    pub async fn fetch_metrics_raw(&self, timeout: Duration) -> Option<String> {
        let http = self.http_client();
        let resp = http
            .get(self.endpoint_url("/metrics"))
            .header("authorization", self.auth_header())
            .timeout(timeout)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.text().await.ok()
    }

    /// Probe `/v1/kv/capabilities` once to auto-detect KVMem full-duplex co-design
    /// support (`kv_priority`, `prefill_only`, `/v1/kv/interrupt`, pin registry).
    /// Stock KVMem and standard OpenAI endpoints return 404 and degrade cleanly.
    /// Probe `/v1/kv/capabilities` once and also report whether a loopback TCP connect
    /// was explicitly refused (`connect_refused == true`), allowing startup warmup to skip
    /// redundant dead-port lane prewarms without issuing any extra TCP/HTTP requests.
    pub async fn probe_capabilities_checked(&self) -> (ServerCapabilities, bool) {
        if !self.enabled || !self.api_mode().supports_kvmem_extensions() {
            return (
                ServerCapabilities {
                    probed: true,
                    ..Default::default()
                },
                false,
            );
        }
        {
            let st = self.state.lock().await;
            if st.caps.probed {
                return (st.caps.clone(), false);
            }
        }
        let mut caps = ServerCapabilities::default();
        let http = self.http_client();
        let loopback = is_loopback_url(&self.base_url());
        let mut caps_answered = false;
        for (attempt, timeout_ms) in [(0usize, 2500u64), (1usize, 4000u64)] {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            match http
                .get(self.endpoint_url("/v1/kv/capabilities"))
                .header("authorization", self.auth_header())
                .timeout(Duration::from_millis(timeout_ms))
                .send()
                .await
            {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_server_error() {
                        continue;
                    }
                    caps_answered = true;
                    caps.probed = true;
                    if status.is_success() {
                        if let Ok(v) = resp.json::<Value>().await {
                            apply_capabilities_json(&v, &mut caps);
                        }
                    }
                    break;
                }
                Err(e) if loopback && e.is_connect() => {
                    // Nothing is listening on this local port; skip retries, `/metrics`, and `/health`.
                    return (caps, true);
                }
                Err(_) => {}
            }
        }
        // Probe `/metrics` for KVMem deployments that expose engine telemetry
        // (expert VRAM cache ratio, duplex fallback, sparse context metadata)
        // without duplicating every hardware metric in `/v1/kv/capabilities`.
        // Skip for v1 endpoints that already answered `/v1/kv/capabilities`.
        if caps.codesign_version == 0
            || (caps.codesign_version >= 2 && caps.expert_cache_pct.is_none())
        {
            if let Ok(resp) = http
                .get(self.endpoint_url("/metrics"))
                .header("authorization", self.auth_header())
                .timeout(Duration::from_millis(1200))
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(v) = resp.json::<Value>().await {
                        apply_metrics_capabilities(&v, &mut caps);
                    }
                }
            }
        }
        // Probe `/health` to discover whether the multimodal vision encoder is loaded.
        // Only mark `probed = true` if `/v1/kv/capabilities` actually answered; otherwise a
        // transient cold-start timeout on `/v1/kv/capabilities` followed by `/health` 200
        // would permanently poison the session cache into `KVMem 协同=STOCK`.
        if let Ok(resp) = http
            .get(self.endpoint_url("/health"))
            .header("authorization", self.auth_header())
            .timeout(Duration::from_millis(1500))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(img) = v.get("images").and_then(|x| x.as_bool()) {
                        caps.vision_available = Some(img);
                    }
                }
            }
        }
        if caps_answered || caps.vision_available.is_some() {
            let mut st = self.state.lock().await;
            st.caps = caps.clone();
        }
        (caps, false)
    }

    pub async fn probe_capabilities(&self) -> ServerCapabilities {
        self.probe_capabilities_checked().await.0
    }

    pub async fn capabilities(&self) -> ServerCapabilities {
        self.state.lock().await.caps.clone()
    }

    /// True once this endpoint has empirically shown that toggling `enable_thinking`
    /// mid-session invalidates the cached system prefix (e.g. templates that rewrite a
    /// reasoning-effort token near the start of the system message).
    pub async fn thinking_flip_busts_prefix(&self) -> bool {
        self.state.lock().await.thinking_flip_busts_prefix
    }

    pub async fn mark_thinking_flip_busts_prefix(&self) {
        self.state.lock().await.thinking_flip_busts_prefix = true;
    }

    pub async fn begin_turn_stats(&self) {
        let caps = self.probe_capabilities().await;
        let mut st = self.state.lock().await;
        st.turn_stats = TurnKvStats {
            codesign_active: caps.has_codesign(),
            ..Default::default()
        };
    }

    pub async fn mark_speculative_hit(&self) {
        self.state.lock().await.turn_stats.speculative_hit = true;
    }

    pub async fn take_turn_stats(&self) -> TurnKvStats {
        let mut st = self.state.lock().await;
        let out = st.turn_stats.clone();
        st.turn_stats = TurnKvStats {
            codesign_active: st.caps.has_codesign(),
            ..Default::default()
        };
        out
    }

    async fn record_call_usage(&self, usage: &Usage, ttft_ms: u64) {
        let mut st = self.state.lock().await;
        st.turn_stats.calls += 1;
        st.turn_stats.prompt_tokens += usage.prompt_tokens;
        st.turn_stats.cached_tokens += usage.cached_tokens;
        st.turn_stats.completion_tokens += usage.completion_tokens;
        if st.turn_stats.first_ttft_ms == 0 && ttft_ms > 0 {
            st.turn_stats.first_ttft_ms = ttft_ms;
        }
    }

    pub async fn is_idle(&self, timeout: Duration) -> Result<bool> {
        if !self.api_mode().supports_kvmem_extensions() {
            return Ok(true);
        }
        let resp = self
            .http_client()
            .get(self.endpoint_url("/metrics"))
            .header("authorization", self.auth_header())
            .timeout(timeout)
            .send()
            .await
            .context("GET /metrics failed")?;
        if !resp.status().is_success() {
            return Ok(false);
        }
        let m: MetricsResponse = resp.json().await?;
        let live = m.live;
        Ok(live
            .as_ref()
            .and_then(|l| l.state.as_deref())
            .map(|s| s == "idle")
            .unwrap_or(false)
            && live.and_then(|l| l.queued).unwrap_or(1) == 0)
    }

    pub async fn set_steering(&self, steering: bool) {
        self.state.lock().await.steering = steering;
    }

    pub async fn cancel_background(&self) {
        let mut st = self.state.lock().await;
        if let Some(tok) = st.bg_cancel.take() {
            tok.cancel();
        }
        if let Some(ctrl) = st.bg_compact_cancel.take() {
            ctrl.cancel_with_server_interrupt(true);
        }
    }

    /// Register a fresh cancellation token for a post-turn background compaction task.
    /// Cancels any previous background compaction task silently (without interrupting newer
    /// server background prefills); `cancel_background()` cancels this token immediately when
    /// a new foreground turn or interrupt arrives, while idle keepalive does not disturb it.
    pub async fn begin_bg_compact(&self) -> CancellationToken {
        let ctrl = BgCompactControl::new();
        let token = ctrl.token.clone();
        let mut st = self.state.lock().await;
        if let Some(old) = st.bg_compact_cancel.replace(ctrl) {
            old.cancel_with_server_interrupt(false);
        }
        token
    }

    async fn send_server_interrupt_http(&self, scope: &str, reason: &str) -> u64 {
        let t0 = Instant::now();
        let has_interrupt = self.api_mode().supports_kvmem_extensions()
            && self.state.lock().await.caps.server_interrupt;
        if has_interrupt {
            let _ = self
                .http_client()
                .post(self.endpoint_url("/v1/kv/interrupt"))
                .header("authorization", self.auth_header())
                .timeout(Duration::from_millis(600))
                .json(&json!({"scope": scope, "reason": reason}))
                .send()
                .await;
        }
        t0.elapsed().as_millis() as u64
    }

    /// Issue a millisecond server-side interrupt (`POST /v1/kv/interrupt`) when
    /// running against co-designed KVMem, in addition to cancelling local tasks.
    pub async fn interrupt_server(&self, scope: &str, reason: &str) -> u64 {
        let t0 = Instant::now();
        self.cancel_background().await;
        let _ = self.send_server_interrupt_http(scope, reason).await;
        t0.elapsed().as_millis() as u64
    }

    pub async fn lane_key(&self, lane: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let st = self.state.lock().await;
        // With co-design active, mid-flight steer keeps the warm anchor lane and uses
        // `kv_priority: "interrupt"` so the shared system+screen prefix is reused.
        let resolved = if st.steering
            && !st.caps.has_codesign()
            && matches!(lane, "fast" | "compact" | "agent" | "agent-a" | "agent-b")
        {
            "steer"
        } else {
            lane
        };
        let key = match resolved {
            "fast" => LANE_FAST,
            "dsl" => LANE_DSL,
            "compact" => LANE_COMPACT,
            "compact-live" => LANE_COMPACT_LIVE,
            "agent" => LANE_AGENT,
            "agent-anchor" => LANE_AGENT_ANCHOR,
            "agent-a" => LANE_AGENT_A,
            "agent-b" => LANE_AGENT_B,
            "agent-live" => LANE_AGENT_LIVE,
            "review" => LANE_REVIEW,
            "spec" => LANE_SPEC,
            "steer" => LANE_STEER,
            "vision" => LANE_VISION,
            other => other,
        };
        Some(key.to_string())
    }

    pub async fn touch_lane(&self, lane: &str, reset_seed: bool) {
        let mut st = self.state.lock().await;
        let keys: Vec<String> = st.seeds.keys().cloned().collect();
        for k in keys {
            let e = st.seed_age.entry(k).or_insert(0);
            *e = e.saturating_add(1);
        }
        if reset_seed && st.seeds.contains_key(lane) {
            st.seed_age.insert(lane.to_string(), 0);
        }
    }

    pub async fn mark_evicted(&self, lane: &str) {
        let mut st = self.state.lock().await;
        if st.seeds.contains_key(lane) {
            st.seed_age.insert(lane.to_string(), 99);
            st.needs_reseed.insert(lane.to_string());
        }
    }

    /// Detect when a previously warmed lane suffered a complete KV cache eviction
    /// (`prompt_tokens >= 500 && cached_tokens == 0`) so idle keepalive restores
    /// its 1-turn prefix snapshot instead of staying stuck at 0% cache reuse.
    pub async fn observe_usage(&self, lane: &str, usage: &Usage) {
        if !self.enabled {
            return;
        }
        let mut st = self.state.lock().await;
        if !st.seeds.contains_key(lane) {
            return;
        }
        if usage.prompt_tokens >= 500 && usage.cached_tokens == 0 {
            tracing::info!(
                "kvmem lane '{}' missed prefix cache (prompt={}, cached=0); queuing 1-turn reseed",
                lane,
                usage.prompt_tokens
            );
            st.turn_stats.evictions += 1;
            st.needs_reseed.insert(lane.to_string());
            st.seed_age.insert(lane.to_string(), 99);
        } else if usage.cached_tokens > 0 {
            st.needs_reseed.remove(lane);
        }
    }

    pub async fn is_lane_warmed(&self, lane: &str) -> bool {
        if !self.enabled {
            return false;
        }
        self.state.lock().await.seeds.contains_key(lane)
    }

    /// Clear cached warm-seed and keepalive/reseed tracking for a single lane
    /// (e.g. `"fast"` or `"compact"`) without touching any other lane or
    /// `agent_anchor` / `dive-agent-anchor`.
    pub async fn clear_lane_seed(&self, lane: &str) {
        let mut st = self.state.lock().await;
        st.seeds.remove(lane);
        st.seed_age.remove(lane);
        st.needs_reseed.remove(lane);
    }

    pub async fn anchored_messages(
        &self,
        lane: &str,
        sys_prompt: &str,
        tail: Vec<Value>,
    ) -> Vec<Value> {
        let mut msgs = vec![json!({"role": "system", "content": sys_prompt})];
        if self.enabled {
            let st = self.state.lock().await;
            if let Some(seed) = st.seeds.get(lane) {
                if seed.sys_hash == sys_prompt {
                    msgs.push(json!({"role": "user", "content": seed.seed_user}));
                    msgs.push(json!({"role": "assistant", "content": seed.seed_assistant}));
                }
            }
        }
        msgs.extend(tail);
        msgs
    }

    /// Background zero-decode prefill (`kv_priority: "background", prefill_only: true`)
    /// that warms `[system, user(screen), assistant({"ready":true})]` into `dive-compact-live`
    /// while the user is speaking. Preempted instantaneously if an interactive turn arrives.
    pub async fn prefill_screen_anchor(
        &self,
        model: &str,
        sys_prompt: &str,
        window_id: &str,
        window_title: &str,
        screen_user_msg: String,
    ) -> Result<PrefillResult> {
        if !self.api_mode().supports_kvmem_extensions() {
            return Ok(PrefillResult::default());
        }
        let caps = self.probe_capabilities().await;
        if !self.enabled || !caps.prefill_only {
            return Ok(PrefillResult {
                status: "unsupported".into(),
                ..Default::default()
            });
        }
        let token = CancellationToken::new();
        {
            let mut st = self.state.lock().await;
            if let Some(old) = st.bg_cancel.replace(token.clone()) {
                old.cancel();
            }
            if let Some(old) = st.bg_compact_cancel.take() {
                // Superseded by a SpeechStart background prefill: stop local compaction silently
                // so it never sends `scope="background"` and kills this new SpeechStart prefill.
                old.cancel_with_server_interrupt(false);
            }
        }
        let payload = json!({
            "model": model,
            "stream": false,
            "max_tokens": 0,
            "temperature": 0,
            "response_format": {"type": "json_object"},
            "prompt_cache_key": LANE_COMPACT_LIVE,
            "kv_priority": KvPriority::Background.as_str(),
            "prefill_only": true,
            "kv_reason": "speech_start_screen_prefill",
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": [
                {"role": "system", "content": sys_prompt},
                {"role": "user", "content": &screen_user_msg},
                {"role": "assistant", "content": "{\"ready\":true}"},
                {"role": "user", "content": "waiting"}
            ]
        });
        let req = self
            .http_client()
            .post(self.endpoint_url("/v1/chat/completions"))
            .header("authorization", self.auth_header())
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(12))
            .json(&payload)
            .send();
        let resp = tokio::select! {
            _ = token.cancelled() => return Ok(PrefillResult { status: "cancelled".into(), preempted: true, ..Default::default() }),
            r = req => match r {
                Ok(resp) => resp,
                Err(e) => {
                    if e.is_timeout() && caps.server_interrupt {
                        let _ = self.interrupt_server("background", "prefill_timeout").await;
                    }
                    return Err(e).context("KVMem prefill_only HTTP error");
                }
            },
        };
        if !resp.status().is_success() {
            return Err(anyhow!("KVMem prefill_only HTTP {}", resp.status()));
        }
        let body: Value = tokio::select! {
            _ = token.cancelled() => return Ok(PrefillResult { status: "cancelled".into(), preempted: true, ..Default::default() }),
            b = resp.json() => b.context("KVMem prefill_only JSON")?,
        };
        let dp = &body["kv_duplex"];
        let status = dp["status"].as_str().unwrap_or("prefilled").to_string();
        let prompt_tokens = dp["prompt_tokens"]
            .as_u64()
            .or_else(|| body["usage"]["prompt_tokens"].as_u64())
            .unwrap_or(0);
        let cached_tokens = dp["cached_tokens"]
            .as_u64()
            .unwrap_or_else(|| extract_cached_tokens(&body["usage"]));
        let prefill_ms = dp["prefill_ms"].as_f64().unwrap_or(0.0).round() as u64;
        let preempted = dp["preempted"].as_bool().unwrap_or(false);

        if status == "prefilled" && prompt_tokens >= 512 {
            let mut st = self.state.lock().await;
            st.screen_anchor = Some(ScreenAnchorInfo {
                window_id: window_id.to_string(),
                window_title: window_title.to_string(),
                screen_user_msg,
                prompt_tokens,
                prefilled_at: Instant::now(),
            });
        }
        Ok(PrefillResult {
            status,
            prompt_tokens,
            cached_tokens,
            prefill_ms,
            preempted,
        })
    }

    pub async fn take_screen_anchor(
        &self,
        window_id: &str,
        window_title: &str,
        max_age: Duration,
    ) -> Option<ScreenAnchorInfo> {
        let mut st = self.state.lock().await;
        let matches = st.screen_anchor.as_ref().map(|a| {
            a.window_id == window_id
                && a.window_title == window_title
                && a.prefilled_at.elapsed() <= max_age
        })?;
        if matches {
            st.screen_anchor.clone()
        } else {
            if st
                .screen_anchor
                .as_ref()
                .map(|a| a.prefilled_at.elapsed() > max_age)
                .unwrap_or(false)
            {
                st.screen_anchor = None;
            }
            None
        }
    }

    pub async fn clear_screen_anchor(&self) {
        self.state.lock().await.screen_anchor = None;
    }

    /// Background zero-decode prefill (`kv_priority: "background", prefill_only: true`)
    /// warming the unified `agent` lane (`dive-agent-live`) with `[Desktop context]`
    /// and `[Visible controls]` while the user is still speaking.
    #[allow(clippy::too_many_arguments)]
    pub async fn prefill_agent_anchor(
        &self,
        model: &str,
        sys_prompt: &str,
        tools: Value,
        window_id: &str,
        window_title: &str,
        context_msg: String,
    ) -> Result<PrefillResult> {
        if !self.api_mode().supports_kvmem_extensions() {
            return Ok(PrefillResult::default());
        }
        let caps = self.probe_capabilities().await;
        if !self.enabled || !caps.prefill_only {
            return Ok(PrefillResult {
                status: "unsupported".into(),
                ..Default::default()
            });
        }
        let token = CancellationToken::new();
        {
            let mut st = self.state.lock().await;
            if let Some(old) = st.bg_cancel.replace(token.clone()) {
                old.cancel();
            }
            if let Some(old) = st.bg_compact_cancel.take() {
                // Superseded by a SpeechStart background prefill: stop local compaction silently
                // so it never sends `scope="background"` and kills this new SpeechStart prefill.
                old.cancel_with_server_interrupt(false);
            }
        }
        let msgs = self
            .anchored_messages(
                "agent",
                sys_prompt,
                vec![
                    json!({"role": "user", "content": &context_msg}),
                    json!({"role": "assistant", "content": "Ready."}),
                    json!({"role": "user", "content": "waiting"}),
                ],
            )
            .await;
        let payload = json!({
            "model": model,
            "stream": false,
            "max_tokens": 0,
            "temperature": 0,
            "tools": tools,
            "prompt_cache_key": LANE_AGENT_LIVE,
            "kv_priority": KvPriority::Background.as_str(),
            "prefill_only": true,
            "kv_reason": "speech_start_agent_prefill",
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": msgs,
        });
        let req = self
            .http_client()
            .post(self.endpoint_url("/v1/chat/completions"))
            .header("authorization", self.auth_header())
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(12))
            .json(&payload)
            .send();
        let resp = tokio::select! {
            _ = token.cancelled() => return Ok(PrefillResult { status: "cancelled".into(), preempted: true, ..Default::default() }),
            r = req => match r {
                Ok(resp) => resp,
                Err(e) => {
                    if e.is_timeout() && caps.server_interrupt {
                        let _ = self.interrupt_server("background", "prefill_timeout").await;
                    }
                    return Err(e).context("KVMem agent prefill_only HTTP error");
                }
            },
        };
        if !resp.status().is_success() {
            return Err(anyhow!("KVMem agent prefill_only HTTP {}", resp.status()));
        }
        let body: Value = tokio::select! {
            _ = token.cancelled() => return Ok(PrefillResult { status: "cancelled".into(), preempted: true, ..Default::default() }),
            b = resp.json() => b.context("KVMem agent prefill_only JSON")?,
        };
        let dp = &body["kv_duplex"];
        let status = dp["status"].as_str().unwrap_or("prefilled").to_string();
        let prompt_tokens = dp["prompt_tokens"]
            .as_u64()
            .or_else(|| body["usage"]["prompt_tokens"].as_u64())
            .unwrap_or(0);
        let cached_tokens = dp["cached_tokens"]
            .as_u64()
            .unwrap_or_else(|| extract_cached_tokens(&body["usage"]));
        let prefill_ms = dp["prefill_ms"].as_f64().unwrap_or(0.0).round() as u64;
        let preempted = dp["preempted"].as_bool().unwrap_or(false);

        if status == "prefilled" && prompt_tokens >= 512 {
            let mut st = self.state.lock().await;
            st.agent_anchor = Some(AgentAnchorInfo {
                window_id: window_id.to_string(),
                window_title: window_title.to_string(),
                context_msg,
                prompt_tokens,
                prefilled_at: Instant::now(),
            });
        }
        Ok(PrefillResult {
            status,
            prompt_tokens,
            cached_tokens,
            prefill_ms,
            preempted,
        })
    }

    pub async fn take_agent_anchor(
        &self,
        window_id: &str,
        window_title: &str,
        max_age: Duration,
    ) -> Option<AgentAnchorInfo> {
        let mut st = self.state.lock().await;
        let matches = st.agent_anchor.as_ref().map(|a| {
            a.window_id == window_id
                && a.window_title == window_title
                && a.prefilled_at.elapsed() <= max_age
        })?;
        if matches {
            st.agent_anchor.clone()
        } else {
            if st
                .agent_anchor
                .as_ref()
                .map(|a| a.prefilled_at.elapsed() > max_age)
                .unwrap_or(false)
            {
                st.agent_anchor = None;
            }
            None
        }
    }

    pub async fn clear_agent_anchor(&self) {
        self.state.lock().await.agent_anchor = None;
    }

    /// Background zero-decode prefill (`kv_priority: "background"`, `prefill_only: true`)
    /// that warms a compacted agent conversation history into the standby alternate agent
    /// lane (`dive-agent-a` or `dive-agent-b`) without touching the active hot lane and
    /// without pinning (`kv_pin` is omitted).
    #[allow(clippy::too_many_arguments)]
    pub async fn prefill_compacted_agent_lane(
        &self,
        target_lane: &str,
        model: &str,
        sys_prompt: &str,
        tools: Value,
        compacted_history: Vec<Value>,
        cancel: CancellationToken,
    ) -> Result<PrefillResult> {
        self.prefill_compacted_agent_lane_with_thinking(
            target_lane,
            model,
            sys_prompt,
            tools,
            compacted_history,
            false,
            cancel,
        )
        .await
    }

    /// Background zero-decode prefill for a compacted standby agent lane (`dive-agent-a`
    /// or `dive-agent-b`), matching the caller's active `enable_thinking` template setting
    /// so the prefilled KV prefix aligns byte-for-byte with the next interactive turn.
    #[allow(clippy::too_many_arguments)]
    pub async fn prefill_compacted_agent_lane_with_thinking(
        &self,
        target_lane: &str,
        model: &str,
        sys_prompt: &str,
        tools: Value,
        mut compacted_history: Vec<Value>,
        enable_thinking: bool,
        cancel: CancellationToken,
    ) -> Result<PrefillResult> {
        if cancel.is_cancelled() {
            return Ok(PrefillResult {
                status: "cancelled".into(),
                preempted: true,
                ..Default::default()
            });
        }
        if !self.api_mode().supports_kvmem_extensions() || !self.enabled {
            return Ok(PrefillResult {
                status: "unsupported".into(),
                ..Default::default()
            });
        }
        let caps = self.probe_capabilities().await;
        if !caps.prefill_only {
            return Ok(PrefillResult {
                status: "unsupported".into(),
                ..Default::default()
            });
        }
        if cancel.is_cancelled() {
            return Ok(PrefillResult {
                status: "cancelled".into(),
                preempted: true,
                ..Default::default()
            });
        }
        let kv_bg_ctrl = {
            let mut st = self.state.lock().await;
            if cancel.is_cancelled() {
                return Ok(PrefillResult {
                    status: "cancelled".into(),
                    preempted: true,
                    ..Default::default()
                });
            }
            match st.bg_compact_cancel.as_ref() {
                Some(existing) if !existing.token.is_cancelled() => existing.clone(),
                _ => {
                    let fresh = BgCompactControl::new();
                    st.bg_compact_cancel = Some(fresh.clone());
                    fresh
                }
            }
        };
        let kv_bg_tok = kv_bg_ctrl.token.clone();
        let cache_key = match target_lane {
            "agent-a" => LANE_AGENT_A,
            "agent-b" => LANE_AGENT_B,
            "agent" => LANE_AGENT,
            other => other,
        };
        // When the trailing message is `assistant` (or history is empty), KVMem's
        // frontend takes the continuation branch (`kvmem_query = (0, 0)`) and skips
        // the `query_begin` checkpoint, leaving only a tail checkpoint past the ChatML
        // generation header (`<|im_start|>assistant\n<think>...`), which diverges from
        // the next interactive user turn (`<|im_start|>user\n...`). Appending a local
        // dummy `"waiting"` user message matches `prefill_screen_anchor` and
        // `prefill_agent_anchor` so the checkpoint lands cleanly at the
        // `assistant<|im_end|>\n<|im_start|>user\n` boundary without mutating the
        // caller's committed session history.
        if compacted_history
            .last()
            .and_then(|m| m.get("role"))
            .and_then(|r| r.as_str())
            != Some("user")
        {
            compacted_history.push(json!({"role": "user", "content": "waiting"}));
        }
        let msgs = self
            .anchored_messages("agent", sys_prompt, compacted_history)
            .await;
        let payload = json!({
            "model": model,
            "stream": false,
            "max_tokens": 0,
            "temperature": 0,
            "tools": tools,
            "prompt_cache_key": cache_key,
            "kv_priority": KvPriority::Background.as_str(),
            "prefill_only": true,
            "kv_reason": "post_turn_bg_compact",
            "chat_template_kwargs": {"enable_thinking": enable_thinking},
            "messages": msgs,
        });
        let req = self
            .http_client()
            .post(self.endpoint_url("/v1/chat/completions"))
            .header("authorization", self.auth_header())
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(30))
            .json(&payload)
            .send();
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                if caps.server_interrupt && kv_bg_ctrl.should_notify_server() {
                    let _ = self.send_server_interrupt_http("background", "bg_compact_preempt").await;
                }
                return Ok(PrefillResult {
                    status: "cancelled".into(),
                    preempted: true,
                    ..Default::default()
                });
            }
            _ = kv_bg_tok.cancelled() => {
                if caps.server_interrupt && kv_bg_ctrl.should_notify_server() {
                    let _ = self.send_server_interrupt_http("background", "bg_compact_preempt").await;
                }
                return Ok(PrefillResult {
                    status: "cancelled".into(),
                    preempted: true,
                    ..Default::default()
                });
            }
            r = req => match r {
                Ok(resp) => resp,
                Err(e) => {
                    if e.is_timeout() && caps.server_interrupt {
                        let _ = self.send_server_interrupt_http("background", "bg_compact_preempt").await;
                    }
                    return Err(e).context("KVMem compacted agent prefill_only HTTP error");
                }
            },
        };
        if !resp.status().is_success() {
            return Err(anyhow!(
                "KVMem compacted agent prefill_only HTTP {}",
                resp.status()
            ));
        }
        let body: Value = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                if caps.server_interrupt && kv_bg_ctrl.should_notify_server() {
                    let _ = self.send_server_interrupt_http("background", "bg_compact_preempt").await;
                }
                return Ok(PrefillResult {
                    status: "cancelled".into(),
                    preempted: true,
                    ..Default::default()
                });
            }
            _ = kv_bg_tok.cancelled() => {
                if caps.server_interrupt && kv_bg_ctrl.should_notify_server() {
                    let _ = self.send_server_interrupt_http("background", "bg_compact_preempt").await;
                }
                return Ok(PrefillResult {
                    status: "cancelled".into(),
                    preempted: true,
                    ..Default::default()
                });
            }
            b = resp.json() => b.context("KVMem compacted agent prefill_only JSON")?,
        };
        if let Some(err_msg) = extract_error_message(&body) {
            return Err(anyhow!("KVMem engine error: {}", err_msg));
        }
        let dp = &body["kv_duplex"];
        let prompt_tokens = dp["prompt_tokens"]
            .as_u64()
            .or_else(|| body["usage"]["prompt_tokens"].as_u64())
            .unwrap_or(0);
        let cached_tokens = dp["cached_tokens"]
            .as_u64()
            .unwrap_or_else(|| extract_cached_tokens(&body["usage"]));
        let prefill_ms = dp["prefill_ms"].as_f64().unwrap_or(0.0).round() as u64;
        let raw_status = dp["status"].as_str().unwrap_or("");
        let dp_preempted = dp["preempted"].as_bool().unwrap_or(false);
        let (status, preempted) = if dp_preempted || raw_status.eq_ignore_ascii_case("preempted") {
            ("preempted".to_string(), true)
        } else if raw_status.eq_ignore_ascii_case("skipped_busy") {
            ("skipped_busy".to_string(), false)
        } else if raw_status.eq_ignore_ascii_case("cancelled") {
            ("cancelled".to_string(), true)
        } else if raw_status.eq_ignore_ascii_case("ok")
            || raw_status.eq_ignore_ascii_case("prefilled")
            || (raw_status.is_empty() && dp.is_null() && prompt_tokens > 0)
        {
            ("ok".to_string(), false)
        } else if raw_status.is_empty() {
            ("error".to_string(), false)
        } else {
            (raw_status.to_string(), false)
        };
        Ok(PrefillResult {
            status,
            prompt_tokens,
            cached_tokens,
            prefill_ms,
            preempted,
        })
    }

    /// Speculatively pre-encode a screenshot into KVMem VisionShm during SpeechStart
    /// (`POST /v1/vision/preencode`). Degrades cleanly when the server lacks support.
    pub async fn preencode_vision(
        &self,
        image_data_url: &str,
        cancel: CancellationToken,
    ) -> Result<bool> {
        if !self.api_mode().supports_kvmem_extensions() {
            return Ok(false);
        }
        let caps = self.probe_capabilities().await;
        if !self.enabled || !caps.vision_preencode || image_data_url.is_empty() {
            return Ok(false);
        }
        let req = self
            .http_client()
            .post(self.endpoint_url("/v1/vision/preencode"))
            .header("authorization", self.auth_header())
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(12))
            .json(&json!({"image_url": image_data_url}))
            .send();
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Ok(false),
            r = req => r.context("KVMem vision preencode HTTP error")?,
        };
        if !resp.status().is_success() {
            return Ok(false);
        }
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        Ok(body["ok"].as_bool().unwrap_or(false) && !body["preempted"].as_bool().unwrap_or(false))
    }

    /// Return the last cached warmup assistant acknowledgement for `lane`, if any.
    pub async fn lane_seed_assistant(&self, lane: &str) -> Option<String> {
        let st = self.state.lock().await;
        st.seeds.get(lane).map(|s| s.seed_assistant.clone())
    }

    /// Warm the dedicated read-only static agent anchor (`LANE_AGENT_ANCHOR` =
    /// `"dive-agent-anchor"`) with `[System (+ Tools), AGENT_SEED_USER]` and
    /// `kv_pin: true` (`kv_reason: "static_agent_anchor"`), while interactive agent
    /// turns remain on `LANE_AGENT` (`"dive-agent"`) without `kv_pin`.
    pub async fn warm_agent_anchor(
        &self,
        model: &str,
        sys_prompt: &str,
        tools: Value,
        cancel: CancellationToken,
    ) -> Result<bool> {
        self.warm_lane(
            "agent",
            model,
            sys_prompt,
            AGENT_SEED_USER,
            false,
            Some(tools),
            16,
            cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn warm_lane(
        &self,
        lane: &str,
        model: &str,
        sys_prompt: &str,
        seed_user: &str,
        json_mode: bool,
        tools: Option<Value>,
        max_tokens: u32,
        cancel: CancellationToken,
    ) -> Result<bool> {
        if !self.enabled || !self.api_mode().supports_kvmem_extensions() {
            return Ok(false);
        }
        let caps = self.probe_capabilities().await;
        let fp = seed_fingerprint(model, sys_prompt, seed_user, json_mode, tools.as_ref());
        {
            let st = self.state.lock().await;
            if let Some(existing) = st.seeds.get(lane) {
                if existing.seed_fingerprint == fp {
                    return Ok(true);
                }
            }
        }
        let use_agent_anchor = caps.has_codesign() || caps.kv_pin_native;
        let cache_key = self
            .lane_key(warm_cache_lane(lane, use_agent_anchor))
            .await;
        let mut payload = json!({
            "model": model,
            "stream": false,
            "temperature": 0,
            "max_tokens": max_tokens,
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": [
                {"role": "system", "content": sys_prompt},
                {"role": "user", "content": seed_user}
            ]
        });
        if let Some(k) = cache_key {
            payload["prompt_cache_key"] = Value::String(k);
        }
        if caps.has_codesign() {
            payload["kv_priority"] = Value::String(KvPriority::Interactive.as_str().into());
        }
        if caps.has_codesign() || caps.kv_pin_native {
            payload["kv_pin"] = Value::Bool(true);
            payload["kv_reason"] = Value::String(static_anchor_reason(lane).into());
        }
        if json_mode {
            payload["response_format"] = json!({"type": "json_object"});
        }
        if let Some(t) = tools {
            payload["tools"] = t;
        }
        let res = self
            .complete_json_raw(&payload, Duration::from_secs(60), cancel)
            .await?;
        let reply = res.content.trim().to_string();
        if reply.is_empty() {
            return Ok(false);
        }
        let mut st = self.state.lock().await;
        st.seeds.insert(
            lane.to_string(),
            LaneSeed {
                sys_hash: sys_prompt.to_string(),
                seed_fingerprint: fp,
                seed_user: seed_user.to_string(),
                seed_assistant: reply,
                warm_payload: payload,
            },
        );
        st.seed_age.insert(lane.to_string(), 0);
        st.needs_reseed.remove(lane);
        Ok(true)
    }

    async fn prefill_reanchor_raw(
        &self,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
        server_interrupt: bool,
    ) -> Result<bool> {
        let req = self
            .http_client()
            .post(self.endpoint_url("/v1/chat/completions"))
            .header("authorization", self.auth_header())
            .header("content-type", "application/json")
            .timeout(timeout)
            .json(payload)
            .send();
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            r = req => match r {
                Ok(resp) => resp,
                Err(e) => {
                    if e.is_timeout() && server_interrupt {
                        let _ = self.interrupt_server("background", "prefill_reanchor_timeout").await;
                    }
                    return Err(e).context("KVMem anchor reseed prefill HTTP error");
                }
            },
        };
        if !resp.status().is_success() {
            return Err(anyhow!("KVMem anchor reseed prefill HTTP {}", resp.status()));
        }
        let body: Value = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            b = resp.json() => b.context("KVMem anchor reseed prefill JSON")?,
        };
        if let Some(err_msg) = extract_error_message(&body) {
            return Err(anyhow!("KVMem engine error: {}", err_msg));
        }
        let dp = &body["kv_duplex"];
        if dp.is_object() {
            let status = dp["status"].as_str().unwrap_or("prefilled");
            let preempted = dp["preempted"].as_bool().unwrap_or(false);
            if preempted || !matches!(status, "ok" | "prefilled") {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Background idle maintenance:
    /// 1) Re-seed any lane whose 1-turn KVMem prefix snapshot was evicted (`needs_reseed`).
    ///    When `agent` needs reseeding on a `prefill_only` server and `seed_assistant` is
    ///    already known, re-anchors `dive-agent-anchor` via zero-decode background prefill
    ///    with `[System, seed_user, seed_assistant]` + `tools` + `kv_pin: true`.
    /// 2) On older servers without native `kv_pin_native` snapshot pinning, send cheap
    ///    background pings to keep aged anchor lanes warm. When `caps.kv_pin_native` is true,
    ///    skip routine age pings completely (zero GPU slot switches / zero keepalive churn).
    pub fn schedule_keepalive(&self, model: String, delay_ms: u64) {
        if !self.enabled || !self.keepalive_enabled || !self.api_mode().supports_kvmem_extensions() {
            return;
        }
        let client = self.clone();
        tokio::spawn(async move {
            let token = CancellationToken::new();
            {
                let mut st = client.state.lock().await;
                // Avoid disturbing `bg_cancel` (e.g. an immediately-arriving SpeechStart prefill)
                // when native pinning is active and no explicit reseed is pending.
                if st.caps.kv_pin_native && st.needs_reseed.is_empty() {
                    return;
                }
                if let Some(old) = st.bg_cancel.replace(token.clone()) {
                    old.cancel();
                }
            }
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            }
            let caps = client.capabilities().await;
            let use_agent_anchor = caps.has_codesign() || caps.kv_pin_native;
            for _ in 0..3 {
                if token.is_cancelled() {
                    break;
                }
                let pick: Option<(String, bool, LaneSeed)> = {
                    let st = client.state.lock().await;
                    let mut chosen: Option<(String, bool, LaneSeed)> = None;
                    for lane in ["fast", "compact", "agent"] {
                        if st.needs_reseed.contains(lane) {
                            if let Some(seed) = st.seeds.get(lane) {
                                chosen = Some((lane.to_string(), true, seed.clone()));
                                break;
                            }
                        }
                    }
                    if chosen.is_none() && !caps.kv_pin_native {
                        let mut best: Option<(String, u32, LaneSeed)> = None;
                        for lane in ["fast", "compact", "agent"] {
                            let age = st.seed_age.get(lane).copied().unwrap_or(0);
                            if age >= 5 {
                                if let Some(seed) = st.seeds.get(lane) {
                                    if best.as_ref().map(|b| age > b.1).unwrap_or(true) {
                                        best = Some((lane.to_string(), age, seed.clone()));
                                    }
                                }
                            }
                        }
                        chosen = best.map(|(l, _, s)| (l, false, s));
                    }
                    chosen
                };
                let Some((lane, is_reseed, seed)) = pick else {
                    break;
                };
                let idle = client
                    .is_idle(Duration::from_millis(900))
                    .await
                    .unwrap_or(false);
                if !idle || token.is_cancelled() {
                    break;
                }
                if is_reseed {
                    let mut reseed = seed.warm_payload.clone();
                    reseed["model"] = Value::String(model.clone());
                    reseed["stream"] = Value::Bool(false);
                    let prefill_reanchor = lane == "agent"
                        && caps.prefill_only
                        && !seed.seed_assistant.trim().is_empty();
                    if prefill_reanchor {
                        reseed["prompt_cache_key"] = Value::String(
                            if use_agent_anchor {
                                LANE_AGENT_ANCHOR
                            } else {
                                LANE_AGENT
                            }
                            .into(),
                        );
                        reseed["max_tokens"] = Value::Number(0.into());
                        reseed["prefill_only"] = Value::Bool(true);
                        reseed["kv_priority"] =
                            Value::String(KvPriority::Background.as_str().into());
                        reseed["kv_pin"] = Value::Bool(true);
                        reseed["kv_reason"] = Value::String(static_anchor_reason(&lane).into());
                        let mut msgs = seed.warm_payload["messages"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default();
                        msgs.push(json!({"role": "assistant", "content": seed.seed_assistant}));
                        reseed["messages"] = Value::Array(msgs);
                        match client
                            .prefill_reanchor_raw(
                                &reseed,
                                Duration::from_secs(20),
                                token.clone(),
                                caps.server_interrupt,
                            )
                            .await
                        {
                            Ok(true) => {
                                {
                                    let mut st = client.state.lock().await;
                                    st.needs_reseed.remove(&lane);
                                }
                                client.touch_lane(&lane, true).await;
                            }
                            Ok(false) | Err(_) => break,
                        }
                    } else {
                        if lane == "agent" && use_agent_anchor {
                            reseed["prompt_cache_key"] = Value::String(LANE_AGENT_ANCHOR.into());
                        }
                        if caps.has_codesign() {
                            reseed["kv_priority"] =
                                Value::String(KvPriority::Background.as_str().into());
                        }
                        if caps.has_codesign() || caps.kv_pin_native {
                            reseed["kv_pin"] = Value::Bool(true);
                            reseed["kv_reason"] =
                                Value::String(static_anchor_reason(&lane).into());
                        }
                        match client
                            .complete_json_raw(&reseed, Duration::from_secs(20), token.clone())
                            .await
                        {
                            Ok(res) => {
                                let reply = res.content.trim().to_string();
                                {
                                    let mut st = client.state.lock().await;
                                    if !reply.is_empty() {
                                        if let Some(s) = st.seeds.get_mut(&lane) {
                                            s.seed_assistant = reply;
                                        }
                                    }
                                    st.needs_reseed.remove(&lane);
                                }
                                client.touch_lane(&lane, true).await;
                            }
                            Err(_) => break,
                        }
                    }
                } else {
                    let mut ping = seed.warm_payload.clone();
                    ping["model"] = Value::String(model.clone());
                    ping["stream"] = Value::Bool(false);
                    if caps.prefill_only {
                        ping["max_tokens"] = Value::Number(0.into());
                        ping["kv_priority"] = Value::String(KvPriority::Background.as_str().into());
                        ping["prefill_only"] = Value::Bool(true);
                        ping["kv_pin"] = Value::Bool(true);
                    } else {
                        ping["max_tokens"] = Value::Number(1.into());
                    }
                    // Preserve `response_format` from `warm_payload`: PolyStrata's prepare_format
                    // augments the system message when response_format is set, so stripping it
                    // would diverge the prefix and evict the warm KV slot.
                    let mut msgs = seed.warm_payload["messages"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    msgs.push(json!({"role": "assistant", "content": seed.seed_assistant}));
                    msgs.push(json!({"role": "user", "content": "keepalive ping check"}));
                    ping["messages"] = Value::Array(msgs);
                    match client
                        .complete_json_raw(&ping, Duration::from_secs(12), token.clone())
                        .await
                    {
                        Ok(res) => {
                            if res.usage.prompt_tokens >= 500 && res.usage.cached_tokens == 0 {
                                let mut st = client.state.lock().await;
                                if st.seeds.contains_key(&lane) {
                                    st.needs_reseed.insert(lane.clone());
                                }
                            } else {
                                client.touch_lane(&lane, true).await;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        });
    }

    async fn enrich_codesign_fields(&self, p: &mut Value) {
        let (has_codesign, steering) = {
            let st = self.state.lock().await;
            (st.caps.has_codesign(), st.steering)
        };
        if !has_codesign {
            return;
        }
        if p.get("kv_priority").is_none() {
            let prio = if steering {
                KvPriority::Interrupt
            } else {
                KvPriority::Interactive
            };
            p["kv_priority"] = Value::String(prio.as_str().into());
        }
        // Do NOT inject `kv_pin: true` on interactive streaming turns (or transient
        // per-utterance `prefill_*_anchor()` calls): only static anchor warmups
        // (`warm_lane()` / static anchor reseed) set `kv_pin: true`, keeping native
        // `KvmemSessions` pin quota strictly reserved for read-only static anchors.
    }

    pub async fn complete_json_raw(
        &self,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<ChatResult> {
        match self.api_mode() {
            LlmApiMode::OpenAiCompatible => {
                self.complete_json_raw_openai_compatible(payload, timeout, cancel)
                    .await
            }
            mode => {
                self.complete_json_raw_provider(mode, payload, timeout, cancel)
                    .await
            }
        }
    }

    async fn complete_json_raw_openai_compatible(
        &self,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<ChatResult> {
        // Qwen-Omni Chat Completions are stream-only. Route ordinary generating
        // calls through the existing SSE parser while leaving zero-token KVMem
        // prefills and all non-Omni models on their original JSON path.
        if payload
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(omni::is_omni_model)
            && payload
                .get("max_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
            && payload.get("stream").and_then(Value::as_bool) != Some(true)
        {
            let mut stream_payload = payload.clone();
            stream_payload["stream"] = Value::Bool(true);
            // Non-streaming JSON callers (warmup, fast router, compact loop, overlay,
            // verification) must never synthesize spoken audio even when DIVE_OMNI_OUTPUT=text+audio.
            stream_payload[omni::INTERNAL_ALLOW_AUDIO_KEY] = Value::Bool(false);
            return self
                .complete_stream_with_progress(&stream_payload, timeout, cancel, |_| {})
                .await;
        }
        let mut request_payload = payload.clone();
        let base_url = self.base_url();
        omni::apply_omni_request_fields_for_endpoint(&mut request_payload, false, &base_url);
        let (codesign, budget_unsupported) = {
            let st = self.state.lock().await;
            (st.caps.has_codesign(), st.reasoning_budget_unsupported)
        };
        omni::strip_stock_extensions(&mut request_payload, codesign);
        if budget_unsupported {
            strip_reasoning_budget_fields(&mut request_payload);
        }
        let t0 = Instant::now();
        let resp = {
            let mut attempt = 0u8;
            loop {
                let req = self
                    .http_client()
                    .post(self.endpoint_url("/v1/chat/completions"))
                    .header("authorization", self.auth_header())
                    .header("content-type", "application/json")
                    .timeout(timeout)
                    .json(&request_payload)
                    .send();
                let resp = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
                    r = req => match r {
                        Ok(resp) => resp,
                        Err(e) => {
                            let detail = format_error_chain(&e);
                            return Err(anyhow::Error::new(e).context(format!(
                                "KVMem HTTP error after {:.1}s: {}",
                                t0.elapsed().as_secs_f64(),
                                detail
                            )));
                        }
                    },
                };
                if resp.status().is_success() {
                    break resp;
                }
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if attempt == 0
                    && payload_has_reasoning_budget(&request_payload)
                    && is_reasoning_budget_rejection(status, &body)
                {
                    attempt = 1;
                    self.state.lock().await.reasoning_budget_unsupported = true;
                    strip_reasoning_budget_fields(&mut request_payload);
                    tracing::warn!(
                        "endpoint rejected reasoning_budget_tokens (HTTP {}: {}); latching off and retrying once without budget field",
                        status,
                        truncate_utf8(body.trim(), 200)
                    );
                    continue;
                }
                return Err(anyhow!(
                    "KVMem HTTP {}: {}",
                    status,
                    truncate_utf8(&body, 200)
                ));
            }
        };
        let body: Value = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            b = resp.json() => b.context("KVMem invalid JSON")?,
        };
        if let Some(err_msg) = extract_error_message(&body) {
            return Err(anyhow!("KVMem engine error: {}", err_msg));
        }
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let msg = &body["choices"][0]["message"];
        let content = msg["content"].as_str().unwrap_or("").to_string();
        let tool_calls = parse_tool_calls(&msg["tool_calls"]);
        let audio = msg["audio"]["data"]
            .as_str()
            .and_then(|encoded| base64::engine::general_purpose::STANDARD.decode(encoded).ok());
        let finish_reason = body["choices"][0]["finish_reason"]
            .as_str()
            .map(|s| s.to_string());
        let mut usage = parse_usage(&body["usage"]);
        apply_timings_cache_fallback(&mut usage, body["timings"]["cache_n"].as_u64());
        if finish_reason.as_deref() == Some("error") && content.is_empty() && tool_calls.is_empty() {
            return Err(anyhow!("KVMem engine error (finish_reason=error)"));
        }
        Ok(ChatResult {
            content,
            tool_calls,
            audio,
            usage,
            finish_reason,
            elapsed_ms,
            ttft_ms: elapsed_ms,
        })
    }

    async fn complete_json_raw_provider(
        &self,
        mode: LlmApiMode,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<ChatResult> {
        let t0 = Instant::now();
        let (path, request) = match mode {
            LlmApiMode::OpenAiResponses => {
                ("/v1/responses", openai_responses::build_request(payload, false))
            }
            LlmApiMode::AnthropicMessages => {
                ("/v1/messages", anthropic::build_request(payload, false))
            }
            LlmApiMode::OpenAiCompatible => unreachable!(),
        };
        let req = self
            .apply_auth(mode, self.http_client().post(self.endpoint_url(path)))
            .header("content-type", "application/json")
            .timeout(timeout)
            .json(&request)
            .send();
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            r = req => match r {
                Ok(resp) => resp,
                Err(e) => {
                    let detail = format_error_chain(&e);
                    return Err(anyhow::Error::new(e).context(format!(
                        "LLM HTTP error after {:.1}s: {}",
                        t0.elapsed().as_secs_f64(),
                        detail
                    )));
                }
            },
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "LLM HTTP {}: {}",
                status,
                truncate_utf8(&body, 500)
            ));
        }
        let body: Value = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            b = resp.json() => b.context("LLM invalid JSON")?,
        };
        if let Some(err_msg) = extract_error_message(&body) {
            return Err(anyhow!("LLM engine error: {}", err_msg));
        }
        let result = match mode {
            LlmApiMode::OpenAiResponses => openai_responses::parse_response(&body),
            LlmApiMode::AnthropicMessages => anthropic::parse_response(&body),
            LlmApiMode::OpenAiCompatible => unreachable!(),
        }?;
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let result = ChatResult {
            ttft_ms: elapsed_ms,
            elapsed_ms,
            ..result
        };
        self.record_call_usage(&result.usage, result.ttft_ms).await;
        Ok(result)
    }

    /// Streaming SSE completion with instant mid-prefill / mid-decode abort and
    /// automatic KVMem co-design priority enrichment.
    ///
    /// `timeout` is treated as the per-chunk SSE **idle read timeout** (reset by any
    /// received bytes, including `: keep-alive\n\n` heartbeats during long cold prefill),
    /// rather than a hard total wall-clock cap. First-byte and overall safety caps are
    /// derived via [`StreamTimeouts::for_request`].
    pub async fn complete_stream(
        &self,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<ChatResult> {
        self.complete_stream_with_progress(payload, timeout, cancel, |_| {})
            .await
    }

    /// Streaming SSE completion that periodically notifies `on_progress` (~350ms cadence)
    /// while generating long tool-call arguments or replies so HUDs stay responsive.
    ///
    /// `timeout` is treated as the per-chunk SSE **idle read timeout** (reset by any
    /// received bytes, including `: keep-alive\n\n` heartbeats during long cold prefill),
    /// rather than a hard total wall-clock cap. First-byte and overall safety caps are
    /// derived via [`StreamTimeouts::for_request`].
    pub async fn complete_stream_with_progress<F>(
        &self,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
        on_progress: F,
    ) -> Result<ChatResult>
    where
        F: FnMut(StreamProgress) + Send,
    {
        self.complete_stream_with_optional_timeouts(
            payload,
            Some(timeout),
            None,
            cancel,
            on_progress,
            |_| {},
        )
        .await
    }

    /// Streaming SSE completion that invokes `on_delta` immediately for every non-empty
    /// text content chunk as tokens arrive (enabling line-by-line streaming DSL execution
    /// before `[DONE]`), while still reporting periodic `on_progress` updates and full usage.
    pub async fn complete_stream_with_deltas<F, D>(
        &self,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
        on_progress: F,
        on_delta: D,
    ) -> Result<ChatResult>
    where
        F: FnMut(StreamProgress) + Send,
        D: FnMut(&str) + Send,
    {
        self.complete_stream_with_optional_timeouts(
            payload,
            Some(timeout),
            None,
            cancel,
            on_progress,
            on_delta,
        )
        .await
    }

    /// Streaming SSE completion with explicit [`StreamTimeouts`] control across all
    /// supported wire protocol modes (`OpenAiCompatible`, `OpenAiResponses`, `AnthropicMessages`).
    pub async fn complete_stream_with_timeouts<F>(
        &self,
        payload: &Value,
        timeouts: StreamTimeouts,
        cancel: CancellationToken,
        on_progress: F,
    ) -> Result<ChatResult>
    where
        F: FnMut(StreamProgress) + Send,
    {
        self.complete_stream_with_optional_timeouts(
            payload,
            None,
            Some(timeouts),
            cancel,
            on_progress,
            |_| {},
        )
        .await
    }

    async fn complete_stream_with_optional_timeouts<F, D>(
        &self,
        payload: &Value,
        idle_timeout: Option<Duration>,
        explicit_timeouts: Option<StreamTimeouts>,
        cancel: CancellationToken,
        on_progress: F,
        on_delta: D,
    ) -> Result<ChatResult>
    where
        F: FnMut(StreamProgress) + Send,
        D: FnMut(&str) + Send,
    {
        let mode = self.api_mode();
        let can_retry = mode == LlmApiMode::OpenAiCompatible
            && payload_has_reasoning_budget(payload)
            && !self.reasoning_budget_unsupported().await;
        let (path, body_bytes) = self.prepare_stream_request(mode, payload).await?;
        let timeouts = explicit_timeouts.unwrap_or_else(|| {
            StreamTimeouts::for_request(
                idle_timeout.unwrap_or(Duration::from_secs(60)),
                body_bytes.len(),
            )
        });
        let (resp, timing) = match self
            .open_staged_stream(mode, path, body_bytes, timeouts, &cancel, can_retry)
            .await?
        {
            StreamOpenOutcome::Ready(resp, timing) => (resp, timing),
            StreamOpenOutcome::RetryWithoutReasoningBudget(reason) => {
                self.state.lock().await.reasoning_budget_unsupported = true;
                tracing::warn!(
                    "endpoint rejected reasoning_budget_tokens ({}); latching off and retrying once without budget field",
                    reason
                );
                let mut retry_payload = payload.clone();
                strip_reasoning_budget_fields(&mut retry_payload);
                let (retry_path, retry_bytes) =
                    self.prepare_stream_request(mode, &retry_payload).await?;
                let retry_timeouts = explicit_timeouts.unwrap_or_else(|| {
                    StreamTimeouts::for_request(
                        idle_timeout.unwrap_or(Duration::from_secs(60)),
                        retry_bytes.len(),
                    )
                });
                match self
                    .open_staged_stream(mode, retry_path, retry_bytes, retry_timeouts, &cancel, false)
                    .await?
                {
                    StreamOpenOutcome::Ready(resp, timing) => (resp, timing),
                    StreamOpenOutcome::RetryWithoutReasoningBudget(_) => unreachable!(),
                }
            }
        };
        let t0 = timing.t0;
        let reader = timing.into_reader(resp.bytes_stream());
        match mode {
            LlmApiMode::OpenAiCompatible => {
                self.consume_stream_openai_compatible(reader, t0, cancel, on_progress, on_delta)
                    .await
            }
            mode => {
                self.consume_stream_provider(mode, reader, t0, cancel, on_progress, on_delta)
                    .await
            }
        }
    }

    async fn prepare_stream_request(
        &self,
        mode: LlmApiMode,
        payload: &Value,
    ) -> Result<(&'static str, Vec<u8>)> {
        self.cancel_background().await;
        match mode {
            LlmApiMode::OpenAiCompatible => {
                let mut p = payload.clone();
                p["stream"] = Value::Bool(true);
                p["stream_options"] = json!({"include_usage": true});
                self.enrich_codesign_fields(&mut p).await;
                let base_url = self.base_url();
                omni::apply_omni_request_fields_for_endpoint(&mut p, true, &base_url);
                let (codesign, budget_unsupported) = {
                    let st = self.state.lock().await;
                    (st.caps.has_codesign(), st.reasoning_budget_unsupported)
                };
                omni::strip_stock_extensions(&mut p, codesign);
                if budget_unsupported {
                    strip_reasoning_budget_fields(&mut p);
                }
                let body = serde_json::to_vec(&p).context("KVMem serialize stream payload")?;
                Ok(("/v1/chat/completions", body))
            }
            LlmApiMode::OpenAiResponses => {
                let req = openai_responses::build_request(payload, true);
                let body = serde_json::to_vec(&req).context("LLM serialize stream payload")?;
                Ok(("/v1/responses", body))
            }
            LlmApiMode::AnthropicMessages => {
                let req = anthropic::build_request(payload, true);
                let body = serde_json::to_vec(&req).context("LLM serialize stream payload")?;
                Ok(("/v1/messages", body))
            }
        }
    }

    async fn open_staged_stream(
        &self,
        mode: LlmApiMode,
        path: &str,
        body_bytes: Vec<u8>,
        timeouts: StreamTimeouts,
        cancel: &CancellationToken,
        can_retry_reasoning_budget: bool,
    ) -> Result<StreamOpenOutcome> {
        let label = if mode == LlmApiMode::OpenAiCompatible {
            "KVMem"
        } else {
            "LLM"
        };
        let timing = StagedStreamTiming::new(label, body_bytes.len(), timeouts);

        // Intentionally omit `reqwest::RequestBuilder::timeout(...)`: reqwest's
        // per-request timeout is a hard total wall-clock cap from send through full
        // response body completion and would kill healthy long prefills/streams even
        // when the server actively sends `: keep-alive\n\n` heartbeats.
        let send_fut = self
            .apply_auth(mode, self.http_client().post(self.endpoint_url(path)))
            .header("content-type", "application/json")
            .body(body_bytes)
            .send();

        let header_deadline = timing.first_byte_deadline.min(timing.total_deadline);
        let header_capped_by_total = timing.total_deadline < timing.first_byte_deadline;
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            res = tokio::time::timeout_at(header_deadline, send_fut) => match res {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => {
                    let detail = format_error_chain(&e);
                    return Err(anyhow::Error::new(e).context(format!(
                        "{} stream upstream HTTP error after {:.1}s: {}",
                        timing.label,
                        timing.t0.elapsed().as_secs_f64(),
                        detail
                    )));
                }
                Err(_elapsed) => {
                    if header_capped_by_total {
                        return Err(anyhow!(
                            "{} SSE total timeout: stream exceeded {} total limit while awaiting response headers",
                            timing.label,
                            format_duration(timing.total_timeout),
                        ));
                    }
                    return Err(anyhow!(
                        "{} prefill/first-byte timeout: no response headers received within {} (payload {} bytes)",
                        timing.label,
                        format_duration(timing.first_byte_timeout),
                        timing.payload_bytes,
                    ));
                }
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let remaining_total = timing
                .total_deadline
                .saturating_duration_since(tokio::time::Instant::now());
            let err_body_wait = timing
                .idle_timeout
                .min(Duration::from_secs(5))
                .min(remaining_total);
            let body = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
                res = tokio::time::timeout(err_body_wait, resp.text()) => {
                    res.ok().and_then(|r| r.ok()).unwrap_or_default()
                }
            };
            let trimmed = body.trim();
            if can_retry_reasoning_budget && is_reasoning_budget_rejection(status, trimmed) {
                return Ok(StreamOpenOutcome::RetryWithoutReasoningBudget(
                    truncate_utf8(trimmed, 200).to_string(),
                ));
            }
            if trimmed.is_empty() {
                return Err(anyhow!("{} stream HTTP {}", timing.label, status));
            }
            let max_snippet = if mode == LlmApiMode::OpenAiCompatible {
                200
            } else {
                500
            };
            return Err(anyhow!(
                "{} stream HTTP {}: {}",
                timing.label,
                status,
                truncate_utf8(trimmed, max_snippet)
            ));
        }

        Ok(StreamOpenOutcome::Ready(resp, timing))
    }

    async fn consume_stream_openai_compatible<S, B, F, D>(
        &self,
        mut reader: StagedSseReader<S>,
        t0: Instant,
        cancel: CancellationToken,
        mut on_progress: F,
        mut on_delta: D,
    ) -> Result<ChatResult>
    where
        S: futures_util::Stream<Item = std::result::Result<B, reqwest::Error>> + Unpin,
        B: AsRef<[u8]>,
        F: FnMut(StreamProgress) + Send,
        D: FnMut(&str) + Send,
    {
        let mut lines = Vec::new();
        let mut content = String::new();
        let mut audio_bytes = Vec::new();
        let mut audio_started = false;
        let mut usage = Usage::default();
        let mut timings_cache_n: Option<u64> = None;
        let mut finish_reason: Option<String> = None;
        let mut stream_error: Option<String> = None;
        let mut ttft_ms = 0u64;
        let mut saw_done = false;
        let mut tc_map: HashMap<usize, (String, String, String)> = HashMap::new();
        let mut last_progress_at = Instant::now();
        let mut active_tool_name = String::new();
        let mut total_args_bytes = 0usize;
        let mut total_reasoning_bytes = 0usize;

        while reader.next_lines(&cancel, &mut lines).await? {
            for line in &lines {
                if line.is_empty() || line.starts_with(':') {
                    continue;
                }
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    if audio_started {
                        self.emit_audio_chunk(Vec::new(), false, true);
                    }
                    saw_done = true;
                    break;
                }
                let Ok(v) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                if let Some(err_msg) = extract_error_message(&v) {
                    stream_error = Some(err_msg);
                    continue;
                }
                if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                    usage = parse_usage(u);
                }
                if let Some(cn) = v["timings"]["cache_n"].as_u64() {
                    timings_cache_n = Some(cn);
                }
                if let Some(fr) = v["choices"][0]["finish_reason"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    finish_reason = Some(fr.to_string());
                }
                let delta = &v["choices"][0]["delta"];
                if let Some(rc) = delta["reasoning_content"]
                    .as_str()
                    .or_else(|| delta["reasoning"].as_str())
                {
                    if !rc.is_empty() {
                        total_reasoning_bytes += rc.len();
                    }
                }
                if let Some(c) = delta["content"].as_str() {
                    if !c.is_empty() {
                        if ttft_ms == 0 {
                            ttft_ms = t0.elapsed().as_millis() as u64;
                        }
                        content.push_str(c);
                        on_delta(c);
                    }
                }
                if let Some(audio) = delta.get("audio") {
                    if let Some(encoded) = audio["data"].as_str().filter(|s| !s.is_empty()) {
                        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded)
                        {
                            let first_audio = !audio_started;
                            audio_started = true;
                            audio_bytes.extend_from_slice(&decoded);
                            self.emit_audio_chunk(decoded, first_audio, false);
                        }
                    }
                    if let Some(transcript) = audio["transcript"].as_str() {
                        if !transcript.is_empty() {
                            if ttft_ms == 0 {
                                ttft_ms = t0.elapsed().as_millis() as u64;
                            }
                            content.push_str(transcript);
                        }
                    }
                }
                if let Some(arr) = delta["tool_calls"].as_array() {
                    if ttft_ms == 0 {
                        ttft_ms = t0.elapsed().as_millis() as u64;
                    }
                    for tc in arr {
                        let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                        let entry = tc_map.entry(idx).or_default();
                        if let Some(id) = tc["id"].as_str() {
                            entry.0.push_str(id);
                        }
                        if let Some(name) = tc["function"]["name"].as_str() {
                            entry.1.push_str(name);
                            if !entry.1.is_empty() {
                                active_tool_name = entry.1.clone();
                            }
                        }
                        if let Some(args) = tc["function"]["arguments"].as_str() {
                            entry.2.push_str(args);
                            total_args_bytes += args.len();
                        }
                    }
                }
            }
            if !saw_done
                && last_progress_at.elapsed() >= Duration::from_millis(350)
                && (total_args_bytes >= 120 || content.len() >= 60 || total_reasoning_bytes >= 80)
            {
                last_progress_at = Instant::now();
                on_progress(StreamProgress {
                    tool_name: active_tool_name.clone(),
                    args_bytes: total_args_bytes,
                    content_bytes: content.len(),
                    reasoning_bytes: total_reasoning_bytes,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                });
            }
            if saw_done {
                break;
            }
        }
        if audio_started && !saw_done {
            self.emit_audio_chunk(Vec::new(), false, true);
        }
        if let Some(err_msg) = stream_error {
            if content.is_empty() && tc_map.is_empty() && audio_bytes.is_empty() {
                return Err(anyhow!("KVMem engine error: {}", err_msg));
            }
        }
        if finish_reason.as_deref() == Some("error")
            && content.is_empty()
            && tc_map.is_empty()
            && audio_bytes.is_empty()
        {
            return Err(anyhow!("KVMem engine error (finish_reason=error)"));
        }
        if !saw_done && content.is_empty() && tc_map.is_empty() && audio_bytes.is_empty() {
            return Err(anyhow!(
                "Truncated SSE stream: upstream closed connection after {:.1}s without [DONE] or output ({} bytes received)",
                t0.elapsed().as_secs_f64(),
                reader.total_body_bytes(),
            ));
        }
        if saw_done
            && content.is_empty()
            && tc_map.is_empty()
            && audio_bytes.is_empty()
            && usage.completion_tokens == 0
        {
            return Err(anyhow!("KVMem empty completion (0 output tokens)"));
        }
        let mut indices: Vec<usize> = tc_map.keys().copied().collect();
        indices.sort_unstable();
        let tool_calls = indices
            .into_iter()
            .filter_map(|i| {
                let (id, name, arguments) = tc_map.remove(&i)?;
                if name.is_empty() {
                    None
                } else {
                    Some(ToolCall {
                        id: if id.is_empty() {
                            format!("call_{}", i)
                        } else {
                            id
                        },
                        name,
                        arguments,
                    })
                }
            })
            .collect();
        apply_timings_cache_fallback(&mut usage, timings_cache_n);
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let final_ttft = if ttft_ms == 0 { elapsed_ms } else { ttft_ms };
        self.record_call_usage(&usage, final_ttft).await;
        Ok(ChatResult {
            content,
            tool_calls,
            audio: if audio_bytes.is_empty() { None } else { Some(audio_bytes) },
            usage,
            finish_reason,
            elapsed_ms,
            ttft_ms: final_ttft,
        })
    }

    async fn consume_stream_provider<S, B, F, D>(
        &self,
        mode: LlmApiMode,
        mut reader: StagedSseReader<S>,
        t0: Instant,
        cancel: CancellationToken,
        mut on_progress: F,
        mut on_delta: D,
    ) -> Result<ChatResult>
    where
        S: futures_util::Stream<Item = std::result::Result<B, reqwest::Error>> + Unpin,
        B: AsRef<[u8]>,
        F: FnMut(StreamProgress) + Send,
        D: FnMut(&str) + Send,
    {
        let mut lines = Vec::new();
        let mut event_name = String::new();
        let mut ttft_ms = 0u64;
        let mut last_progress_at = Instant::now();
        let mut oa_acc = openai_responses::SseAccumulator::default();
        let mut an_acc = anthropic::SseAccumulator::default();

        while reader.next_lines(&cancel, &mut lines).await? {
            for line in &lines {
                if line.is_empty() || line.starts_with(':') {
                    continue;
                }
                if let Some(name) = line.strip_prefix("event:") {
                    event_name = name.trim().to_string();
                    continue;
                }
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    match mode {
                        LlmApiMode::OpenAiResponses => oa_acc.saw_done = true,
                        LlmApiMode::AnthropicMessages => an_acc.saw_done = true,
                        LlmApiMode::OpenAiCompatible => unreachable!(),
                    }
                    break;
                }
                let Ok(v) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                let kind = v["type"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!event_name.is_empty()).then_some(event_name.as_str()))
                    .unwrap_or("");
                let (produced_token, saw_done, tool_name, args_bytes, content_bytes, reasoning_bytes) =
                    match mode {
                        LlmApiMode::OpenAiResponses => {
                            if let Some(err_msg) = extract_error_message(&v) {
                                oa_acc.stream_error = Some(err_msg);
                            }
                            let prev_len = oa_acc.content.len();
                            let tok = oa_acc.on_event(kind, &v);
                            if oa_acc.content.len() > prev_len {
                                on_delta(&oa_acc.content[prev_len..]);
                            }
                            (
                                tok,
                                oa_acc.saw_done,
                                oa_acc.active_tool_name.clone(),
                                oa_acc.total_args_bytes,
                                oa_acc.content.len(),
                                oa_acc.total_reasoning_bytes,
                            )
                        }
                        LlmApiMode::AnthropicMessages => {
                            if let Some(err_msg) = extract_error_message(&v) {
                                an_acc.stream_error = Some(err_msg);
                            }
                            let prev_len = an_acc.content.len();
                            let tok = an_acc.on_event(kind, &v);
                            if an_acc.content.len() > prev_len {
                                on_delta(&an_acc.content[prev_len..]);
                            }
                            (
                                tok,
                                an_acc.saw_done,
                                an_acc.active_tool_name.clone(),
                                an_acc.total_args_bytes,
                                an_acc.content.len(),
                                an_acc.total_reasoning_bytes,
                            )
                        }
                        LlmApiMode::OpenAiCompatible => unreachable!(),
                    };
                if produced_token && ttft_ms == 0 {
                    ttft_ms = t0.elapsed().as_millis() as u64;
                }
                if !saw_done
                    && last_progress_at.elapsed() >= Duration::from_millis(350)
                    && (args_bytes >= 120 || content_bytes >= 60 || reasoning_bytes >= 80)
                {
                    last_progress_at = Instant::now();
                    on_progress(StreamProgress {
                        tool_name,
                        args_bytes,
                        content_bytes,
                        reasoning_bytes,
                        elapsed_ms: t0.elapsed().as_millis() as u64,
                    });
                }
                event_name.clear();
            }
            let done = match mode {
                LlmApiMode::OpenAiResponses => oa_acc.saw_done,
                LlmApiMode::AnthropicMessages => an_acc.saw_done,
                LlmApiMode::OpenAiCompatible => unreachable!(),
            };
            if done {
                break;
            }
        }

        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let finished = match mode {
            LlmApiMode::OpenAiResponses => oa_acc.finish(elapsed_ms, ttft_ms),
            LlmApiMode::AnthropicMessages => an_acc.finish(elapsed_ms, ttft_ms),
            LlmApiMode::OpenAiCompatible => unreachable!(),
        };
        let result = match finished {
            Ok(res) => res,
            Err(e) if e.to_string() == "Truncated SSE stream" => {
                return Err(anyhow!(
                    "Truncated SSE stream: upstream closed connection after {:.1}s without completion event or output ({} bytes received)",
                    t0.elapsed().as_secs_f64(),
                    reader.total_body_bytes(),
                ));
            }
            Err(e) => return Err(e),
        };
        self.record_call_usage(&result.usage, result.ttft_ms).await;
        Ok(result)
    }
}

enum StreamOpenOutcome {
    Ready(reqwest::Response, StagedStreamTiming),
    RetryWithoutReasoningBudget(String),
}

fn payload_has_reasoning_budget(payload: &Value) -> bool {
    payload.get("reasoning_budget_tokens").is_some()
        || payload.get("thinking_budget_tokens").is_some()
}

fn strip_reasoning_budget_fields(payload: &mut Value) -> bool {
    let Some(obj) = payload.as_object_mut() else {
        return false;
    };
    let r1 = obj.remove("reasoning_budget_tokens").is_some();
    let r2 = obj.remove("thinking_budget_tokens").is_some();
    r1 || r2
}

/// Detect HTTP 400/422 rejections specifically caused by sending
/// `reasoning_budget_tokens` / `thinking_budget_tokens` to an OpenAI-compatible
/// server or chat template that cannot enforce thinking budgets (for example
/// `llama-kvmem-server` returning `"the current chat template has no usable
/// thinking markers; cannot enforce reasoning_budget_tokens"`).
fn is_reasoning_budget_rejection(status: StatusCode, body: &str) -> bool {
    if status != StatusCode::BAD_REQUEST && status != StatusCode::UNPROCESSABLE_ENTITY {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    if lower.contains("no usable thinking markers") {
        return true;
    }
    let mentions_budget = lower.contains("reasoning_budget_tokens")
        || lower.contains("thinking_budget_tokens");
    if !mentions_budget {
        return false;
    }
    [
        "cannot enforce",
        "unsupported",
        "unknown",
        "unrecognized",
        "unexpected",
        "extra inputs are not permitted",
        "not allowed",
        "not supported",
        "invalid",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn extract_cached_tokens(usage: &Value) -> u64 {
    usage["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| usage["prompt_cache_hit_tokens"].as_u64())
        .or_else(|| usage["cache_read_input_tokens"].as_u64())
        .unwrap_or(0)
}

fn apply_timings_cache_fallback(usage: &mut Usage, timings_cache_n: Option<u64>) {
    if usage.cached_tokens == 0 {
        if let Some(cn) = timings_cache_n.filter(|&c| c > 0) {
            usage.cached_tokens = if usage.prompt_tokens > 0 {
                cn.min(usage.prompt_tokens)
            } else {
                cn
            };
        }
    }
}

fn parse_usage(v: &Value) -> Usage {
    Usage {
        prompt_tokens: v["prompt_tokens"].as_u64().unwrap_or(0),
        completion_tokens: v["completion_tokens"].as_u64().unwrap_or(0),
        cached_tokens: extract_cached_tokens(v),
    }
}

fn parse_tool_calls(v: &Value) -> Vec<ToolCall> {
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|tc| {
            let id = tc["id"].as_str()?.to_string();
            let name = tc["function"]["name"].as_str()?.to_string();
            let arguments = tc["function"]["arguments"]
                .as_str()
                .unwrap_or("{}")
                .to_string();
            Some(ToolCall {
                id,
                name,
                arguments,
            })
        })
        .collect()
}

fn warm_cache_lane(lane: &str, use_agent_anchor: bool) -> &str {
    match lane {
        "agent" if use_agent_anchor => "agent-anchor",
        other => other,
    }
}

fn static_anchor_reason(lane: &str) -> &'static str {
    match lane {
        "agent" | "agent-anchor" => "static_agent_anchor",
        "fast" => "static_fast_anchor",
        "compact" => "static_compact_anchor",
        _ => "static_lane_anchor",
    }
}

struct Fnv1a128(u128);

impl Fnv1a128 {
    const OFFSET_BASIS: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;

    fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }

    fn update_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u128;
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    fn update_len_prefixed(&mut self, bytes: &[u8]) {
        self.update_bytes(&(bytes.len() as u64).to_le_bytes());
        self.update_bytes(bytes);
    }

    fn update_canonical_json(&mut self, v: &Value) {
        match v {
            Value::Null => self.update_bytes(&[0x01]),
            Value::Bool(b) => self.update_bytes(&[0x02, u8::from(*b)]),
            Value::Number(n) => {
                self.update_bytes(&[0x03]);
                self.update_len_prefixed(n.to_string().as_bytes());
            }
            Value::String(s) => {
                self.update_bytes(&[0x04]);
                self.update_len_prefixed(s.as_bytes());
            }
            Value::Array(arr) => {
                self.update_bytes(&[0x05]);
                self.update_bytes(&(arr.len() as u64).to_le_bytes());
                for item in arr {
                    self.update_canonical_json(item);
                }
            }
            Value::Object(map) => {
                self.update_bytes(&[0x06]);
                self.update_bytes(&(map.len() as u64).to_le_bytes());
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                for (k, val) in entries {
                    self.update_len_prefixed(k.as_bytes());
                    self.update_canonical_json(val);
                }
            }
        }
    }

    fn finish_hex(self) -> String {
        format!("{:032x}", self.0)
    }
}

fn seed_fingerprint(
    model: &str,
    sys_prompt: &str,
    seed_user: &str,
    json_mode: bool,
    tools: Option<&Value>,
) -> String {
    let mut h = Fnv1a128::new();
    h.update_len_prefixed(model.as_bytes());
    h.update_len_prefixed(sys_prompt.as_bytes());
    h.update_len_prefixed(seed_user.as_bytes());
    h.update_bytes(&[u8::from(json_mode)]);
    match tools {
        None => h.update_bytes(&[0x00]),
        Some(v) => {
            h.update_bytes(&[0x01]);
            h.update_canonical_json(v);
        }
    }
    h.finish_hex()
}

fn apply_capabilities_json(v: &Value, caps: &mut ServerCapabilities) {
    caps.codesign_version = v["codesign_version"].as_u64().unwrap_or(0) as u32;
    if let Some(feats) = v["features"].as_array() {
        for f in feats.iter().filter_map(|x| x.as_str()) {
            match f {
                "priority_preempt" => caps.priority_preempt = true,
                "priority_queue" => caps.priority_queue = true,
                "tenant_isolation" => caps.tenant_isolation = true,
                "prefill_only" => caps.prefill_only = true,
                "server_interrupt" => caps.server_interrupt = true,
                "pin_registry" => caps.pin_registry = true,
                "native_kv_pin" | "kv_pin_native" => caps.kv_pin_native = true,
                "vision_preencode" => caps.vision_preencode = true,
                "sparse_context_paging" => caps.kvmem_sparse_paging = true,
                "stale_vision_eviction" => caps.stale_vision_eviction = true,
                _ => {}
            }
        }
    }
    if v["kv_pin_native"].as_bool() == Some(true) {
        caps.kv_pin_native = true;
    }
    if let Some(mc) = v["max_context"].as_u64() {
        caps.max_context = mc;
    }
    if let Some(kb) = v["kvmem_budget"].as_u64() {
        caps.kvmem_budget = kb;
    }
    if let Some(sp) = v["kvmem_sparse_paging"].as_bool() {
        caps.kvmem_sparse_paging = sp;
    }
    if v["stale_vision_keep_recent"].as_u64().unwrap_or(0) > 0 {
        caps.stale_vision_eviction = true;
    }
    if let (Some(experts), Some(expert_slots)) =
        (v["experts"].as_u64(), v["expert_slots"].as_u64())
    {
        if let Some(raw_pct) = expert_slots.saturating_mul(100).checked_div(experts) {
            let all_cached = v["all_cached"].as_bool().unwrap_or(false)
                || v["all_cached"].as_u64().unwrap_or(0) >= 1;
            caps.expert_cache_pct = Some(raw_pct.min(100) as u8);
            caps.tight_vram_moe = !all_cached && expert_slots.saturating_mul(3) < experts;
        }
    }
}

fn apply_metrics_capabilities(v: &Value, caps: &mut ServerCapabilities) {
    let Some(eng) = v.get("engine") else {
        return;
    };
    if let Some(dp) = eng.get("duplex_protocol").and_then(|x| x.as_u64()) {
        if dp >= 1 {
            caps.codesign_version = dp as u32;
            caps.priority_preempt = true;
            caps.prefill_only = true;
            caps.pin_registry = true;
            caps.probed = true;
        }
    }
    if eng
        .get("vision_preencode")
        .and_then(|x| x.as_u64())
        .unwrap_or(0)
        >= 1
    {
        caps.vision_preencode = true;
        caps.probed = true;
    }
    if caps.vision_available.is_none() {
        if let Some(img) = eng.get("images").and_then(|x| x.as_bool()) {
            caps.vision_available = Some(img);
            caps.probed = true;
        }
    }
    if caps.max_context == 0 {
        if let Some(mc) = eng.get("max_context").and_then(|x| x.as_u64()) {
            caps.max_context = mc;
        }
    }
    if caps.kvmem_budget == 0 {
        if let Some(kb) = eng.get("kvmem_budget").and_then(|x| x.as_u64()) {
            caps.kvmem_budget = kb;
        }
    }
    if !caps.kvmem_sparse_paging && caps.max_context > caps.kvmem_budget && caps.kvmem_budget > 0 {
        caps.kvmem_sparse_paging = true;
    }
    if caps.expert_cache_pct.is_none() {
        let experts = eng
            .get("experts")
            .and_then(|x| x.as_u64())
            .or_else(|| eng.get("vram").and_then(|vr| vr.get("experts")).and_then(|x| x.as_u64()));
        let expert_slots = eng
            .get("expert_slots")
            .and_then(|x| x.as_u64())
            .or_else(|| {
                eng.get("vram")
                    .and_then(|vr| vr.get("expert_slots"))
                    .and_then(|x| x.as_u64())
            });
        if let (Some(total), Some(slots)) = (experts, expert_slots) {
            if let Some(raw_pct) = slots.saturating_mul(100).checked_div(total) {
                let all_cached = eng
                    .get("all_cached")
                    .and_then(|x| x.as_bool().or_else(|| x.as_u64().map(|n| n >= 1)))
                    .or_else(|| {
                        eng.get("vram")
                            .and_then(|vr| vr.get("all_cached"))
                            .and_then(|x| x.as_bool().or_else(|| x.as_u64().map(|n| n >= 1)))
                    })
                    .unwrap_or(false);
                caps.expert_cache_pct = Some(raw_pct.min(100) as u8);
                caps.tight_vram_moe = !all_cached && slots.saturating_mul(3) < total;
                caps.probed = true;
            }
        }
    }
}

pub fn strip_json_fence(raw: &str) -> &str {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest);
        if let Some(inner) = rest.trim().strip_suffix("```") {
            return inner.trim();
        }
    }
    t
}

fn format_duration(d: Duration) -> String {
    if d >= Duration::from_secs(1) && d.subsec_millis() == 0 {
        format!("{}s", d.as_secs())
    } else if d >= Duration::from_secs(1) {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        format!("{}ms", d.as_millis())
    }
}

/// Format an error together with its full `std::error::Error::source` chain for
/// diagnostic reporting, omitting empty entries and consecutive duplicates.
pub fn format_error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = Vec::new();
    let first = err.to_string();
    if !first.is_empty() {
        parts.push(first);
    }
    let mut cur = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if !s.is_empty() && parts.last().map(|p| p.as_str()) != Some(s.as_str()) {
            parts.push(s);
        }
        cur = src.source();
    }
    parts.join(": ")
}



#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    async fn spawn_http_mock(body: String, content_type: &'static str) -> (String, oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let end = pos + 4;
                        header_end = Some(end);
                        let headers = String::from_utf8_lossy(&request[..pos]);
                        content_length = headers
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("Content-Length:")
                                    .or_else(|| line.strip_prefix("content-length:"))
                                    .and_then(|v| v.trim().parse().ok())
                            })
                            .unwrap_or(0);
                    }
                }
                if let Some(end) = header_end {
                    if request.len() >= end + content_length {
                        break;
                    }
                }
            }
            let raw = String::from_utf8_lossy(&request).into_owned();
            let _ = tx.send(raw);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                content_type,
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        (format!("http://{}", addr), rx)
    }

    fn request_body(raw: &str) -> Value {
        let body = raw.split_once("\r\n\r\n").map(|(_, body)| body).unwrap_or("");
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn strips_markdown_json_fences() {
        assert_eq!(
            strip_json_fence("```json\n{\"op\":\"cancel\"}\n```"),
            "{\"op\":\"cancel\"}"
        );
        assert_eq!(
            strip_json_fence("  {\"op\":\"keys\"} "),
            "{\"op\":\"keys\"}"
        );
    }

    #[test]
    fn seed_constants_meet_kvmem_backtrack_threshold() {
        assert!(AGENT_SEED_USER.len() >= 12);
        assert!(FAST_SEED_USER.len() >= 12);
        assert!(COMPACT_SEED_USER.len() >= 12);
    }

    #[test]
    fn priority_serializes_as_lowercase_protocol_strings() {
        assert_eq!(KvPriority::Interrupt.as_str(), "interrupt");
        assert_eq!(KvPriority::Interactive.as_str(), "interactive");
        assert_eq!(KvPriority::Background.as_str(), "background");
    }

    #[test]
    fn vision_supported_defaults_true_unless_explicitly_disabled() {
        let unknown = ServerCapabilities::default();
        assert!(unknown.vision_supported());
        let disabled = ServerCapabilities {
            vision_available: Some(false),
            ..Default::default()
        };
        assert!(!disabled.vision_supported());
        let enabled = ServerCapabilities {
            vision_available: Some(true),
            ..Default::default()
        };
        assert!(enabled.vision_supported());
    }

    #[test]
    fn parses_metrics_duplex_fallback_capabilities() {
        let metrics = json!({
            "engine": {
                "images": true,
                "duplex_protocol": 1,
                "vision_preencode": 1,
                "max_context": 65536,
                "kvmem_budget": 28672
            }
        });
        let mut caps = ServerCapabilities::default();
        apply_metrics_capabilities(&metrics, &mut caps);
        assert_eq!(caps.effective_max_context(), 65536);
        assert_eq!(caps.kvmem_budget, 28672);
        assert!(caps.kvmem_sparse_paging);
        assert!(caps.has_codesign());
        assert_eq!(caps.codesign_version, 1);
        assert!(caps.priority_preempt);
        assert!(caps.prefill_only);
        assert!(caps.pin_registry);
        assert!(caps.vision_preencode);
        assert_eq!(caps.vision_available, Some(true));
        assert_eq!(caps.expert_cache_pct, None);
        assert!(!caps.tight_vram_moe);

        // Tight 8 GB MoE VRAM profile (1454 / 10496 = 13% resident -> tight_vram_moe = true)
        let metrics_8gb = json!({
            "engine": {
                "experts": 10496,
                "expert_slots": 1454,
                "all_cached": 0
            }
        });
        let mut caps_8gb = ServerCapabilities::default();
        apply_metrics_capabilities(&metrics_8gb, &mut caps_8gb);
        assert_eq!(caps_8gb.expert_cache_pct, Some(13));
        assert!(caps_8gb.tight_vram_moe);

        // Generous 16 GB MoE VRAM profile (8206 / 10496 = 78% resident -> tight_vram_moe = false)
        let metrics_16gb = json!({
            "engine": {
                "experts": 10496,
                "expert_slots": 8206,
                "all_cached": 0
            }
        });
        let mut caps_16gb = ServerCapabilities::default();
        apply_metrics_capabilities(&metrics_16gb, &mut caps_16gb);
        assert_eq!(caps_16gb.expert_cache_pct, Some(78));
        assert!(!caps_16gb.tight_vram_moe);
    }

    #[test]
    fn extracts_sse_engine_error_payloads() {
        assert_eq!(
            extract_error_message(&json!({"error": {"message": "mandatory blocks mismatch"}})),
            Some("mandatory blocks mismatch".into())
        );
        assert_eq!(
            extract_error_message(&json!({"error": "engine failed"})),
            Some("engine failed".into())
        );
        assert_eq!(
            extract_error_message(&json!({"choices": [{"delta": {"content": "ok"}}]})),
            None
        );
    }

    #[tokio::test]
    async fn kvmem_client_reconfigure_updates_url_and_bearer_auth() {
        let client = KvMemClient::new("http://127.0.0.1:18200/", true, false);
        assert_eq!(client.base_url(), "http://127.0.0.1:18200");
        assert!(!client.has_api_key());
        assert_eq!(client.auth_header(), "Bearer local");

        let client = client.with_api_key(Some("tok-initial".into()));
        assert!(client.has_api_key());
        assert_eq!(client.auth_header(), "Bearer tok-initial");

        client
            .reconfigure("https://api.example.com/v1/", Some("tok-updated".into()))
            .await;
        assert_eq!(client.base_url(), "https://api.example.com/v1");
        assert_eq!(client.auth_header(), "Bearer tok-updated");

        client
            .reconfigure("http://127.0.0.1:18200", None)
            .await;
        assert!(!client.has_api_key());
        assert_eq!(client.auth_header(), "Bearer local");
    }

    #[tokio::test]
    async fn enrich_codesign_sets_priority_without_clobbering_pinned_anchors() {
        let client = KvMemClient::new("http://127.0.0.1:18200", true, false);
        {
            let mut st = client.state.lock().await;
            st.caps.codesign_version = 1;
            st.caps.pin_registry = true;
        }
        let mut payload = json!({
            "prompt_cache_key": LANE_AGENT,
            "messages": [{"role": "user", "content": "hi"}]
        });
        client.enrich_codesign_fields(&mut payload).await;
        assert_eq!(payload["kv_priority"], "interactive");
        assert!(
            payload.get("kv_pin").is_none(),
            "interactive turns must not inject kv_pin=true and overwrite pinned anchors"
        );
    }

    async fn spawn_mock_kv_router<F>(
        handler: F,
    ) -> (
        String,
        Arc<std::sync::Mutex<Vec<(String, Value)>>>,
        tokio::task::JoinHandle<()>,
    )
    where
        F: Fn(&str, &Value, usize) -> (u16, Value) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls: Arc<std::sync::Mutex<Vec<(String, Value)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let calls_bg = calls.clone();
        let handle = tokio::spawn(async move {
            let mut chat_idx = 0usize;
            while let Ok((mut sock, _)) = listener.accept().await {
                let (head, body_bytes) = read_http_request(&mut sock).await;
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let body_json: Value = if body_bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body_bytes).unwrap_or(Value::Null)
                };
                let idx = if path == "/v1/chat/completions" {
                    let cur = chat_idx;
                    chat_idx += 1;
                    cur
                } else {
                    0
                };
                calls_bg.lock().unwrap().push((path.clone(), body_json.clone()));
                let (status, resp_json) = handler(&path, &body_json, idx);
                let resp_body = resp_json.to_string();
                let status_text = if status == 200 { "OK" } else { "Not Found" };
                let resp = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    status_text,
                    resp_body.len(),
                    resp_body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        (format!("http://{}", addr), calls, handle)
    }

    #[tokio::test]
    async fn lane_key_maps_agent_anchor_separately_from_interactive_agent() {
        let client = KvMemClient::new("http://127.0.0.1:18200", true, false);
        assert_eq!(LANE_AGENT, "dive-agent");
        assert_eq!(LANE_AGENT_ANCHOR, "dive-agent-anchor");
        assert_eq!(
            client.lane_key("agent-anchor").await.as_deref(),
            Some(LANE_AGENT_ANCHOR)
        );
        assert_eq!(client.lane_key("agent").await.as_deref(), Some(LANE_AGENT));

        // Even when steering without co-design, static agent-anchor never redirects to steer.
        client.set_steering(true).await;
        assert_eq!(
            client.lane_key("agent-anchor").await.as_deref(),
            Some(LANE_AGENT_ANCHOR)
        );
        assert_eq!(client.lane_key("agent").await.as_deref(), Some(LANE_STEER));
    }

    #[tokio::test]
    async fn warm_lane_agent_uses_readonly_anchor_pin_and_interactive_turns_omit_pin() {
        let (url, calls, server) = spawn_mock_kv_router(|path, _body, _idx| match path {
            "/v1/kv/capabilities" => (
                200,
                json!({
                    "codesign_version": 1,
                    "kv_pin_native": true,
                    "features": ["priority_preempt", "prefill_only", "pin_registry", "native_kv_pin"]
                }),
            ),
            "/health" => (200, json!({"status": "ok", "images": true})),
            "/v1/chat/completions" => (
                200,
                json!({
                    "choices": [{"message": {"role": "assistant", "content": "Ready."}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 9600, "completion_tokens": 2}
                }),
            ),
            _ => (404, json!({})),
        })
        .await;

        let client = KvMemClient::new(url, true, false);
        let sys = "You are the desktop agent.";
        let tools = json!([{
            "type": "function",
            "function": {"name": "inspect_window", "parameters": {"type": "object"}}
        }]);
        let warmed = client
            .warm_lane(
                "agent",
                "qwen4",
                sys,
                AGENT_SEED_USER,
                false,
                Some(tools.clone()),
                16,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(warmed);
        server.abort();

        let logged = calls.lock().unwrap().clone();
        let warm_req = logged
            .iter()
            .find(|(p, _)| p == "/v1/chat/completions")
            .map(|(_, b)| b)
            .expect("expected warm_lane chat completion request");
        assert_eq!(warm_req["prompt_cache_key"], LANE_AGENT_ANCHOR);
        assert_eq!(warm_req["kv_pin"], json!(true));
        assert_eq!(warm_req["kv_reason"], "static_agent_anchor");
        assert_eq!(warm_req["tools"], tools);
        assert_eq!(
            warm_req["messages"],
            json!([
                {"role": "system", "content": sys},
                {"role": "user", "content": AGENT_SEED_USER}
            ])
        );

        // anchored_messages prepends the exact [System, AGENT_SEED_USER, seed_assistant] prefix
        // both for live turns and immediately after history reset().
        let anchored = client
            .anchored_messages("agent", sys, vec![json!({"role": "user", "content": "open browser"})])
            .await;
        assert_eq!(
            anchored,
            vec![
                json!({"role": "system", "content": sys}),
                json!({"role": "user", "content": AGENT_SEED_USER}),
                json!({"role": "assistant", "content": "Ready."}),
                json!({"role": "user", "content": "open browser"}),
            ]
        );
        let anchored_after_reset = client.anchored_messages("agent", sys, Vec::new()).await;
        assert_eq!(anchored_after_reset.len(), 3);
        assert_eq!(anchored_after_reset[2]["content"], "Ready.");

        // Interactive agent turn uses LANE_AGENT ("dive-agent") WITHOUT kv_pin.
        let interactive_key = client.lane_key("agent").await.unwrap();
        assert_eq!(interactive_key, LANE_AGENT);
        let interactive_payload = json!({
            "model": "qwen4",
            "tools": tools,
            "prompt_cache_key": interactive_key,
            "messages": anchored
        });
        let (_, body_bytes) = client
            .prepare_stream_request(LlmApiMode::OpenAiCompatible, &interactive_payload)
            .await
            .unwrap();
        let prepared: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(prepared["prompt_cache_key"], LANE_AGENT);
        assert_eq!(prepared["kv_priority"], "interactive");
        assert!(
            prepared.get("kv_pin").is_none(),
            "interactive dive-agent turns must never set kv_pin"
        );
    }

    #[tokio::test]
    async fn warm_lane_tools_schema_change_invalidates_seed_and_rewarms_anchor() {
        let (url, calls, server) = spawn_mock_kv_router(|path, _body, idx| match path {
            "/v1/kv/capabilities" => (
                200,
                json!({
                    "codesign_version": 1,
                    "kv_pin_native": true,
                    "features": ["prefill_only", "native_kv_pin"]
                }),
            ),
            "/health" => (200, json!({"status": "ok", "images": true})),
            "/v1/chat/completions" => (
                200,
                json!({
                    "choices": [{
                        "message": {"role": "assistant", "content": format!("Ready-v{}", idx + 1)},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 9600, "completion_tokens": 2}
                }),
            ),
            _ => (404, json!({})),
        })
        .await;

        let client = KvMemClient::new(url, true, false);
        let sys = "Identical system prompt.";
        let tools_v1 = json!([{
            "type": "function",
            "function": {"name": "inspect_window", "description": "Inspect UIA", "parameters": {"type": "object"}}
        }]);
        // Same schema with reordered object keys must NOT spuriously invalidate.
        let tools_v1_reordered: Value = serde_json::from_str(
            r#"[{"function":{"parameters":{"type":"object"},"description":"Inspect UIA","name":"inspect_window"},"type":"function"}]"#,
        )
        .unwrap();
        let tools_v2 = json!([
            {
                "type": "function",
                "function": {"name": "inspect_window", "description": "Inspect UIA", "parameters": {"type": "object"}}
            },
            {
                "type": "function",
                "function": {"name": "delegate_worker", "description": "Delegate task", "parameters": {"type": "object"}}
            }
        ]);

        assert!(client
            .warm_agent_anchor("qwen4", sys, tools_v1, CancellationToken::new())
            .await
            .unwrap());
        assert!(client
            .warm_agent_anchor("qwen4", sys, tools_v1_reordered, CancellationToken::new())
            .await
            .unwrap());
        {
            let logged = calls.lock().unwrap();
            let chat_reqs: Vec<&Value> = logged
                .iter()
                .filter(|(p, _)| p == "/v1/chat/completions")
                .map(|(_, b)| b)
                .collect();
            assert_eq!(
                chat_reqs.len(),
                1,
                "identical (sys_prompt, tools) must hit cached LaneSeed"
            );
        }

        // Changing tools (while sys_prompt stays identical!) must invalidate and re-warm anchor.
        assert!(client
            .warm_agent_anchor("qwen4", sys, tools_v2.clone(), CancellationToken::new())
            .await
            .unwrap());
        server.abort();

        let logged = calls.lock().unwrap().clone();
        let chat_reqs: Vec<&Value> = logged
            .iter()
            .filter(|(p, _)| p == "/v1/chat/completions")
            .map(|(_, b)| b)
            .collect();
        assert_eq!(
            chat_reqs.len(),
            2,
            "tools schema change must trigger fresh dive-agent-anchor warmup"
        );
        assert_eq!(chat_reqs[1]["prompt_cache_key"], LANE_AGENT_ANCHOR);
        assert_eq!(chat_reqs[1]["kv_pin"], json!(true));
        assert_eq!(chat_reqs[1]["kv_reason"], "static_agent_anchor");
        assert_eq!(chat_reqs[1]["tools"], tools_v2);

        let anchored = client.anchored_messages("agent", sys, Vec::new()).await;
        assert_eq!(anchored[2]["content"], "Ready-v2");
    }

    #[tokio::test]
    async fn speculative_live_prefills_never_send_kv_pin() {
        let (url, calls, server) = spawn_mock_kv_router(|path, _body, _idx| match path {
            "/v1/kv/capabilities" => (
                200,
                json!({
                    "codesign_version": 1,
                    "kv_pin_native": true,
                    "features": ["priority_preempt", "prefill_only", "pin_registry", "native_kv_pin"]
                }),
            ),
            "/health" => (200, json!({"status": "ok", "images": true})),
            "/v1/chat/completions" => (
                200,
                json!({
                    "choices": [{"message": {"role": "assistant", "content": ""}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 1200, "completion_tokens": 0},
                    "kv_duplex": {"status": "prefilled", "prompt_tokens": 1200, "cached_tokens": 900, "prefill_ms": 25.0, "preempted": false}
                }),
            ),
            _ => (404, json!({})),
        })
        .await;

        let client = KvMemClient::new(url, true, false);
        let screen_res = client
            .prefill_screen_anchor("qwen4", "compact sys", "w1", "Browser", "screen ctx".into())
            .await
            .unwrap();
        assert_eq!(screen_res.status, "prefilled");

        let agent_res = client
            .prefill_agent_anchor(
                "qwen4",
                "agent sys",
                json!([]),
                "w1",
                "Browser",
                "agent ctx".into(),
            )
            .await
            .unwrap();
        assert_eq!(agent_res.status, "prefilled");
        server.abort();

        let logged = calls.lock().unwrap();
        let chat_reqs: Vec<&Value> = logged
            .iter()
            .filter(|(p, _)| p == "/v1/chat/completions")
            .map(|(_, b)| b)
            .collect();
        assert_eq!(chat_reqs.len(), 2);

        assert_eq!(chat_reqs[0]["prompt_cache_key"], LANE_COMPACT_LIVE);
        assert_eq!(chat_reqs[0]["prefill_only"], json!(true));
        assert!(
            chat_reqs[0].get("kv_pin").is_none(),
            "prefill_screen_anchor must not set kv_pin (transient per-utterance lane)"
        );

        assert_eq!(chat_reqs[1]["prompt_cache_key"], LANE_AGENT_LIVE);
        assert_eq!(chat_reqs[1]["prefill_only"], json!(true));
        assert!(
            chat_reqs[1].get("kv_pin").is_none(),
            "prefill_agent_anchor must not set kv_pin (transient per-utterance lane)"
        );
    }

    #[tokio::test]
    async fn server_capabilities_parses_kv_pin_native_top_level_and_feature() {
        // 1) Top-level `"kv_pin_native": true`
        let (url_top, _, srv_top) = spawn_mock_kv_router(|path, _, _| match path {
            "/v1/kv/capabilities" => (200, json!({"codesign_version": 1, "kv_pin_native": true})),
            _ => (404, json!({})),
        })
        .await;
        let caps_top = KvMemClient::new(url_top, true, false)
            .probe_capabilities()
            .await;
        srv_top.abort();
        assert!(caps_top.probed);
        assert!(caps_top.kv_pin_native);

        // 2) Feature list `"features": ["native_kv_pin"]`
        let (url_feat, _, srv_feat) = spawn_mock_kv_router(|path, _, _| match path {
            "/v1/kv/capabilities" => (
                200,
                json!({"codesign_version": 1, "features": ["prefill_only", "native_kv_pin"]}),
            ),
            _ => (404, json!({})),
        })
        .await;
        let caps_feat = KvMemClient::new(url_feat, true, false)
            .probe_capabilities()
            .await;
        srv_feat.abort();
        assert!(caps_feat.probed);
        assert!(caps_feat.prefill_only);
        assert!(caps_feat.kv_pin_native);

        // 3) Older server without native pin advertisement
        let (url_old, _, srv_old) = spawn_mock_kv_router(|path, _, _| match path {
            "/v1/kv/capabilities" => (
                200,
                json!({"codesign_version": 1, "features": ["prefill_only", "pin_registry"]}),
            ),
            _ => (404, json!({})),
        })
        .await;
        let caps_old = KvMemClient::new(url_old, true, false)
            .probe_capabilities()
            .await;
        srv_old.abort();
        assert!(caps_old.probed);
        assert!(caps_old.pin_registry);
        assert!(!caps_old.kv_pin_native);
    }

    #[tokio::test]
    async fn schedule_keepalive_skips_age_pings_when_kv_pin_native_and_honors_reseed() {
        let return_skipped_busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let busy_flag = return_skipped_busy.clone();
        let (url, calls, server) = spawn_mock_kv_router(move |path, body, _idx| match path {
            "/v1/kv/capabilities" => (
                200,
                json!({
                    "codesign_version": 1,
                    "kv_pin_native": true,
                    "features": ["priority_preempt", "prefill_only", "pin_registry", "native_kv_pin"]
                }),
            ),
            "/health" => (200, json!({"status": "ok", "images": true})),
            "/metrics" => (200, json!({"live": {"state": "idle", "queued": 0}})),
            "/v1/chat/completions" => {
                if body["prefill_only"].as_bool() == Some(true) {
                    let busy = busy_flag.load(std::sync::atomic::Ordering::SeqCst);
                    (
                        200,
                        json!({
                            "choices": [{"message": {"role": "assistant", "content": ""}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 9600, "completion_tokens": 0},
                            "kv_duplex": {
                                "status": if busy { "skipped_busy" } else { "prefilled" },
                                "prompt_tokens": 9600,
                                "cached_tokens": 0,
                                "prefill_ms": 40.0,
                                "preempted": false
                            }
                        }),
                    )
                } else {
                    (
                        200,
                        json!({
                            "choices": [{"message": {"role": "assistant", "content": "Ready."}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 9600, "completion_tokens": 2}
                        }),
                    )
                }
            }
            _ => (404, json!({})),
        })
        .await;

        let client = KvMemClient::new(url, true, true);
        let sys = "Agent system prompt.";
        let tools = json!([{
            "type": "function",
            "function": {"name": "click_point", "parameters": {"type": "object"}}
        }]);
        assert!(client
            .warm_agent_anchor("qwen4", sys, tools.clone(), CancellationToken::new())
            .await
            .unwrap());

        // Clear recorded setup requests, age the lane well past threshold (>= 5), and verify
        // schedule_keepalive sends ZERO pings/metrics checks when kv_pin_native == true.
        calls.lock().unwrap().clear();
        for _ in 0..8 {
            client.touch_lane("fast", true).await;
        }
        client.schedule_keepalive("qwen4".into(), 20);
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(
            calls.lock().unwrap().is_empty(),
            "kv_pin_native server must skip routine age keepalive pings completely"
        );

        // Now simulate an unexpected eviction (`cached_tokens == 0` on >=500 prompt tokens).
        client
            .observe_usage(
                "agent",
                &Usage {
                    prompt_tokens: 9600,
                    completion_tokens: 12,
                    cached_tokens: 0,
                },
            )
            .await;

        // First test skipped_busy: needs_reseed must remain pending for retry.
        return_skipped_busy.store(true, std::sync::atomic::Ordering::SeqCst);
        client.schedule_keepalive("qwen4".into(), 20);
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(
            client.state.lock().await.needs_reseed.contains("agent"),
            "skipped_busy prefill reseed must keep needs_reseed pending"
        );

        // Next idle window succeeds and re-anchors dive-agent-anchor with [System, seed_user, seed_assistant] + tools.
        calls.lock().unwrap().clear();
        return_skipped_busy.store(false, std::sync::atomic::Ordering::SeqCst);
        client.schedule_keepalive("qwen4".into(), 20);
        tokio::time::sleep(Duration::from_millis(160)).await;
        server.abort();

        let logged = calls.lock().unwrap().clone();
        let reseed_req = logged
            .iter()
            .find(|(p, _)| p == "/v1/chat/completions")
            .map(|(_, b)| b)
            .expect("explicit needs_reseed must still trigger re-anchor on kv_pin_native server");
        assert_eq!(reseed_req["prompt_cache_key"], LANE_AGENT_ANCHOR);
        assert_eq!(reseed_req["kv_pin"], json!(true));
        assert_eq!(reseed_req["kv_reason"], "static_agent_anchor");
        assert_eq!(reseed_req["prefill_only"], json!(true));
        assert_eq!(reseed_req["max_tokens"], json!(0));
        assert_eq!(reseed_req["kv_priority"], "background");
        assert_eq!(reseed_req["tools"], tools);
        assert_eq!(
            reseed_req["messages"],
            json!([
                {"role": "system", "content": sys},
                {"role": "user", "content": AGENT_SEED_USER},
                {"role": "assistant", "content": "Ready."}
            ])
        );
        assert!(
            !client.state.lock().await.needs_reseed.contains("agent"),
            "successful re-anchor must clear needs_reseed"
        );
    }

    #[tokio::test]
    async fn schedule_keepalive_preserves_legacy_age_ping_without_kv_pin_native() {
        let (url, calls, server) = spawn_mock_kv_router(|path, body, _idx| match path {
            "/v1/kv/capabilities" => (
                200,
                json!({
                    "codesign_version": 1,
                    "features": ["priority_preempt", "prefill_only", "pin_registry"]
                }),
            ),
            "/health" => (200, json!({"status": "ok", "images": true})),
            "/metrics" => (200, json!({"live": {"state": "idle", "queued": 0}})),
            "/v1/chat/completions" => {
                if body["prefill_only"].as_bool() == Some(true) {
                    (
                        200,
                        json!({
                            "choices": [{"message": {"role": "assistant", "content": ""}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 9620, "completion_tokens": 0, "prompt_tokens_details": {"cached_tokens": 9600}}
                        }),
                    )
                } else {
                    (
                        200,
                        json!({
                            "choices": [{"message": {"role": "assistant", "content": "Ready."}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 9600, "completion_tokens": 2}
                        }),
                    )
                }
            }
            _ => (404, json!({})),
        })
        .await;

        let client = KvMemClient::new(url, true, true);
        assert!(client
            .warm_agent_anchor("qwen4", "legacy sys", json!([]), CancellationToken::new())
            .await
            .unwrap());
        assert!(!client.capabilities().await.kv_pin_native);

        calls.lock().unwrap().clear();
        for _ in 0..6 {
            client.touch_lane("fast", true).await;
        }
        client.schedule_keepalive("qwen4".into(), 20);
        tokio::time::sleep(Duration::from_millis(160)).await;
        server.abort();

        let logged = calls.lock().unwrap();
        let ping_req = logged
            .iter()
            .find(|(p, _)| p == "/v1/chat/completions")
            .map(|(_, b)| b)
            .expect("older servers without kv_pin_native must retain legacy age keepalive ping");
        assert_eq!(ping_req["prompt_cache_key"], LANE_AGENT_ANCHOR);
        assert_eq!(ping_req["prefill_only"], json!(true));
        assert_eq!(ping_req["kv_priority"], "background");
        assert_eq!(ping_req["kv_pin"], json!(true));
    }

    #[tokio::test]
    async fn openai_responses_http_adapter_sends_native_request_and_parses_reply() {
        let response = json!({
            "status": "completed",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}],
            "usage": {"input_tokens": 5, "output_tokens": 2}
        })
        .to_string();
        let (url, request_rx) = spawn_http_mock(response, "application/json").await;
        let client = KvMemClient::new_with_api_mode(
            url,
            true,
            false,
            LlmApiMode::OpenAiResponses,
        )
        .with_api_key(Some("openai-test".into()));
        let result = client
            .complete_json_raw(
                &json!({
                    "model": "gpt-test",
                    "max_tokens": 32,
                    "messages": [{"role": "user", "content": "hello"}]
                }),
                Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let raw = request_rx.await.unwrap();
        assert!(raw.starts_with("POST /v1/responses HTTP/1.1"));
        assert!(raw
            .to_ascii_lowercase()
            .contains("authorization: bearer openai-test"));
        let body = request_body(&raw);
        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["max_output_tokens"], 32);
        assert_eq!(body["input"][0]["content"][0]["text"], "hello");
        assert_eq!(result.content, "ok");
        assert_eq!(result.usage.prompt_tokens, 5);
    }

    #[tokio::test]
    async fn anthropic_messages_http_adapter_sends_native_request_and_parses_reply() {
        let response = json!({
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 4, "output_tokens": 2}
        })
        .to_string();
        let (url, request_rx) = spawn_http_mock(response, "application/json").await;
        let client = KvMemClient::new_with_api_mode(
            url,
            true,
            false,
            LlmApiMode::AnthropicMessages,
        )
        .with_api_key(Some("anthropic-test".into()));
        let result = client
            .complete_json_raw(
                &json!({
                    "model": "claude-test",
                    "max_tokens": 32,
                    "messages": [
                        {"role": "system", "content": "Be concise."},
                        {"role": "user", "content": "hello"}
                    ]
                }),
                Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let raw = request_rx.await.unwrap();
        assert!(raw.starts_with("POST /v1/messages HTTP/1.1"));
        assert!(raw.contains("x-api-key: anthropic-test"));
        assert!(raw.contains("anthropic-version: 2023-06-01"));
        let body = request_body(&raw);
        assert_eq!(body["model"], "claude-test");
        assert_eq!(body["system"][0]["text"], "Be concise.");
        assert_eq!(body["system"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(body["messages"][0]["content"][0]["text"], "hello");
        assert_eq!(result.content, "ok");
        assert_eq!(result.usage.completion_tokens, 2);
    }

    #[tokio::test]
    async fn provider_stream_adapters_parse_openai_and_anthropic_sse() {
        let openai_sse = [
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hel\"}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"lo\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2},\"output\":[]}}\n\n",
        ]
        .concat();
        let (url, _) = spawn_http_mock(openai_sse, "text/event-stream").await;
        let openai = KvMemClient::new_with_api_mode(
            url,
            true,
            false,
            LlmApiMode::OpenAiResponses,
        );
        let openai_result = openai
            .complete_stream(
                &json!({"model":"gpt-test", "messages":[{"role":"user","content":"hi"}]}),
                Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(openai_result.content, "hello");
        assert_eq!(openai_result.usage.completion_tokens, 2);

        let anthropic_sse = [
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":4}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ]
        .concat();
        let (url, _) = spawn_http_mock(anthropic_sse, "text/event-stream").await;
        let anthropic = KvMemClient::new_with_api_mode(
            url,
            true,
            false,
            LlmApiMode::AnthropicMessages,
        );
        let anthropic_result = anthropic
            .complete_stream(
                &json!({"model":"claude-test", "messages":[{"role":"user","content":"hi"}]}),
                Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(anthropic_result.content, "hi");
        assert_eq!(anthropic_result.usage.prompt_tokens, 4);
        assert_eq!(anthropic_result.usage.completion_tokens, 1);
    }

    #[test]
    fn parses_public_api_mode_aliases() {
        assert_eq!(LlmApiMode::parse("responses"), LlmApiMode::OpenAiResponses);
        assert_eq!(LlmApiMode::parse("anthropic"), LlmApiMode::AnthropicMessages);
        assert_eq!(LlmApiMode::parse("openai_compatible"), LlmApiMode::OpenAiCompatible);
        assert!(!LlmApiMode::OpenAiResponses.supports_kvmem_extensions());
    }

    #[test]
    fn translates_chat_payloads_for_responses_and_anthropic() {
        let payload = json!({
            "model": "demo",
            "max_tokens": 128,
            "response_format": {"type": "json_object"},
            "tools": [{"type": "function", "function": {
                "name": "read_file", "description": "Read a file",
                "parameters": {"type": "object"}
            }}],
            "messages": [
                {"role": "system", "content": "Follow the schema."},
                {"role": "user", "content": [
                    {"type": "text", "text": "Read this"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                ]}
            ]
        });
        let responses = openai_responses::build_request(&payload, false);
        assert_eq!(responses["max_output_tokens"], 128);
        assert_eq!(responses["input"][1]["content"][1]["type"], "input_image");
        assert_eq!(responses["tools"][0]["name"], "read_file");

        let anthropic = anthropic::build_request(&payload, true);
        assert_eq!(anthropic["max_tokens"], 128);
        assert!(anthropic["system"][0]["text"].as_str().unwrap().contains("schema"));
        assert_eq!(anthropic["system"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(anthropic["messages"][0]["content"][1]["type"], "image");
        assert_eq!(anthropic["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(anthropic["tools"][0]["cache_control"], json!({"type": "ephemeral"}));
    }

    #[test]
    fn parses_responses_and_anthropic_tool_results() {
        let responses = openai_responses::parse_response(&json!({
            "status": "completed",
            "output": [
                {"type": "message", "content": [{"type": "output_text", "text": "hello"}]},
                {"type": "function_call", "call_id": "c1", "name": "read_file", "arguments": "{\"path\":\"a\"}"}
            ],
            "usage": {"input_tokens": 10, "output_tokens": 4,
                "input_tokens_details": {"cached_tokens": 2}}
        })).unwrap();
        assert_eq!(responses.content, "hello");
        assert_eq!(responses.tool_calls[0].name, "read_file");
        assert_eq!(responses.usage.cached_tokens, 2);

        let anthropic = anthropic::parse_response(&json!({
            "stop_reason": "tool_use",
            "content": [
                {"type": "text", "text": "working"},
                {"type": "tool_use", "id": "t1", "name": "read_file", "input": {"path": "a"}}
            ],
            "usage": {"input_tokens": 9, "output_tokens": 3, "cache_read_input_tokens": 1}
        })).unwrap();
        assert_eq!(anthropic.content, "working");
        assert_eq!(anthropic.tool_calls[0].id, "t1");
        assert_eq!(anthropic.usage.cached_tokens, 1);
    }

    #[tokio::test]
    async fn reconfigure_with_mode_switches_protocol_and_resets_cache_state() {
        let client = KvMemClient::new_with_api_mode(
            "http://127.0.0.1:18200",
            true,
            false,
            LlmApiMode::OpenAiCompatible,
        );
        assert_eq!(client.api_mode(), LlmApiMode::OpenAiCompatible);
        client
            .reconfigure_with_mode(
                "https://api.anthropic.com",
                Some("ant-key".into()),
                Some(LlmApiMode::AnthropicMessages),
            )
            .await;
        assert_eq!(client.api_mode(), LlmApiMode::AnthropicMessages);
        assert_eq!(client.base_url(), "https://api.anthropic.com");
        assert!(client.has_api_key());
        // Capabilities on remote Anthropic mode skip KVMem probes
        let caps = client.probe_capabilities().await;
        assert!(caps.probed);
        assert!(!caps.has_codesign());
    }

    async fn read_http_request(sock: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        let mut raw = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        while let Ok(n) = sock.read(&mut tmp).await {
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    for line in hdr.lines() {
                        if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
            if let Some(he) = header_end {
                if raw.len() >= he + content_len {
                    break;
                }
            }
        }
        let head_end = header_end.unwrap_or(raw.len());
        let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
        let body = raw[head_end..].to_vec();
        (head, body)
    }

    fn encode_http_chunk(data: &[u8]) -> Vec<u8> {
        let mut out = format!("{:x}\r\n", data.len()).into_bytes();
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
        out
    }

    #[test]
    fn stream_timeouts_scale_production_and_test_regimes() {
        let agent_small = StreamTimeouts::for_request(Duration::from_secs(60), 10 * 1024);
        assert_eq!(agent_small.idle_timeout, Duration::from_secs(60));
        assert_eq!(agent_small.first_byte_timeout, Duration::from_secs(240));
        assert_eq!(agent_small.total_timeout, Duration::from_secs(600));

        let agent_large_104k = StreamTimeouts::for_request(Duration::from_secs(60), 400 * 1024);
        assert_eq!(agent_large_104k.idle_timeout, Duration::from_secs(60));
        assert_eq!(
            agent_large_104k.first_byte_timeout,
            Duration::from_secs(300)
        );
        assert_eq!(agent_large_104k.total_timeout, Duration::from_secs(600));

        let fast_small = StreamTimeouts::for_request(Duration::from_secs(20), 4 * 1024);
        assert_eq!(fast_small.idle_timeout, Duration::from_secs(20));
        assert_eq!(fast_small.first_byte_timeout, Duration::from_secs(180));
        assert_eq!(fast_small.total_timeout, Duration::from_secs(600));

        // 50s idle at exact 64 KiB base threshold -> 4 * 50s = 200s (between 180s and 240s floor)
        let mid_idle = StreamTimeouts::for_request(Duration::from_secs(50), 64 * 1024);
        assert_eq!(mid_idle.idle_timeout, Duration::from_secs(50));
        assert_eq!(mid_idle.first_byte_timeout, Duration::from_secs(200));
        assert_eq!(mid_idle.total_timeout, Duration::from_secs(600));

        // 30s idle + 200 KiB payload -> 180s + (200 - 64) / 2 = 248s
        let summary_medium = StreamTimeouts::for_request(Duration::from_secs(30), 200 * 1024);
        assert_eq!(summary_medium.idle_timeout, Duration::from_secs(30));
        assert_eq!(summary_medium.first_byte_timeout, Duration::from_secs(248));
        assert_eq!(summary_medium.total_timeout, Duration::from_secs(600));

        let very_long_idle = StreamTimeouts::for_request(Duration::from_secs(120), 4 * 1024);
        assert_eq!(very_long_idle.idle_timeout, Duration::from_secs(120));
        assert_eq!(very_long_idle.first_byte_timeout, Duration::from_secs(240));
        assert_eq!(very_long_idle.total_timeout, Duration::from_secs(1200));

        // Very large idle (> 300s) still guarantees first_byte_timeout >= idle_timeout
        let huge_idle = StreamTimeouts::for_request(Duration::from_secs(350), 4 * 1024);
        assert_eq!(huge_idle.idle_timeout, Duration::from_secs(350));
        assert_eq!(huge_idle.first_byte_timeout, Duration::from_secs(350));
        assert_eq!(huge_idle.total_timeout, Duration::from_secs(3500));

        let unit_test = StreamTimeouts::for_request(Duration::from_millis(150), 256);
        assert_eq!(unit_test.idle_timeout, Duration::from_millis(150));
        assert_eq!(unit_test.first_byte_timeout, Duration::from_millis(600));
        assert_eq!(unit_test.total_timeout, Duration::from_millis(1500));

        let zero_idle = StreamTimeouts::for_request(Duration::ZERO, 0);
        assert_eq!(zero_idle.idle_timeout, Duration::from_millis(1));
        assert_eq!(zero_idle.first_byte_timeout, Duration::from_millis(4));
        assert_eq!(zero_idle.total_timeout, Duration::from_millis(10));
    }

    #[test]
    fn format_duration_formats_seconds_fractional_and_millis() {
        assert_eq!(format_duration(Duration::from_secs(180)), "180s");
        assert_eq!(format_duration(Duration::from_millis(1500)), "1.5s");
        assert_eq!(format_duration(Duration::from_millis(150)), "150ms");
    }

    #[test]
    fn format_error_chain_joins_nested_sources_and_deduplicates() {
        #[derive(Debug)]
        struct TestErr {
            msg: &'static str,
            source: Option<Box<dyn std::error::Error + Send + Sync + 'static>>,
        }
        impl std::fmt::Display for TestErr {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.msg)
            }
        }
        impl std::error::Error for TestErr {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.source
                    .as_deref()
                    .map(|e| e as &(dyn std::error::Error + 'static))
            }
        }

        let leaf = TestErr {
            msg: "connection reset by peer",
            source: None,
        };
        assert_eq!(format_error_chain(&leaf), "connection reset by peer");

        let nested = TestErr {
            msg: "error decoding response body",
            source: Some(Box::new(TestErr {
                msg: "hyper body error",
                source: Some(Box::new(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during chunk size line",
                ))),
            })),
        };
        assert_eq!(
            format_error_chain(&nested),
            "error decoding response body: hyper body error: unexpected EOF during chunk size line"
        );

        let dedup_and_empty = TestErr {
            msg: "outer",
            source: Some(Box::new(TestErr {
                msg: "outer",
                source: Some(Box::new(TestErr {
                    msg: "",
                    source: Some(Box::new(TestErr {
                        msg: "root cause",
                        source: None,
                    })),
                })),
            })),
        };
        assert_eq!(format_error_chain(&dedup_and_empty), "outer: root cause");
    }

    #[tokio::test]
    async fn stream_long_keepalives_and_chunks_exceeding_idle_timeout_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let hdr = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n\r\n"
            );
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();

            // Simulate long cold prefill emitting PolyStrata-style `: keep-alive\n\n`
            // heartbeats spaced 65ms apart across >2x the 150ms idle_timeout.
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_millis(65)).await;
                sock.write_all(&encode_http_chunk(b": keep-alive\n\n"))
                    .await
                    .unwrap();
                sock.flush().await.unwrap();
            }

            // Stream multi-byte UTF-8 content split across two TCP chunks + tool call deltas.
            let cjk_frame = format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"content": "你好"}}]})
            );
            let split_at = cjk_frame.find('好').unwrap() + 1; // split inside a 3-byte UTF-8 char
            tokio::time::sleep(Duration::from_millis(65)).await;
            sock.write_all(&encode_http_chunk(&cjk_frame.as_bytes()[..split_at]))
                .await
                .unwrap();
            sock.flush().await.unwrap();

            tokio::time::sleep(Duration::from_millis(65)).await;
            sock.write_all(&encode_http_chunk(&cjk_frame.as_bytes()[split_at..]))
                .await
                .unwrap();
            sock.flush().await.unwrap();

            let tc_frames = [
                format!(
                    "data: {}\n\n",
                    json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "act_control", "arguments": "{\"key\":"}}]}}]})
                ),
                format!(
                    "data: {}\n\n",
                    json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"btn_ok\"}"}}]}, "finish_reason": "tool_calls"}]})
                ),
                format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({"choices": [], "usage": {"prompt_tokens": 104450, "completion_tokens": 18, "prompt_tokens_details": {"cached_tokens": 0}}})
                ),
            ];
            for frame in tc_frames {
                tokio::time::sleep(Duration::from_millis(65)).await;
                sock.write_all(&encode_http_chunk(frame.as_bytes()))
                    .await
                    .unwrap();
                sock.flush().await.unwrap();
            }
            sock.write_all(b"0\r\n\r\n").await.unwrap();
            sock.flush().await.unwrap();
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        let payload = json!({
            "model": "qwen4",
            "messages": [{"role": "user", "content": "long prefill test"}]
        });
        // Total stream lasts ~650ms (>4x the 150ms idle timeout), yet succeeds because
        // every keepalive comment and data chunk resets the per-chunk idle timer.
        let res = client
            .complete_stream_with_progress(
                &payload,
                Duration::from_millis(150),
                CancellationToken::new(),
                |_| {},
            )
            .await
            .expect("long keepalive stream must not hit hard total timeout");

        assert_eq!(res.content, "你好");
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].id, "call_1");
        assert_eq!(res.tool_calls[0].name, "act_control");
        assert_eq!(res.tool_calls[0].arguments, "{\"key\":\"btn_ok\"}");
        assert_eq!(res.usage.prompt_tokens, 104450);
        assert_eq!(res.usage.completion_tokens, 18);
        assert_eq!(res.finish_reason.as_deref(), Some("tool_calls"));
        assert!(
            res.elapsed_ms >= 500,
            "expected stream to exceed 3x idle_timeout (elapsed={}ms)",
            res.elapsed_ms
        );
    }

    #[tokio::test]
    async fn stream_slow_first_byte_prefill_wait_exceeding_idle_timeout_succeeds() {
        // Variant A: silent before HTTP response headers for 2x idle_timeout.
        // Variant B: immediate HTTP headers, then silent before first SSE body byte for 2x idle_timeout.
        for delay_before_headers in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut sock).await;
                let hdr = concat!(
                    "HTTP/1.1 200 OK\r\n",
                    "Content-Type: text/event-stream\r\n",
                    "Transfer-Encoding: chunked\r\n",
                    "Connection: close\r\n\r\n"
                );
                if delay_before_headers {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    sock.write_all(hdr.as_bytes()).await.unwrap();
                    sock.flush().await.unwrap();
                } else {
                    sock.write_all(hdr.as_bytes()).await.unwrap();
                    sock.flush().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                let frame = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({
                        "choices": [{"delta": {"content": "ready"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 50000, "completion_tokens": 1}
                    })
                );
                sock.write_all(&encode_http_chunk(frame.as_bytes()))
                    .await
                    .unwrap();
                sock.write_all(b"0\r\n\r\n").await.unwrap();
                sock.flush().await.unwrap();
            });

            let client = KvMemClient::new(format!("http://{}", addr), true, false);
            let payload = json!({
                "model": "qwen4",
                "messages": [{"role": "user", "content": "cold prefill"}]
            });
            // idle_timeout = 150ms -> first_byte_timeout = 600ms, so 300ms wait succeeds.
            let res = client
                .complete_stream(&payload, Duration::from_millis(150), CancellationToken::new())
                .await
                .unwrap_or_else(|e| {
                    panic!(
                        "slow first-byte wait (delay_before_headers={}) should succeed: {:#}",
                        delay_before_headers, e
                    )
                });
            assert_eq!(res.content, "ready");
            assert!(res.elapsed_ms >= 250);
        }
    }

    #[tokio::test]
    async fn stream_genuinely_stalled_fails_promptly_with_idle_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let hdr = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n\r\n"
            );
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(&encode_http_chunk(b": keep-alive\n\n"))
                .await
                .unwrap();
            sock.flush().await.unwrap();
            // Hold connection open silently past idle_timeout.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        let payload = json!({
            "model": "qwen4",
            "messages": [{"role": "user", "content": "stall test"}]
        });
        let started = Instant::now();
        let err = client
            .complete_stream(&payload, Duration::from_millis(150), CancellationToken::new())
            .await
            .expect_err("stalled stream must fail with SSE idle timeout");
        let elapsed = started.elapsed();
        server.abort();

        let msg = err.to_string();
        assert!(
            msg.contains("SSE idle timeout"),
            "expected SSE idle timeout error, got: {}",
            msg
        );
        assert!(
            elapsed < Duration::from_millis(1000),
            "idle timeout should fire promptly, took {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn stream_silent_past_first_byte_timeout_reports_prefill_timeout() {
        for send_headers_first in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut sock).await;
                if send_headers_first {
                    let hdr = concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "Content-Type: text/event-stream\r\n",
                        "Transfer-Encoding: chunked\r\n",
                        "Connection: close\r\n\r\n"
                    );
                    sock.write_all(hdr.as_bytes()).await.unwrap();
                    sock.flush().await.unwrap();
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            });

            let client = KvMemClient::new(format!("http://{}", addr), true, false);
            let payload = json!({
                "model": "qwen4",
                "messages": [{"role": "user", "content": "prefill hang"}]
            });
            let timeouts = StreamTimeouts {
                first_byte_timeout: Duration::from_millis(180),
                idle_timeout: Duration::from_millis(80),
                total_timeout: Duration::from_secs(2),
            };
            let err = client
                .complete_stream_with_timeouts(
                    &payload,
                    timeouts,
                    CancellationToken::new(),
                    |_| {},
                )
                .await
                .expect_err("silent prefill past first_byte_timeout must fail");
            server.abort();

            let msg = err.to_string();
            assert!(
                msg.contains("prefill/first-byte timeout"),
                "expected prefill/first-byte timeout (send_headers_first={}), got: {}",
                send_headers_first,
                msg
            );
        }
    }

    #[tokio::test]
    async fn stream_runaway_keepalives_fails_with_total_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let hdr = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n\r\n"
            );
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            loop {
                tokio::time::sleep(Duration::from_millis(40)).await;
                if sock
                    .write_all(&encode_http_chunk(b": keep-alive\n\n"))
                    .await
                    .is_err()
                {
                    break;
                }
                let _ = sock.flush().await;
            }
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        let payload = json!({
            "model": "qwen4",
            "messages": [{"role": "user", "content": "infinite keepalive"}]
        });
        let timeouts = StreamTimeouts {
            first_byte_timeout: Duration::from_millis(200),
            idle_timeout: Duration::from_millis(150),
            total_timeout: Duration::from_millis(320),
        };
        let err = client
            .complete_stream_with_timeouts(&payload, timeouts, CancellationToken::new(), |_| {})
            .await
            .expect_err("infinite keepalives must hit total_timeout safety cap");
        server.abort();

        let msg = err.to_string();
        assert!(
            msg.contains("SSE total timeout"),
            "expected SSE total timeout error, got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn stream_upstream_premature_disconnect_reports_clear_error() {
        // Case 1: chunked transfer abruptly drops socket without terminating `0\r\n\r\n`.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let hdr = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n\r\n"
            );
            let partial = format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"content": "half"}}]})
            );
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(&encode_http_chunk(partial.as_bytes()))
                .await
                .unwrap();
            sock.flush().await.unwrap();
            // Drop socket abruptly without sending terminating `0\r\n\r\n`.
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        let payload = json!({
            "model": "qwen4",
            "messages": [{"role": "user", "content": "disconnect test"}]
        });
        let err = client
            .complete_stream(&payload, Duration::from_secs(2), CancellationToken::new())
            .await
            .expect_err("premature chunked EOF must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("upstream disconnect/read error"),
            "expected upstream disconnect/read error, got: {}",
            msg
        );
        assert!(
            err.downcast_ref::<reqwest::Error>().is_some(),
            "underlying reqwest::Error should remain preserved in error chain"
        );

        // Case 2: non-chunked stream sends only a keepalive and closes without `[DONE]`.
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener2.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let resp = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Connection: close\r\n\r\n",
                ": keep-alive\n\n"
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });

        let client2 = KvMemClient::new(format!("http://{}", addr2), true, false);
        let err2 = client2
            .complete_stream(&payload, Duration::from_secs(2), CancellationToken::new())
            .await
            .expect_err("clean close without [DONE] or output must fail");
        let msg2 = err2.to_string();
        assert!(
            msg2.contains("Truncated SSE stream"),
            "expected Truncated SSE stream error, got: {}",
            msg2
        );
    }

    #[tokio::test]
    async fn stream_cancellation_during_wait_returns_inference_cancelled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let hdr = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n\r\n"
            );
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        let payload = json!({
            "model": "qwen4",
            "messages": [{"role": "user", "content": "cancel test"}]
        });
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            cancel_bg.cancel();
        });

        let started = Instant::now();
        let err = client
            .complete_stream(&payload, Duration::from_secs(5), cancel)
            .await
            .expect_err("cancelled stream must return error");
        let elapsed = started.elapsed();
        server.abort();

        assert_eq!(err.to_string(), "Inference cancelled");
        assert!(
            elapsed < Duration::from_millis(1000),
            "cancellation should abort promptly, took {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn stream_non_2xx_error_includes_body_snippet() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let body = r#"{"error":{"message":"vision encoder unavailable"}}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        let err = client
            .complete_stream(
                &json!({"model": "qwen4", "messages": [{"role": "user", "content": "hi"}]}),
                Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await
            .expect_err("HTTP 400 must fail");
        let msg = err.to_string();
        assert!(msg.contains("400"), "must preserve HTTP status: {}", msg);
        assert!(
            msg.contains("vision encoder unavailable"),
            "must include body snippet: {}",
            msg
        );
    }

    #[tokio::test]
    async fn provider_streams_honor_staged_timeouts_keepalives_and_split_utf8() {
        // 1) OpenAI Responses stream: keep-alive comments reset idle timeout + split CJK UTF-8
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let hdr = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n\r\n"
            );
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();

            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(60)).await;
                sock.write_all(&encode_http_chunk(b": keep-alive\n\n"))
                    .await
                    .unwrap();
                sock.flush().await.unwrap();
            }

            let delta_frame = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"你好\"}\n\n";
            let split_at = delta_frame.find('好').unwrap() + 1;
            tokio::time::sleep(Duration::from_millis(60)).await;
            sock.write_all(&encode_http_chunk(&delta_frame.as_bytes()[..split_at]))
                .await
                .unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
            sock.write_all(&encode_http_chunk(&delta_frame.as_bytes()[split_at..]))
                .await
                .unwrap();
            sock.flush().await.unwrap();

            let done_frame = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":6,\"output_tokens\":2},\"output\":[]}}\n\n";
            tokio::time::sleep(Duration::from_millis(60)).await;
            sock.write_all(&encode_http_chunk(done_frame.as_bytes()))
                .await
                .unwrap();
            sock.write_all(b"0\r\n\r\n").await.unwrap();
            sock.flush().await.unwrap();
        });

        let openai = KvMemClient::new_with_api_mode(
            format!("http://{}", addr),
            true,
            false,
            LlmApiMode::OpenAiResponses,
        );
        let res = openai
            .complete_stream(
                &json!({"model": "gpt-test", "messages": [{"role": "user", "content": "hi"}]}),
                Duration::from_millis(150),
                CancellationToken::new(),
            )
            .await
            .expect("OpenAI Responses keep-alive stream should succeed");
        assert_eq!(res.content, "你好");
        assert_eq!(res.usage.prompt_tokens, 6);

        // 2) Anthropic Messages stream: ping events reset idle timeout + runaway total timeout enforcement
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let server2 = tokio::spawn(async move {
            let (mut sock, _) = listener2.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let hdr = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n\r\n"
            );
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            loop {
                tokio::time::sleep(Duration::from_millis(40)).await;
                if sock
                    .write_all(&encode_http_chunk(
                        b"event: ping\ndata: {\"type\":\"ping\"}\n\n",
                    ))
                    .await
                    .is_err()
                {
                    break;
                }
                let _ = sock.flush().await;
            }
        });

        let anthropic = KvMemClient::new_with_api_mode(
            format!("http://{}", addr2),
            true,
            false,
            LlmApiMode::AnthropicMessages,
        );
        let timeouts = StreamTimeouts {
            first_byte_timeout: Duration::from_millis(200),
            idle_timeout: Duration::from_millis(150),
            total_timeout: Duration::from_millis(320),
        };
        let err = anthropic
            .complete_stream_with_timeouts(
                &json!({"model": "claude-test", "messages": [{"role": "user", "content": "hi"}]}),
                timeouts,
                CancellationToken::new(),
                |_| {},
            )
            .await
            .expect_err("Anthropic runaway pings must hit total_timeout");
        server2.abort();
        assert!(
            err.to_string().contains("SSE total timeout"),
            "expected SSE total timeout on Anthropic stream, got: {}",
            err
        );

        // 3) Provider stream stalled after first heartbeat fails promptly with SSE idle timeout
        let listener3 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr3 = listener3.local_addr().unwrap();
        let server3 = tokio::spawn(async move {
            let (mut sock, _) = listener3.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let hdr = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n\r\n"
            );
            sock.write_all(hdr.as_bytes()).await.unwrap();
            sock.write_all(&encode_http_chunk(
                b"event: ping\ndata: {\"type\":\"ping\"}\n\n",
            ))
            .await
            .unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let anthropic_stall = KvMemClient::new_with_api_mode(
            format!("http://{}", addr3),
            true,
            false,
            LlmApiMode::AnthropicMessages,
        );
        let err3 = anthropic_stall
            .complete_stream(
                &json!({"model": "claude-test", "messages": [{"role": "user", "content": "hi"}]}),
                Duration::from_millis(150),
                CancellationToken::new(),
            )
            .await
            .expect_err("stalled Anthropic stream must hit idle timeout");
        server3.abort();
        assert!(
            err3.to_string().contains("LLM SSE idle timeout"),
            "expected LLM SSE idle timeout, got: {}",
            err3
        );
    }

    #[tokio::test]
    async fn stream_upstream_drop_before_headers_reports_full_error_chain() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            // Close immediately without sending any HTTP status line/headers.
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        let err = client
            .complete_stream(
                &json!({"model": "qwen4", "messages": [{"role": "user", "content": "drop"}]}),
                Duration::from_secs(2),
                CancellationToken::new(),
            )
            .await
            .expect_err("upstream close before headers must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("KVMem stream upstream HTTP error"),
            "expected upstream HTTP error context, got: {}",
            msg
        );
        let inner = err
            .downcast_ref::<reqwest::Error>()
            .expect("underlying reqwest::Error must be preserved");
        let chain = format_error_chain(inner);
        assert!(
            msg.contains(&chain),
            "formatted error message should include full error chain ({:?}), got: {}",
            chain,
            msg
        );
    }

    #[tokio::test]
    async fn alternating_agent_lanes_resolve_and_preserve_legacy_lane() {
        assert_eq!(LANE_AGENT, "dive-agent");
        assert_eq!(LANE_AGENT_A, "dive-agent-a");
        assert_eq!(LANE_AGENT_B, "dive-agent-b");

        let client = KvMemClient::new("http://127.0.0.1:18200", true, false);
        assert_eq!(client.lane_key("agent").await.as_deref(), Some("dive-agent"));
        assert_eq!(
            client.lane_key("agent-a").await.as_deref(),
            Some("dive-agent-a")
        );
        assert_eq!(
            client.lane_key("agent-b").await.as_deref(),
            Some("dive-agent-b")
        );

        // Without codesign, steering maps interactive agent slots onto LANE_STEER.
        client.set_steering(true).await;
        assert_eq!(
            client.lane_key("agent-a").await.as_deref(),
            Some(LANE_STEER)
        );
        assert_eq!(
            client.lane_key("agent-b").await.as_deref(),
            Some(LANE_STEER)
        );

        // With codesign enabled, steering preserves the active alternating lane.
        client.state.lock().await.caps.codesign_version = 2;
        assert_eq!(
            client.lane_key("agent-a").await.as_deref(),
            Some("dive-agent-a")
        );
        assert_eq!(
            client.lane_key("agent-b").await.as_deref(),
            Some("dive-agent-b")
        );
    }

    #[tokio::test]
    async fn prefill_compacted_agent_lane_wire_contract_statuses_and_cancel() {
        use std::sync::{Arc, Mutex as StdMutex};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(StdMutex::new(Vec::<(String, Value)>::new()));
        let rec_srv = recorded.clone();
        let replies = Arc::new(StdMutex::new(std::collections::VecDeque::from(vec![
            (0u64, json!({"kv_duplex": {"status": "prefilled", "prompt_tokens": 1200, "cached_tokens": 900, "prefill_ms": 18.4, "preempted": false}})),
            (0u64, json!({"kv_duplex": {"status": "ok", "prompt_tokens": 1100, "cached_tokens": 880, "prefill_ms": 12.0, "preempted": false}})),
            (0u64, json!({"kv_duplex": {"status": "skipped_busy", "prompt_tokens": 1100, "cached_tokens": 0, "prefill_ms": 0.5, "preempted": false}})),
            (0u64, json!({"kv_duplex": {"status": "preempted", "prompt_tokens": 1100, "cached_tokens": 0, "prefill_ms": 4.2, "preempted": true}})),
            (1500u64, json!({"kv_duplex": {"status": "prefilled", "prompt_tokens": 1100, "cached_tokens": 880, "prefill_ms": 1500.0, "preempted": false}})),
        ])));
        let replies_srv = replies.clone();
        let slow_started = Arc::new(tokio::sync::Notify::new());
        let slow_started_srv = slow_started.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let rec = rec_srv.clone();
                let q = replies_srv.clone();
                let started = slow_started_srv.clone();
                tokio::spawn(async move {
                    let (hdr, body_bytes) = read_http_request(&mut sock).await;
                    let first_line = hdr.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("");
                    let body_json: Value =
                        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                    rec.lock().unwrap().push((path.to_string(), body_json));
                    let resp_body = if path == "/v1/kv/capabilities" {
                        json!({
                            "codesign_version": 2,
                            "features": ["priority_preempt", "prefill_only", "server_interrupt", "sparse_context_paging"],
                            "max_context": 131072,
                            "kvmem_sparse_paging": true
                        })
                        .to_string()
                    } else if path == "/health" {
                        json!({"images": true}).to_string()
                    } else if path == "/metrics" {
                        json!({"live": {"state": "idle", "queued": 0}}).to_string()
                    } else if path == "/v1/kv/interrupt" {
                        json!({"ok": true}).to_string()
                    } else {
                        let (delay_ms, payload) = q.lock().unwrap().pop_front().unwrap_or((
                            0,
                            json!({"kv_duplex": {"status": "ok"}}),
                        ));
                        if delay_ms > 0 {
                            started.notify_one();
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                        payload.to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        // Seed the agent anchor so anchored_messages("agent", ...) includes [system, seed_u, seed_a].
        {
            let mut st = client.state.lock().await;
            st.seeds.insert(
                "agent".into(),
                LaneSeed {
                    sys_hash: "SYS_PROMPT".into(),
                    seed_fingerprint: String::new(),
                    seed_user: AGENT_SEED_USER.into(),
                    seed_assistant: "Ready.".into(),
                    warm_payload: json!({}),
                },
            );
        }

        let tools = json!([{"type": "function", "function": {"name": "list_windows"}}]);
        let history = vec![
            json!({"role": "user", "content": "turn 1"}),
            json!({"role": "assistant", "content": "reply 1"}),
        ];

        // 1) "prefilled" normalizes to ok + verifies strict unpinned wire payload
        let r1 = client
            .prefill_compacted_agent_lane(
                "agent-b",
                "qwen4",
                "SYS_PROMPT",
                tools.clone(),
                history.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status, "ok");
        assert!(r1.is_ok());
        assert!(!r1.preempted);
        assert_eq!(r1.prompt_tokens, 1200);
        assert_eq!(r1.cached_tokens, 900);

        {
            let reqs = recorded.lock().unwrap();
            let prefill_req = reqs
                .iter()
                .find(|(p, _)| p == "/v1/chat/completions")
                .map(|(_, b)| b)
                .expect("expected prefill request");
            assert_eq!(prefill_req["prompt_cache_key"], LANE_AGENT_B);
            assert_eq!(prefill_req["kv_priority"], "background");
            assert_eq!(prefill_req["prefill_only"], Value::Bool(true));
            assert!(
                prefill_req.get("kv_pin").is_none(),
                "compacted standby slots must NEVER set kv_pin"
            );
            assert_eq!(prefill_req["kv_reason"], "post_turn_bg_compact");
            assert_eq!(prefill_req["max_tokens"], 0);
            assert_eq!(prefill_req["temperature"], 0);
            assert_eq!(
                prefill_req["chat_template_kwargs"]["enable_thinking"],
                Value::Bool(false)
            );
            assert_eq!(prefill_req["tools"], tools);
            let msgs = prefill_req["messages"].as_array().unwrap();
            assert_eq!(msgs.len(), 6);
            assert_eq!(msgs[0]["role"], "system");
            assert_eq!(msgs[0]["content"], "SYS_PROMPT");
            assert_eq!(msgs[1]["content"], AGENT_SEED_USER);
            assert_eq!(msgs[2]["content"], "Ready.");
            assert_eq!(msgs[3]["content"], "turn 1");
            assert_eq!(msgs[4]["role"], "assistant");
            assert_eq!(msgs[4]["content"], "reply 1");
            assert_eq!(msgs[5], json!({"role": "user", "content": "waiting"}));
        }

        // 2) "ok", "skipped_busy", and "preempted"
        let r2 = client
            .prefill_compacted_agent_lane(
                "agent-a",
                "qwen4",
                "SYS_PROMPT",
                tools.clone(),
                history.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status, "ok");
        assert!(r2.is_ok());

        let r3 = client
            .prefill_compacted_agent_lane(
                "agent-b",
                "qwen4",
                "SYS_PROMPT",
                tools.clone(),
                history.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(r3.status, "skipped_busy");
        assert!(!r3.is_ok());
        assert!(!r3.preempted);

        let r4 = client
            .prefill_compacted_agent_lane(
                "agent-b",
                "qwen4",
                "SYS_PROMPT",
                tools.clone(),
                history.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(r4.status, "preempted");
        assert!(!r4.is_ok());
        assert!(r4.preempted);

        // 3) Mid-flight cancel via cancel_background() returns cancelled & sends /v1/kv/interrupt
        let bg_tok = client.begin_bg_compact().await;
        let client_bg = client.clone();
        let tools_bg = tools.clone();
        let hist_bg = history.clone();
        let fut = tokio::spawn(async move {
            client_bg
                .prefill_compacted_agent_lane(
                    "agent-b",
                    "qwen4",
                    "SYS_PROMPT",
                    tools_bg,
                    hist_bg,
                    bg_tok,
                )
                .await
        });
        slow_started.notified().await;
        client.cancel_background().await;
        let r5 = fut.await.unwrap().unwrap();
        assert_eq!(r5.status, "cancelled");
        assert!(!r5.is_ok());
        assert!(r5.preempted);
        assert!(
            recorded.lock().unwrap().iter().any(|(p, b)| {
                p == "/v1/kv/interrupt"
                    && b["scope"] == "background"
                    && b["reason"] == "bg_compact_preempt"
            }),
            "cancelling in-flight compacted prefill must interrupt server background scope"
        );

        // 4) Unsupported backends return "unsupported" without HTTP errors
        let disabled = KvMemClient::new(format!("http://{}", addr), false, false);
        let r_dis = disabled
            .prefill_compacted_agent_lane(
                "agent-b",
                "qwen4",
                "SYS_PROMPT",
                tools.clone(),
                history.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(r_dis.status, "unsupported");
        assert!(!r_dis.is_ok());

        let anthropic = KvMemClient::new_with_api_mode(
            format!("http://{}", addr),
            true,
            false,
            LlmApiMode::AnthropicMessages,
        );
        let r_ant = anthropic
            .prefill_compacted_agent_lane(
                "agent-b",
                "claude",
                "SYS_PROMPT",
                tools,
                history,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(r_ant.status, "unsupported");
        assert!(!r_ant.is_ok());
    }

    #[tokio::test]
    async fn prefill_compacted_agent_lane_appends_waiting_boundary_only_when_needed() {
        let (url, calls, server) = spawn_mock_kv_router(|path, _body, _idx| match path {
            "/v1/kv/capabilities" => (
                200,
                json!({
                    "codesign_version": 2,
                    "features": ["priority_preempt", "prefill_only", "server_interrupt", "sparse_context_paging"],
                    "max_context": 131072,
                    "kvmem_sparse_paging": true
                }),
            ),
            "/health" => (200, json!({"images": true})),
            "/v1/chat/completions" => (
                200,
                json!({
                    "kv_duplex": {
                        "status": "prefilled",
                        "prompt_tokens": 1000,
                        "cached_tokens": 800,
                        "prefill_ms": 10.0,
                        "preempted": false
                    }
                }),
            ),
            _ => (404, json!({})),
        })
        .await;

        let client = KvMemClient::new(url, true, false);
        {
            let mut st = client.state.lock().await;
            st.seeds.insert(
                "agent".into(),
                LaneSeed {
                    sys_hash: "SYS_PROMPT".into(),
                    seed_fingerprint: String::new(),
                    seed_user: AGENT_SEED_USER.into(),
                    seed_assistant: "Ready.".into(),
                    warm_payload: json!({}),
                },
            );
        }
        let tools = json!([{"type": "function", "function": {"name": "list_windows"}}]);

        // 1) Trailing assistant -> appends dummy "waiting" user message without mutating caller vec
        let assistant_history = vec![
            json!({"role": "user", "content": "turn 1"}),
            json!({"role": "assistant", "content": "reply 1"}),
        ];
        let r1 = client
            .prefill_compacted_agent_lane(
                "agent-b",
                "qwen4",
                "SYS_PROMPT",
                tools.clone(),
                assistant_history.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(r1.is_ok());
        assert_eq!(assistant_history.len(), 2);

        // 2) Trailing user -> must NOT append a duplicate "waiting" user message
        let user_history = vec![
            json!({"role": "user", "content": "turn 1"}),
            json!({"role": "assistant", "content": "reply 1"}),
            json!({"role": "user", "content": "already waiting user"}),
        ];
        let r2 = client
            .prefill_compacted_agent_lane(
                "agent-b",
                "qwen4",
                "SYS_PROMPT",
                tools.clone(),
                user_history,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(r2.is_ok());

        // 3) Empty compacted_history -> appends dummy "waiting" user message cleanly
        let r3 = client
            .prefill_compacted_agent_lane(
                "agent-a",
                "qwen4",
                "SYS_PROMPT",
                tools,
                vec![],
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(r3.is_ok());

        server.abort();

        let logged = calls.lock().unwrap();
        let reqs: Vec<&Value> = logged
            .iter()
            .filter(|(p, _)| p == "/v1/chat/completions")
            .map(|(_, b)| b)
            .collect();
        assert_eq!(reqs.len(), 3);

        for req in &reqs {
            assert_eq!(req["prefill_only"], Value::Bool(true));
            assert_eq!(req["kv_priority"], "background");
            assert!(
                req.get("kv_pin").is_none(),
                "compacted standby slots must never set kv_pin"
            );
        }

        // Case 1: trailing assistant
        let msgs_1 = reqs[0]["messages"].as_array().unwrap();
        assert_eq!(msgs_1.len(), 6);
        assert_eq!(msgs_1[4], json!({"role": "assistant", "content": "reply 1"}));
        assert_eq!(msgs_1[5], json!({"role": "user", "content": "waiting"}));

        // Case 2: trailing user
        let msgs_2 = reqs[1]["messages"].as_array().unwrap();
        assert_eq!(msgs_2.len(), 6);
        assert_eq!(
            msgs_2[5],
            json!({"role": "user", "content": "already waiting user"})
        );
        assert!(
            !msgs_2
                .iter()
                .any(|m| m["role"] == "user" && m["content"] == "waiting"),
            "trailing user history must not receive a duplicate waiting user message"
        );

        // Case 3: empty compacted_history
        let msgs_3 = reqs[2]["messages"].as_array().unwrap();
        assert_eq!(msgs_3.len(), 4);
        assert_eq!(msgs_3[0]["role"], "system");
        assert_eq!(msgs_3[1]["content"], AGENT_SEED_USER);
        assert_eq!(msgs_3[2]["content"], "Ready.");
        assert_eq!(msgs_3[3], json!({"role": "user", "content": "waiting"}));
    }

    #[tokio::test]
    async fn prepare_stream_request_preserves_or_omits_thinking_fields_across_modes() {
        let client = KvMemClient::new("http://127.0.0.1:18200", false, false);
        let payload_on = json!({
            "model": "qwen4",
            "max_tokens": 3072,
            "chat_template_kwargs": {"enable_thinking": true},
            "reasoning_budget_tokens": 2048,
            "reasoning_effort": "high",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let (path_oa, bytes_oa) = client
            .prepare_stream_request(LlmApiMode::OpenAiCompatible, &payload_on)
            .await
            .unwrap();
        assert_eq!(path_oa, "/v1/chat/completions");
        let parsed_oa: Value = serde_json::from_slice(&bytes_oa).unwrap();
        assert_eq!(parsed_oa["chat_template_kwargs"]["enable_thinking"], json!(true));
        assert_eq!(parsed_oa["reasoning_budget_tokens"], json!(2048));
        assert_eq!(parsed_oa["reasoning_effort"], json!("high"));

        // Server mode omits thinking fields cleanly across all 3 API modes
        let payload_srv = json!({
            "model": "qwen4",
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": "hi"}]
        });
        for mode in [
            LlmApiMode::OpenAiCompatible,
            LlmApiMode::OpenAiResponses,
            LlmApiMode::AnthropicMessages,
        ] {
            let (_, bytes) = client.prepare_stream_request(mode, &payload_srv).await.unwrap();
            let parsed: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(parsed.get("chat_template_kwargs").is_none());
            assert!(parsed.get("reasoning_budget_tokens").is_none());
            assert!(parsed.get("reasoning_effort").is_none());
            assert!(parsed.get("reasoning").is_none());
        }
    }

    #[tokio::test]
    async fn standard_server_without_codesign_keeps_agent_warmup_on_lane_agent() {
        let (url, calls, server) = spawn_mock_kv_router(|path, _body, _idx| match path {
            "/v1/kv/capabilities" => (404, json!({})),
            "/v1/chat/completions" => (
                200,
                json!({
                    "choices": [{"message": {"role": "assistant", "content": "Ready."}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 600, "completion_tokens": 2}
                }),
            ),
            _ => (404, json!({})),
        })
        .await;

        let client = KvMemClient::new(url, true, false);
        let tools = json!([{"type": "function", "function": {"name": "click_point"}}]);
        assert!(client
            .warm_agent_anchor("gpt-test", "Agent sys", tools, CancellationToken::new())
            .await
            .unwrap());
        server.abort();

        let req = calls
            .lock()
            .unwrap()
            .iter()
            .find(|(p, _)| p == "/v1/chat/completions")
            .map(|(_, b)| b.clone())
            .expect("warmup request must be sent");
        assert_eq!(
            req["prompt_cache_key"], LANE_AGENT,
            "non-KVMem servers must keep agent warmup on LANE_AGENT for same-key cache hits"
        );
        assert!(req.get("kv_pin").is_none());
    }

    #[test]
    fn parse_usage_supports_prompt_cache_hit_tokens_and_timings_fallback() {
        let u_openai = parse_usage(&json!({
            "prompt_tokens": 1000,
            "completion_tokens": 50,
            "prompt_tokens_details": {"cached_tokens": 800},
            "prompt_cache_hit_tokens": 500
        }));
        assert_eq!(u_openai.cached_tokens, 800);

        let u_llamacpp = parse_usage(&json!({
            "prompt_tokens": 1200,
            "completion_tokens": 64,
            "prompt_cache_hit_tokens": 1150,
            "prompt_cache_miss_tokens": 50
        }));
        assert_eq!(u_llamacpp.cached_tokens, 1150);

        let u_anthropic = parse_usage(&json!({
            "prompt_tokens": 900,
            "completion_tokens": 20,
            "cache_read_input_tokens": 700
        }));
        assert_eq!(u_anthropic.cached_tokens, 700);

        let mut u_timings = parse_usage(&json!({
            "prompt_tokens": 1000,
            "completion_tokens": 30
        }));
        assert_eq!(u_timings.cached_tokens, 0);
        apply_timings_cache_fallback(&mut u_timings, Some(1500));
        assert_eq!(u_timings.cached_tokens, 1000, "cache_n must clamp to prompt_tokens");
    }

    #[tokio::test]
    async fn stream_reads_prompt_cache_hit_tokens_and_timings_cache_n() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for call_idx in 0..2usize {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut sock).await;
                let sse = if call_idx == 0 {
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":5,\"prompt_cache_hit_tokens\":920,\"prompt_cache_miss_tokens\":80}}\n\n",
                        "data: [DONE]\n\n"
                    )
                } else {
                    // Timings arrives before usage; usage omits cached_tokens entirely.
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok2\"},\"finish_reason\":\"stop\"}],\"timings\":{\"cache_n\":840}}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":900,\"completion_tokens\":4}}\n\n",
                        "data: [DONE]\n\n"
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        let payload = json!({
            "model": "default",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let r1 = client
            .complete_stream(&payload, Duration::from_secs(5), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(r1.usage.prompt_tokens, 1000);
        assert_eq!(r1.usage.cached_tokens, 920);

        let r2 = client
            .complete_stream(&payload, Duration::from_secs(5), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(r2.usage.prompt_tokens, 900);
        assert_eq!(r2.usage.cached_tokens, 840);
        server.abort();
    }

    #[tokio::test]
    async fn stream_retries_once_and_latches_on_reasoning_budget_rejection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_bodies: Arc<std::sync::Mutex<Vec<Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_bg = seen_bodies.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (_head, body_bytes) = read_http_request(&mut sock).await;
                let req: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                seen_bg.lock().unwrap().push(req.clone());
                if req.get("reasoning_budget_tokens").is_some() {
                    let err = r#"{"error":"the current chat template has no usable thinking markers; cannot enforce reasoning_budget_tokens"}"#;
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        err.len(),
                        err
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let sse = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":500,\"completion_tokens\":3,\"prompt_cache_hit_tokens\":450}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
                let _ = sock.flush().await;
            }
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        assert!(!client.reasoning_budget_unsupported().await);
        let payload = json!({
            "model": "default",
            "max_tokens": 128,
            "reasoning_budget_tokens": 256,
            "messages": [{"role": "user", "content": "save file"}]
        });

        // First call: 400 rejection triggers latch and single retry without budget field.
        let r1 = client
            .complete_stream(&payload, Duration::from_secs(5), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(r1.content, "done");
        assert_eq!(r1.usage.cached_tokens, 450);
        assert!(client.reasoning_budget_unsupported().await);
        assert_eq!(seen_bodies.lock().unwrap().len(), 2);
        assert!(seen_bodies.lock().unwrap()[0].get("reasoning_budget_tokens").is_some());
        assert!(seen_bodies.lock().unwrap()[1].get("reasoning_budget_tokens").is_none());

        // Second call: budget field is stripped proactively (only 1 HTTP request).
        let r2 = client
            .complete_stream(&payload, Duration::from_secs(5), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(r2.content, "done");
        assert_eq!(seen_bodies.lock().unwrap().len(), 3);
        assert!(seen_bodies.lock().unwrap()[2].get("reasoning_budget_tokens").is_none());

        // Switching endpoints resets the latch cleanly.
        client.reconfigure(format!("http://{}", addr), None).await;
        assert!(!client.reasoning_budget_unsupported().await);
        server.abort();
    }

    #[tokio::test]
    async fn stream_does_not_retry_unrelated_http_400() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_bg = count.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let _ = read_http_request(&mut sock).await;
                count_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let err = r#"{"error":"context length exceeded"}"#;
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err.len(),
                    err
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });

        let client = KvMemClient::new(format!("http://{}", addr), true, false);
        let payload = json!({
            "model": "default",
            "max_tokens": 128,
            "reasoning_budget_tokens": 256,
            "messages": [{"role": "user", "content": "too long"}]
        });
        let err = client
            .complete_stream(&payload, Duration::from_secs(5), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("context length exceeded"));
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!client.reasoning_budget_unsupported().await);
        server.abort();
    }

    #[tokio::test]
    async fn json_raw_retries_once_and_parses_prompt_cache_hit_tokens() {
        let (url, calls, server) = spawn_mock_kv_router(|path, body, _idx| match path {
            "/v1/chat/completions" if body.get("reasoning_budget_tokens").is_some() => (
                400,
                json!({"error": "reasoning_budget_tokens: extra inputs are not permitted"}),
            ),
            "/v1/chat/completions" => (
                200,
                json!({
                    "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 800, "completion_tokens": 4, "prompt_cache_hit_tokens": 760}
                }),
            ),
            _ => (404, json!({})),
        })
        .await;

        let client = KvMemClient::new(url, true, false);
        let payload = json!({
            "model": "default",
            "max_tokens": 32,
            "reasoning_budget_tokens": 256,
            "messages": [{"role": "user", "content": "ping"}]
        });
        let res = client
            .complete_json_raw(&payload, Duration::from_secs(5), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(res.content, "ok");
        assert_eq!(res.usage.cached_tokens, 760);
        assert!(client.reasoning_budget_unsupported().await);
        assert_eq!(calls.lock().unwrap().len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn probe_capabilities_retries_transient_5xx_and_avoids_health_poisoning() {
        let cap_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cap_attempts_c = Arc::clone(&cap_attempts);
        let (url, _calls, server) = spawn_mock_kv_router(move |path, _body, _idx| match path {
            "/v1/kv/capabilities" => {
                let n = cap_attempts_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    (503, json!({"error": "warming"}))
                } else {
                    (
                        200,
                        json!({
                            "codesign_version": 2,
                            "features": ["prefill_only", "server_interrupt", "vision_preencode"]
                        }),
                    )
                }
            }
            "/health" => (200, json!({"status": "ok", "images": true})),
            _ => (404, json!({})),
        })
        .await;

        let client = KvMemClient::new(url, true, false);
        let caps = client.probe_capabilities().await;
        assert!(caps.probed);
        assert!(caps.has_codesign());
        assert!(caps.vision_preencode);
        assert_eq!(caps.vision_available, Some(true));
        assert_eq!(cap_attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.abort();
    }
}
