use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub const LANE_FAST: &str = "dive-fast";
pub const LANE_COMPACT: &str = "dive-compact";
pub const LANE_COMPACT_LIVE: &str = "dive-compact-live";
pub const LANE_AGENT: &str = "dive-agent";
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
    pub vision_preencode: bool,
    #[serde(default)]
    pub vision_available: Option<bool>,
    #[serde(default)]
    pub max_context: u64,
    #[serde(default)]
    pub kvmem_budget: u64,
    #[serde(default)]
    pub kvmem_sparse_paging: bool,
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

#[derive(Debug, Clone, Default)]
pub struct StreamProgress {
    pub tool_name: String,
    pub args_bytes: usize,
    pub content_bytes: usize,
    pub reasoning_bytes: usize,
    pub elapsed_ms: u64,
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
    pub usage: Usage,
    pub finish_reason: Option<String>,
    pub elapsed_ms: u64,
    pub ttft_ms: u64,
}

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
    seed_user: String,
    seed_assistant: String,
    warm_payload: Value,
}

#[derive(Debug, Default)]
struct CacheState {
    seeds: HashMap<String, LaneSeed>,
    seed_age: HashMap<String, u32>,
    needs_reseed: HashSet<String>,
    steering: bool,
    bg_cancel: Option<CancellationToken>,
    caps: ServerCapabilities,
    turn_stats: TurnKvStats,
    screen_anchor: Option<ScreenAnchorInfo>,
    agent_anchor: Option<AgentAnchorInfo>,
}

#[derive(Clone)]
pub struct KvMemClient {
    http: Client,
    base_url: Arc<std::sync::RwLock<String>>,
    api_key: Arc<std::sync::RwLock<Option<String>>>,
    enabled: bool,
    keepalive_enabled: bool,
    state: Arc<Mutex<CacheState>>,
}

impl KvMemClient {
    pub fn new(base_url: impl Into<String>, enabled: bool, keepalive_enabled: bool) -> Self {
        let http = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("reqwest client");
        Self {
            http,
            base_url: Arc::new(std::sync::RwLock::new(
                base_url.into().trim_end_matches('/').to_string(),
            )),
            api_key: Arc::new(std::sync::RwLock::new(None)),
            enabled,
            keepalive_enabled,
            state: Arc::new(Mutex::new(CacheState::default())),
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

    pub fn base_url(&self) -> String {
        self.base_url
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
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

    /// Hot-reconfigure endpoint URL and optional Bearer API key at runtime (e.g. from the
    /// HUD Settings drawer) and invalidate cached capabilities and warm KV anchors.
    pub async fn reconfigure(&self, base_url: impl Into<String>, api_key: Option<String>) {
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
        let mut st = self.state.lock().await;
        st.caps = ServerCapabilities::default();
        st.seeds.clear();
        st.seed_age.clear();
        st.needs_reseed.clear();
        st.screen_anchor = None;
        st.agent_anchor = None;
    }

    /// Force the next `probe_capabilities()` call to re-query the server live.
    pub async fn reset_capabilities(&self) {
        self.state.lock().await.caps = ServerCapabilities::default();
    }

    /// Check whether either a local KVMem server (`/health` / `/metrics`) or a standard
    /// remote OpenAI-compatible endpoint (`/v1/models`) is reachable and authorized.
    pub async fn probe_health(&self, timeout: Duration) -> Result<bool> {
        let base = self.base_url();
        let auth = self.auth_header();
        if let Ok(resp) = self
            .http
            .get(format!("{}/health", base))
            .header("authorization", &auth)
            .timeout(timeout)
            .send()
            .await
        {
            if resp.status().is_success() {
                return Ok(true);
            }
        }
        if let Ok(resp) = self
            .http
            .get(format!("{}/v1/models", base))
            .header("authorization", &auth)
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
            .http
            .get(format!("{}/metrics", base))
            .header("authorization", &auth)
            .timeout(timeout)
            .send()
            .await
            .context("Endpoint unreachable")?;
        Ok(resp.status().is_success())
    }

    /// Probe `/v1/kv/capabilities` once to auto-detect KVMem full-duplex co-design
    /// support (`kv_priority`, `prefill_only`, `/v1/kv/interrupt`, pin registry).
    /// Stock KVMem and standard OpenAI endpoints return 404 and degrade cleanly.
    pub async fn probe_capabilities(&self) -> ServerCapabilities {
        if !self.enabled {
            return ServerCapabilities {
                probed: true,
                ..Default::default()
            };
        }
        {
            let st = self.state.lock().await;
            if st.caps.probed {
                return st.caps.clone();
            }
        }
        let mut caps = ServerCapabilities::default();
        let base = self.base_url();
        let auth = self.auth_header();
        if let Ok(resp) = self
            .http
            .get(format!("{}/v1/kv/capabilities", base))
            .header("authorization", &auth)
            .timeout(Duration::from_millis(2500))
            .send()
            .await
        {
            caps.probed = true;
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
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
                                "vision_preencode" => caps.vision_preencode = true,
                                "sparse_context_paging" => caps.kvmem_sparse_paging = true,
                                _ => {}
                            }
                        }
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
                }
            }
        }
        // Fallback: probe `/metrics` for KVMem duplex deployments exposing
        // `engine.duplex_protocol` / `engine.vision_preencode` without `/v1/kv/capabilities`.
        if caps.codesign_version == 0 {
            if let Ok(resp) = self
                .http
                .get(format!("{}/metrics", base))
                .header("authorization", &auth)
                .timeout(Duration::from_millis(1500))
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
        if let Ok(resp) = self
            .http
            .get(format!("{}/health", base))
            .header("authorization", &auth)
            .timeout(Duration::from_millis(1500))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(img) = v.get("images").and_then(|x| x.as_bool()) {
                        caps.vision_available = Some(img);
                        caps.probed = true;
                    }
                }
            }
        }
        if caps.probed {
            let mut st = self.state.lock().await;
            st.caps = caps.clone();
        }
        caps
    }

    pub async fn capabilities(&self) -> ServerCapabilities {
        self.state.lock().await.caps.clone()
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
        let resp = self
            .http
            .get(format!("{}/metrics", self.base_url()))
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
    }

    /// Issue a millisecond server-side interrupt (`POST /v1/kv/interrupt`) when
    /// running against co-designed KVMem, in addition to cancelling local tasks.
    pub async fn interrupt_server(&self, scope: &str, reason: &str) -> u64 {
        let t0 = Instant::now();
        self.cancel_background().await;
        let has_interrupt = self.state.lock().await.caps.server_interrupt;
        if has_interrupt {
            let _ = self
                .http
                .post(format!("{}/v1/kv/interrupt", self.base_url()))
                .header("authorization", self.auth_header())
                .timeout(Duration::from_millis(600))
                .json(&json!({"scope": scope, "reason": reason}))
                .send()
                .await;
        }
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
            && matches!(lane, "fast" | "compact" | "agent")
        {
            "steer"
        } else {
            lane
        };
        let key = match resolved {
            "fast" => LANE_FAST,
            "compact" => LANE_COMPACT,
            "compact-live" => LANE_COMPACT_LIVE,
            "agent" => LANE_AGENT,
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
        if reset_seed {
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
            "kv_pin": true,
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
            .http
            .post(format!("{}/v1/chat/completions", self.base_url()))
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
            .or_else(|| body["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64())
            .unwrap_or(0);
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
            "kv_pin": true,
            "kv_reason": "speech_start_agent_prefill",
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": msgs,
        });
        let req = self
            .http
            .post(format!("{}/v1/chat/completions", self.base_url()))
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
            .or_else(|| body["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64())
            .unwrap_or(0);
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

    /// Speculatively pre-encode a screenshot into KVMem VisionShm during SpeechStart
    /// (`POST /v1/vision/preencode`). Degrades cleanly when the server lacks support.
    pub async fn preencode_vision(
        &self,
        image_data_url: &str,
        cancel: CancellationToken,
    ) -> Result<bool> {
        let caps = self.probe_capabilities().await;
        if !self.enabled || !caps.vision_preencode || image_data_url.is_empty() {
            return Ok(false);
        }
        let req = self
            .http
            .post(format!("{}/v1/vision/preencode", self.base_url()))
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
        if !self.enabled {
            return Ok(false);
        }
        let caps = self.probe_capabilities().await;
        {
            let st = self.state.lock().await;
            if let Some(existing) = st.seeds.get(lane) {
                if existing.sys_hash == sys_prompt {
                    return Ok(true);
                }
            }
        }
        let cache_key = self.lane_key(lane).await;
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
            payload["kv_pin"] = Value::Bool(true);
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
                seed_user: seed_user.to_string(),
                seed_assistant: reply,
                warm_payload: payload,
            },
        );
        st.seed_age.insert(lane.to_string(), 0);
        st.needs_reseed.remove(lane);
        Ok(true)
    }

    /// Background idle maintenance:
    /// 1) Re-seed any lane whose 1-turn KVMem prefix snapshot was evicted (`needs_reseed`).
    /// 2) Send cheap background pings (zero-decode `prefill_only` when co-designed KVMem is active)
    ///    to keep aged anchor lanes warm without stalling interactive turns.
    pub fn schedule_keepalive(&self, model: String, delay_ms: u64) {
        if !self.enabled || !self.keepalive_enabled {
            return;
        }
        let client = self.clone();
        tokio::spawn(async move {
            let token = CancellationToken::new();
            {
                let mut st = client.state.lock().await;
                if let Some(old) = st.bg_cancel.replace(token.clone()) {
                    old.cancel();
                }
            }
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            }
            let caps = client.capabilities().await;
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
                    if chosen.is_none() {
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
                    if caps.has_codesign() {
                        reseed["kv_priority"] =
                            Value::String(KvPriority::Background.as_str().into());
                        reseed["kv_pin"] = Value::Bool(true);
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
                                st.needs_reseed.insert(lane.clone());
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
        // Do NOT inject `kv_pin: true` on interactive streaming turns: warm_lane(),
        // prefill_*_anchor(), and keepalive explicitly pin anchor slots. Leaving `kv_pin`
        // unset on live turns allows KVMem duplex to route turns to `<owner>::turn`
        // without clobbering the pinned system/tools anchor.
    }

    pub async fn complete_json_raw(
        &self,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<ChatResult> {
        let t0 = Instant::now();
        let req = self
            .http
            .post(format!("{}/v1/chat/completions", self.base_url()))
            .header("authorization", self.auth_header())
            .header("content-type", "application/json")
            .timeout(timeout)
            .json(payload)
            .send();
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            r = req => r.context("KVMem HTTP error")?,
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "KVMem HTTP {}: {}",
                status,
                &body[..body.len().min(200)]
            ));
        }
        let body: Value = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            b = resp.json() => b.context("KVMem invalid JSON")?,
        };
        if let Some(err_msg) = extract_sse_error_message(&body) {
            return Err(anyhow!("KVMem engine error: {}", err_msg));
        }
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let msg = &body["choices"][0]["message"];
        let content = msg["content"].as_str().unwrap_or("").to_string();
        let tool_calls = parse_tool_calls(&msg["tool_calls"]);
        let finish_reason = body["choices"][0]["finish_reason"]
            .as_str()
            .map(|s| s.to_string());
        let usage = parse_usage(&body["usage"]);
        if finish_reason.as_deref() == Some("error") && content.is_empty() && tool_calls.is_empty() {
            return Err(anyhow!("KVMem engine error (finish_reason=error)"));
        }
        Ok(ChatResult {
            content,
            tool_calls,
            usage,
            finish_reason,
            elapsed_ms,
            ttft_ms: elapsed_ms,
        })
    }

    /// Streaming SSE completion with instant mid-prefill / mid-decode abort and
    /// automatic KVMem co-design priority & pin enrichment.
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
    pub async fn complete_stream_with_progress<F>(
        &self,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
        mut on_progress: F,
    ) -> Result<ChatResult>
    where
        F: FnMut(StreamProgress) + Send,
    {
        self.cancel_background().await;
        let mut p = payload.clone();
        p["stream"] = Value::Bool(true);
        p["stream_options"] = json!({"include_usage": true});
        self.enrich_codesign_fields(&mut p).await;
        let t0 = Instant::now();
        let send_fut = self
            .http
            .post(format!("{}/v1/chat/completions", self.base_url()))
            .header("authorization", self.auth_header())
            .header("content-type", "application/json")
            .timeout(timeout)
            .json(&p)
            .send();
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            r = send_fut => r.context("KVMem stream HTTP error")?,
        };
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(anyhow!("KVMem stream HTTP {}", status));
        }
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut content = String::new();
        let mut usage = Usage::default();
        let mut finish_reason: Option<String> = None;
        let mut stream_error: Option<String> = None;
        let mut ttft_ms = 0u64;
        let mut saw_done = false;
        let mut tc_map: HashMap<usize, (String, String, String)> = HashMap::new();
        let mut last_progress_at = Instant::now();
        let mut active_tool_name = String::new();
        let mut total_args_bytes = 0usize;
        let mut total_reasoning_bytes = 0usize;

        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
                item = stream.next() => item,
            };
            let Some(chunk_res) = next else { break };
            let bytes = chunk_res.context("SSE read error")?;
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(nl) = buf.find('\n') {
                let line = buf[..nl].trim().to_string();
                buf.drain(..=nl);
                if line.is_empty() || line.starts_with(':') {
                    continue;
                }
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    saw_done = true;
                    break;
                }
                let Ok(v) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                if let Some(err_msg) = extract_sse_error_message(&v) {
                    stream_error = Some(err_msg);
                    continue;
                }
                if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                    usage = parse_usage(u);
                }
                if let Some(fr) = v["choices"][0]["finish_reason"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    finish_reason = Some(fr.to_string());
                }
                let delta = &v["choices"][0]["delta"];
                if let Some(rc) = delta["reasoning_content"].as_str() {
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
        if let Some(err_msg) = stream_error {
            if content.is_empty() && tc_map.is_empty() {
                return Err(anyhow!("KVMem engine error: {}", err_msg));
            }
        }
        if finish_reason.as_deref() == Some("error") && content.is_empty() && tc_map.is_empty() {
            return Err(anyhow!("KVMem engine error (finish_reason=error)"));
        }
        if !saw_done && content.is_empty() && tc_map.is_empty() {
            return Err(anyhow!("Truncated SSE stream"));
        }
        if saw_done
            && content.is_empty()
            && tc_map.is_empty()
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
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let final_ttft = if ttft_ms == 0 { elapsed_ms } else { ttft_ms };
        self.record_call_usage(&usage, final_ttft).await;
        Ok(ChatResult {
            content,
            tool_calls,
            usage,
            finish_reason,
            elapsed_ms,
            ttft_ms: final_ttft,
        })
    }
}

fn parse_usage(v: &Value) -> Usage {
    Usage {
        prompt_tokens: v["prompt_tokens"].as_u64().unwrap_or(0),
        completion_tokens: v["completion_tokens"].as_u64().unwrap_or(0),
        cached_tokens: v["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0),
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

fn extract_sse_error_message(v: &Value) -> Option<String> {
    let err = v.get("error").filter(|e| !e.is_null())?;
    if let Some(s) = err.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Some(m) = err.get("message").and_then(|x| x.as_str()) {
        let t = m.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    Some(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }

    #[test]
    fn extracts_sse_engine_error_payloads() {
        assert_eq!(
            extract_sse_error_message(&json!({"error": {"message": "mandatory blocks mismatch"}})),
            Some("mandatory blocks mismatch".into())
        );
        assert_eq!(
            extract_sse_error_message(&json!({"error": "engine failed"})),
            Some("engine failed".into())
        );
        assert_eq!(
            extract_sse_error_message(&json!({"choices": [{"delta": {"content": "ok"}}]})),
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
}
