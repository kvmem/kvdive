use crate::grounding::resolve::resolve_target_window;
pub use crate::planner::agent::VisualDirtyReason;
use crate::planner::agent::{
    agent_tools_schema_full, compaction_has_meaningful_reduction, sanitize_history_vec,
    AgentSession,
    AgentSlot, CompactionEnvOverrides, HistoryStats,
};
use crate::planner::fast::{route_fast_with_rows, warm_fast, FastOutcome};
use crate::planner::loop_engine::{
    prefill_active_screen, run_compact_loop, warm_compact, CompactOutcome, PrewarmedScreen,
};
use crate::planner::worker::{BackgroundJobInfo, BackgroundWorkerManager, WorkerCompletionSink};
use crate::planner::worker_proxy::{ForegroundGate, WorkerPriorityProxy, WorkerProxyStats};
use crate::runtime::intent::{
    is_backchannel_text, is_fast_cancel_text, is_steer_prefix_text, TurnMode, TurnTracker,
};
use crate::runtime::memory::{describe_focus, EntityKind, EntityStatus, SessionMemory};
use crate::types::{
    ActivityEvent, ActivityKind, ActivitySink, DesktopBackend, EngineConfig, FastRouteMode,
    HudKvMetrics, KvMetricsSink, SystemAudioProvider, ThinkingSettings, WindowAction, WindowInfo,
};
use base64::Engine as _;
use kv_client::{KvMemClient, LlmApiMode, ServerCapabilities};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmCallProfile {
    pub lane: String,
    pub step: usize,
    pub elapsed_ms: u64,
    pub ttft_ms: u64,
    pub decode_ms: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallProfile {
    pub name: String,
    pub elapsed_ms: u64,
    pub ok: bool,
    pub parallel_batch: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnProfile {
    pub llm_total_ms: u64,
    pub prefill_total_ms: u64,
    pub decode_total_ms: u64,
    pub tool_total_ms: u64,
    pub completion_tokens: u64,
    pub decode_tok_s: f64,
    pub llm_calls: Vec<LlmCallProfile>,
    pub tool_calls: Vec<ToolCallProfile>,
}

/// Live per-turn telemetry & soft-hold gate shared across `fast`, `compact`, `overlay`,
/// and `agent` loops so every OS action records exact TTFA and respects mid-speech soft hold.
pub struct TurnTelemetry {
    started_at: Instant,
    actions: std::sync::Mutex<Vec<u64>>,
    action_notes: std::sync::Mutex<Vec<String>>,
    touched_objects: std::sync::Mutex<Vec<(EntityKind, String, EntityStatus)>>,
    llm_calls: std::sync::Mutex<Vec<LlmCallProfile>>,
    tool_calls: std::sync::Mutex<Vec<ToolCallProfile>>,
    soft_hold: Arc<AtomicBool>,
    soft_hold_epoch: Arc<AtomicU64>,
    soft_hold_notify: Arc<Notify>,
    sink: Option<ActivitySink>,
    kv_metrics_sink: Option<KvMetricsSink>,
}

impl TurnTelemetry {
    pub fn new(soft_hold: Arc<AtomicBool>, soft_hold_notify: Arc<Notify>) -> Self {
        Self::with_sink(soft_hold, soft_hold_notify, None)
    }

    pub fn with_sink(
        soft_hold: Arc<AtomicBool>,
        soft_hold_notify: Arc<Notify>,
        sink: Option<ActivitySink>,
    ) -> Self {
        Self::with_sink_and_epoch(
            soft_hold,
            Arc::new(AtomicU64::new(0)),
            soft_hold_notify,
            sink,
        )
    }

    pub(crate) fn with_sink_and_epoch(
        soft_hold: Arc<AtomicBool>,
        soft_hold_epoch: Arc<AtomicU64>,
        soft_hold_notify: Arc<Notify>,
        sink: Option<ActivitySink>,
    ) -> Self {
        Self::with_sinks_and_epoch(soft_hold, soft_hold_epoch, soft_hold_notify, sink, None)
    }

    pub(crate) fn with_sinks_and_epoch(
        soft_hold: Arc<AtomicBool>,
        soft_hold_epoch: Arc<AtomicU64>,
        soft_hold_notify: Arc<Notify>,
        sink: Option<ActivitySink>,
        kv_metrics_sink: Option<KvMetricsSink>,
    ) -> Self {
        Self {
            started_at: Instant::now(),
            actions: std::sync::Mutex::new(Vec::new()),
            action_notes: std::sync::Mutex::new(Vec::new()),
            touched_objects: std::sync::Mutex::new(Vec::new()),
            llm_calls: std::sync::Mutex::new(Vec::new()),
            tool_calls: std::sync::Mutex::new(Vec::new()),
            soft_hold,
            soft_hold_epoch,
            soft_hold_notify,
            sink,
            kv_metrics_sink,
        }
    }

    pub fn emit(&self, kind: ActivityKind, summary: impl Into<String>, detail: impl Into<String>) {
        if let Some(sink) = &self.sink {
            sink(ActivityEvent {
                kind,
                elapsed_ms: self.started_at.elapsed().as_millis() as u64,
                summary: summary.into(),
                detail: detail.into(),
            });
        }
    }

    pub fn thinking(&self, summary: impl Into<String>) {
        self.emit(ActivityKind::Thinking, summary, "");
    }

    pub fn observe(&self, summary: impl Into<String>) {
        self.emit(ActivityKind::Observe, summary, "");
    }

    pub fn action(&self, summary: impl Into<String>) {
        let text = summary.into();
        if let Ok(mut g) = self.action_notes.lock() {
            if g.len() < 8 && !text.trim().is_empty() {
                g.push(text.clone());
            }
        }
        self.emit(ActivityKind::Action, text, "");
    }

    pub fn record_object(&self, kind: EntityKind, locator: impl Into<String>, status: EntityStatus) {
        let loc = locator.into();
        if loc.trim().is_empty() {
            return;
        }
        if let Ok(mut g) = self.touched_objects.lock() {
            if g.len() < 16 {
                g.push((kind, loc, status));
            }
        }
    }

    pub fn take_action_notes(&self) -> Vec<String> {
        self.action_notes
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    pub fn take_touched_objects(&self) -> Vec<(EntityKind, String, EntityStatus)> {
        self.touched_objects
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    pub fn info(&self, summary: impl Into<String>) {
        self.emit(ActivityKind::Info, summary, "");
    }

    /// Wait while soft-hold is active (user is speaking mid-turn; waiting to classify
    /// backchannel vs cancel/steer). Returns `false` if the turn is cancelled while waiting.
    pub fn is_soft_held(&self) -> bool {
        self.soft_hold.load(Ordering::Acquire)
    }

    pub fn soft_hold_epoch(&self) -> u64 {
        self.soft_hold_epoch.load(Ordering::Acquire)
    }

    pub async fn gate_action(&self, cancel: &CancellationToken) -> bool {
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            if !self.soft_hold.load(Ordering::Acquire) {
                return true;
            }
            tokio::select! {
                _ = cancel.cancelled() => return false,
                _ = self.soft_hold_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
    }

    pub fn record_action(&self) {
        let ms = self.started_at.elapsed().as_millis() as u64;
        if let Ok(mut guard) = self.actions.lock() {
            guard.push(ms);
        }
    }

    pub fn ttfa_ms(&self) -> Option<u64> {
        self.actions.lock().ok().and_then(|g| g.first().copied())
    }

    pub fn actions_count(&self) -> usize {
        self.actions.lock().ok().map(|g| g.len()).unwrap_or(0)
    }

    pub fn timestamps(&self) -> Vec<u64> {
        self.actions
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn record_llm_call(&self, lane: &str, step: usize, res: &kv_client::ChatResult) {
        let decode_ms = res.elapsed_ms.saturating_sub(res.ttft_ms);
        let live_metrics = if let Ok(mut g) = self.llm_calls.lock() {
            g.push(LlmCallProfile {
                lane: lane.to_string(),
                step,
                elapsed_ms: res.elapsed_ms,
                ttft_ms: res.ttft_ms,
                decode_ms,
                prompt_tokens: res.usage.prompt_tokens,
                cached_tokens: res.usage.cached_tokens,
                completion_tokens: res.usage.completion_tokens,
            });
            let prompt_tokens: u64 = g.iter().map(|c| c.prompt_tokens).sum();
            let cached_tokens: u64 = g.iter().map(|c| c.cached_tokens).sum();
            let kv_hit_pct = cached_tokens
                .saturating_mul(100)
                .checked_div(prompt_tokens)
                .map(|pct| pct.min(100) as u8);
            Some(HudKvMetrics {
                kv_hit_pct,
                prompt_tokens,
                cached_tokens,
                llm_steps: g.len(),
            })
        } else {
            None
        };
        if let (Some(sink), Some(metrics)) = (&self.kv_metrics_sink, live_metrics) {
            sink(metrics);
        }
    }

    pub fn record_tool_call(&self, name: &str, elapsed_ms: u64, ok: bool, parallel_batch: usize) {
        if let Ok(mut g) = self.tool_calls.lock() {
            g.push(ToolCallProfile {
                name: name.to_string(),
                elapsed_ms,
                ok,
                parallel_batch,
            });
        }
    }

    pub fn snapshot_profile(&self) -> TurnProfile {
        let llm_calls = self
            .llm_calls
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        let tool_calls = self
            .tool_calls
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        let llm_total_ms: u64 = llm_calls.iter().map(|c| c.elapsed_ms).sum();
        let prefill_total_ms: u64 = llm_calls.iter().map(|c| c.ttft_ms).sum();
        let decode_total_ms: u64 = llm_calls.iter().map(|c| c.decode_ms).sum();
        let tool_total_ms: u64 = tool_calls.iter().map(|c| c.elapsed_ms).sum();
        let completion_tokens: u64 = llm_calls.iter().map(|c| c.completion_tokens).sum();
        let decode_tok_s = if decode_total_ms > 0 && completion_tokens > 0 {
            ((completion_tokens as f64) / (decode_total_ms as f64 / 1000.0) * 10.0).round() / 10.0
        } else {
            0.0
        };
        TurnProfile {
            llm_total_ms,
            prefill_total_ms,
            decode_total_ms,
            tool_total_ms,
            completion_tokens,
            decode_tok_s,
            llm_calls,
            tool_calls,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewAction {
    Ignore,
    Cancel,
    SoftHold,
    Resume,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub reply: String,
    pub route: String,
    pub steps: Vec<String>,
    pub verify: Option<String>,
    pub file_result: Option<String>,
    pub compact_calls: usize,
    pub compact_final_hits: usize,
    pub visual_calls: usize,
    pub agent_calls: usize,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub ttfa_ms: u64,
    #[serde(default)]
    pub actions_dispatched: usize,
    #[serde(default)]
    pub action_timestamps_ms: Vec<u64>,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub kv_evictions: usize,
    #[serde(default)]
    pub speculative_hit: bool,
    #[serde(default)]
    pub prewarm_hit: bool,
    #[serde(default)]
    pub codesign_active: bool,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub turn_mode: String,
    #[serde(default)]
    pub profile: TurnProfile,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub tier_fast_calls: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub tier_strong_calls: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub tier_escalations: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub recovery_interventions: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub extended_steps_used: usize,
}

struct LiveConfigOverrides {
    kvmem_url: String,
    api_mode: LlmApiMode,
    model: String,
    api_key: Option<String>,
    confirm_destructive: bool,
    worker: Option<crate::types::WorkerConfig>,
}

pub struct DesktopEngine {
    backend: Arc<dyn DesktopBackend>,
    kv: KvMemClient,
    fast_kv: Option<KvMemClient>,
    cfg: EngineConfig,
    live_cfg: std::sync::RwLock<LiveConfigOverrides>,
    live_thinking: Arc<std::sync::RwLock<ThinkingSettings>>,
    asr_hotwords: std::sync::RwLock<Vec<String>>,
    user_habits: std::sync::RwLock<Vec<String>>,
    fast_route_mode: AtomicU8,
    tracker: Mutex<TurnTracker>,
    memory: Arc<Mutex<SessionMemory>>,
    agent: Arc<Mutex<AgentSession>>,
    workers: Arc<BackgroundWorkerManager>,
    foreground_gate: Arc<ForegroundGate>,
    worker_proxy: Mutex<Option<WorkerPriorityProxy>>,
    async_worker: Arc<AtomicBool>,
    /// Active foreground turn's cancel token and telemetry, paired under one lock so
    /// superseding, interrupting, and cleaning up a turn are atomic with zero cross-turn race.
    active_turn: Mutex<Option<(Arc<CancellationToken>, Arc<TurnTelemetry>)>>,
    soft_hold: Arc<AtomicBool>,
    soft_hold_epoch: Arc<AtomicU64>,
    soft_hold_notify: Arc<Notify>,
    pending_visual_dirty: Arc<AtomicU8>,
    visual_dirty_epoch: Arc<AtomicU64>,
    prewarmed_screen: Arc<Mutex<Option<(u64, PrewarmedScreen)>>>,
    prewarm_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    fast_warm_cancel: Mutex<Option<CancellationToken>>,
    bg_compact_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    bg_compact_settle_ms: AtomicU64,
    activity_sink: Option<ActivitySink>,
    kv_metrics_sink: Option<KvMetricsSink>,
    system_audio: Option<Arc<dyn SystemAudioProvider>>,
}

impl DesktopEngine {
    pub fn new(backend: Arc<dyn DesktopBackend>, cfg: EngineConfig) -> Self {
        let kv = KvMemClient::new_with_api_mode(
            &cfg.kvmem_url,
            cfg.kvcache_enabled,
            true,
            cfg.api_mode,
        )
        .with_api_key(cfg.api_key.clone());
        let fast_kv = if cfg.tiered.is_dual_model_enabled() {
            let fast_url = cfg.tiered.effective_fast_url(&cfg.kvmem_url);
            let fast_mode = cfg.tiered.effective_fast_api_mode(cfg.api_mode);
            let fast_key = cfg
                .tiered
                .effective_fast_api_key(&cfg.kvmem_url, cfg.api_key.as_deref());
            Some(
                KvMemClient::new_with_api_mode(fast_url, cfg.kvcache_enabled, false, fast_mode)
                    .with_api_key(fast_key),
            )
        } else {
            None
        };
        let async_worker = Arc::new(AtomicBool::new(cfg.async_worker));
        let live_cfg = std::sync::RwLock::new(LiveConfigOverrides {
            kvmem_url: cfg.kvmem_url.clone(),
            api_mode: cfg.api_mode,
            model: cfg.model.clone(),
            api_key: cfg.api_key.clone(),
            confirm_destructive: cfg.confirm_destructive,
            worker: cfg.worker.clone(),
        });
        let live_thinking = Arc::new(std::sync::RwLock::new(cfg.thinking_settings()));
        let user_habits = std::sync::RwLock::new(cfg.user_habits.clone());
        let fast_route_mode = AtomicU8::new(cfg.effective_fast_route_mode().as_u8());
        let foreground_gate = Arc::new(ForegroundGate::new());
        let memory = Arc::new(Mutex::new(SessionMemory::new()));
        let workers = Arc::new(BackgroundWorkerManager::new());
        workers.set_foreground_gate(Arc::clone(&foreground_gate));
        workers.set_session_memory(Arc::clone(&memory));
        Self {
            backend,
            kv,
            fast_kv,
            cfg,
            live_cfg,
            live_thinking,
            asr_hotwords: std::sync::RwLock::new(Vec::new()),
            user_habits,
            fast_route_mode,
            tracker: Mutex::new(TurnTracker::new(30_000)),
            memory,
            agent: Arc::new(Mutex::new(AgentSession::new())),
            workers,
            foreground_gate,
            worker_proxy: Mutex::new(None),
            async_worker,
            active_turn: Mutex::new(None),
            soft_hold: Arc::new(AtomicBool::new(false)),
            soft_hold_epoch: Arc::new(AtomicU64::new(0)),
            soft_hold_notify: Arc::new(Notify::new()),
            pending_visual_dirty: Arc::new(AtomicU8::new(0)),
            visual_dirty_epoch: Arc::new(AtomicU64::new(0)),
            prewarmed_screen: Arc::new(Mutex::new(None)),
            prewarm_handle: Mutex::new(None),
            fast_warm_cancel: Mutex::new(None),
            bg_compact_handle: Mutex::new(None),
            bg_compact_settle_ms: AtomicU64::new(
                std::env::var("DIVE_BG_COMPACT_SETTLE_MS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(250),
            ),
            activity_sink: None,
            kv_metrics_sink: None,
            system_audio: None,
        }
    }

    fn effective_cfg(&self) -> EngineConfig {
        let mut c = self.cfg.clone();
        let mode = self.fast_route_mode();
        c.fast_route_mode = mode;
        c.fast_enabled = mode.uses_fast_router();
        if let Ok(g) = self.live_cfg.read() {
            c.kvmem_url = g.kvmem_url.clone();
            c.api_mode = g.api_mode;
            c.model = g.model.clone();
            c.api_key = g.api_key.clone();
            c.confirm_destructive = g.confirm_destructive;
            c.worker = g.worker.clone();
        }
        let th = self.thinking_settings();
        c.thinking_mode = th.mode;
        c.thinking_effort = th.effort;
        c.thinking_budget = th.budget;
        c.user_habits = self.user_habits();
        c
    }

    pub fn thinking_settings(&self) -> ThinkingSettings {
        self.live_thinking
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn set_thinking_settings(&self, settings: ThinkingSettings) {
        let normalized = settings.normalized();
        let mut g = self
            .live_thinking
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *g = normalized;
    }

    pub fn fast_route_mode(&self) -> FastRouteMode {
        FastRouteMode::from_u8(self.fast_route_mode.load(Ordering::Acquire))
    }

    /// Hot-switch the fast-router tier (`Slim` / `Direct` / `Full`) immediately for the
    /// next utterance. Clears stale `dive-fast` (and `dive-compact` when leaving `Full`)
    /// lane seed state without touching `dive-agent` / `dive-agent-anchor`.
    pub async fn set_fast_route_mode(&self, mode: FastRouteMode) -> FastRouteMode {
        let prev = FastRouteMode::from_u8(self.fast_route_mode.swap(mode.as_u8(), Ordering::AcqRel));
        if prev != mode {
            if let Some(tok) = self.fast_warm_cancel.lock().await.take() {
                tok.cancel();
            }
            self.kv.clear_lane_seed("fast").await;
            if !mode.allows_compact() {
                if let Some(h) = self.prewarm_handle.lock().await.take() {
                    h.abort();
                }
                self.kv.clear_lane_seed("compact").await;
                self.kv.clear_screen_anchor().await;
                let mut pw = self.prewarmed_screen.lock().await;
                if pw
                    .as_ref()
                    .is_some_and(|(_, s)| s.prefilled_compact && !s.agent_prefilled)
                {
                    *pw = None;
                }
            }
        }
        prev
    }

    /// Warm ONLY the active `dive-fast` lane policy (no-op in `Direct` mode, never
    /// touches `dive-agent` / `dive-agent-anchor`).
    pub async fn warm_fast_lane(&self) {
        let cfg = self.effective_cfg();
        let mode_snapshot = cfg.effective_fast_route_mode();
        let cancel = CancellationToken::new();
        {
            let mut slot = self.fast_warm_cancel.lock().await;
            if let Some(old) = slot.replace(cancel.clone()) {
                old.cancel();
            }
        }
        warm_fast(&self.kv, &cfg, cancel).await;
        if self.fast_route_mode() != mode_snapshot {
            self.kv.clear_lane_seed("fast").await;
        }
    }

    pub fn confirm_destructive(&self) -> bool {
        self.live_cfg
            .read()
            .map(|g| g.confirm_destructive)
            .unwrap_or(self.cfg.confirm_destructive)
    }

    pub fn set_confirm_destructive(&self, enabled: bool) {
        if let Ok(mut g) = self.live_cfg.write() {
            g.confirm_destructive = enabled;
        }
    }

    pub fn current_kvmem_url(&self) -> String {
        self.live_cfg
            .read()
            .map(|g| g.kvmem_url.clone())
            .unwrap_or_else(|_| self.cfg.kvmem_url.clone())
    }

    pub fn current_api_mode(&self) -> LlmApiMode {
        self.live_cfg
            .read()
            .map(|g| g.api_mode)
            .unwrap_or(self.cfg.api_mode)
    }

    pub fn current_model(&self) -> String {
        self.live_cfg
            .read()
            .map(|g| g.model.clone())
            .unwrap_or_else(|_| self.cfg.model.clone())
    }

    pub fn has_api_key(&self) -> bool {
        self.kv.has_api_key()
    }

    /// Hot-reconfigure endpoint URL, model name, and optional API key without restarting.
    pub async fn reconfigure_endpoint(
        &self,
        kvmem_url: Option<String>,
        model: Option<String>,
        api_key: Option<Option<String>>,
    ) {
        self.reconfigure_endpoint_with_mode(kvmem_url, model, api_key, None)
            .await;
    }

    /// Hot-reconfigure endpoint URL, model name, optional API key, and optional wire protocol.
    pub async fn reconfigure_endpoint_with_mode(
        &self,
        kvmem_url: Option<String>,
        model: Option<String>,
        api_key: Option<Option<String>>,
        api_mode: Option<LlmApiMode>,
    ) {
        let (next_url, next_key, next_mode) = {
            let mut g = self.live_cfg.write().unwrap_or_else(|e| e.into_inner());
            if let Some(url) = kvmem_url {
                let norm = url.trim().trim_end_matches('/').to_string();
                if !norm.is_empty() {
                    g.kvmem_url = norm;
                }
            }
            if let Some(mode) = api_mode {
                g.api_mode = mode;
            }
            if let Some(m) = model {
                let norm = m.trim().to_string();
                if !norm.is_empty() {
                    g.model = norm;
                }
            }
            if let Some(k_opt) = api_key {
                g.api_key = k_opt
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
            }
            (g.kvmem_url.clone(), g.api_key.clone(), g.api_mode)
        };
        *self.prewarmed_screen.lock().await = None;
        self.kv
            .reconfigure_with_mode(next_url, next_key, Some(next_mode))
            .await;
    }

    pub fn with_activity_sink(mut self, sink: ActivitySink) -> Self {
        self.activity_sink = Some(sink);
        self
    }

    pub fn with_kv_metrics_sink(mut self, sink: KvMetricsSink) -> Self {
        self.kv_metrics_sink = Some(sink);
        self
    }

    pub fn with_system_audio(mut self, provider: Arc<dyn SystemAudioProvider>) -> Self {
        if let Ok(mut g) = self.agent.try_lock() {
            g.set_system_audio(Some(provider.clone()));
        }
        self.system_audio = Some(provider);
        self
    }

    pub async fn set_worker_completion_sink(&self, sink: WorkerCompletionSink) {
        self.workers.set_completion_sink(sink).await;
    }

    pub fn set_async_worker(&self, enabled: bool) {
        self.async_worker.store(enabled, Ordering::Release);
    }

    pub fn async_worker_enabled(&self) -> bool {
        self.async_worker.load(Ordering::Acquire)
    }

    pub async fn worker_jobs(&self) -> Vec<BackgroundJobInfo> {
        self.workers.list_jobs().await
    }

    pub async fn running_workers_count(&self) -> usize {
        self.workers.running_count().await
    }

    pub async fn await_workers(&self, timeout: Duration) -> Vec<BackgroundJobInfo> {
        self.workers.await_all(timeout).await
    }

    pub async fn cancel_workers(&self, job_id: Option<&str>) -> Vec<String> {
        self.workers.cancel_job(job_id, &self.kv).await
    }

    pub fn worker_sessions(&self) -> Vec<crate::planner::worker::PersistedWorkerSession> {
        self.workers.list_persisted_sessions()
    }

    pub fn reset_worker_sessions(&self, workdir_filter: Option<&str>) -> usize {
        self.workers.reset_persisted_sessions(workdir_filter)
    }

    pub fn current_worker_config(&self) -> Option<crate::types::WorkerConfig> {
        self.live_cfg
            .read()
            .map(|g| g.worker.clone())
            .unwrap_or_else(|_| self.cfg.worker.clone())
    }

    /// Hot-switch the external slow-brain worker configuration without restarting KV-Dive.
    /// Clears cached agent tool prefixes when toggling worker presence and lazily starts the
    /// loopback priority proxy + `:18201/mcp` desktop bridge when enabling a slow brain.
    pub async fn set_worker_config(
        &self,
        worker: Option<crate::types::WorkerConfig>,
    ) -> Option<String> {
        let prev_enabled = self.current_worker_config().is_some();
        let next_enabled = worker.is_some();
        if let Ok(mut g) = self.live_cfg.write() {
            g.worker = worker;
        }
        if prev_enabled != next_enabled {
            self.kv.clear_lane_seed("agent").await;
            self.kv.clear_agent_anchor().await;
        }
        if next_enabled {
            self.ensure_worker_proxy().await
        } else {
            None
        }
    }

    /// Record a completed/stalled/failed background worker outcome into shared session memory
    /// so subsequent voice/text follow-ups know what happened and which files were created.
    pub async fn record_worker_outcome_in_memory(
        &self,
        ev: &crate::planner::worker::WorkerCompletionEvent,
    ) {
        let mut mem = self.memory.lock().await;
        let turn_id = mem.next_turn_id();
        for p in &ev.outcome.created_files {
            mem.observe_path(
                p,
                EntityKind::WorkerOutput,
                None,
                EntityStatus::Produced,
                turn_id,
            );
        }
        if let Some(ref opened) = ev.outcome.opened_file {
            mem.observe_path(
                opened,
                EntityKind::WorkerOutput,
                None,
                EntityStatus::Open,
                turn_id,
            );
            self.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
        }
        let status = if ev.outcome.cancelled {
            "cancelled"
        } else if ev.outcome.stalled {
            "stalled"
        } else if ev.outcome.timed_out {
            "timed_out"
        } else if ev.outcome.ok {
            "completed"
        } else {
            "failed"
        };
        let note = format!(
            "worker {} {} ({:.1}s): {}",
            ev.job_id,
            status,
            ev.outcome.elapsed_ms as f64 / 1000.0,
            ev.outcome
                .stall_reason
                .as_deref()
                .unwrap_or(ev.outcome.summary.trim())
                .chars()
                .take(180)
                .collect::<String>()
        );
        mem.record_episode(
            turn_id,
            &ev.task_preview,
            "worker",
            None,
            None,
            vec![note],
            &ev.outcome.summary,
        );
    }

    /// Start (idempotently) the loopback priority proxy for external slow-brain CLI workers
    /// so foreground voice/GUI turns strictly preempt background worker LLM requests, AND
    /// expose an authenticated Streamable HTTP MCP bridge (`POST /mcp`) sharing live desktop
    /// eyes/hands with the slow brain under `ForegroundGate` protection.
    pub async fn ensure_worker_proxy(&self) -> Option<String> {
        let worker_cfg = self.current_worker_config()?;
        let mut guard = self.worker_proxy.lock().await;
        if let Some(ref existing) = *guard {
            return Some(existing.base_url());
        }
        let workers_weak = Arc::downgrade(&self.workers);
        let mem_weak = Arc::downgrade(&self.memory);
        let dirty_flag = Arc::clone(&self.pending_visual_dirty);
        let dirty_epoch = Arc::clone(&self.visual_dirty_epoch);
        let mcp_bridge: Arc<dyn crate::planner::worker_proxy::McpRpcDispatcher> =
            Arc::new(crate::mcp::McpServer::new_worker_bridge(
            Arc::clone(&self.backend),
            self.effective_cfg(),
            Arc::clone(&self.foreground_gate),
            Some(Arc::new(move |ev: crate::mcp::WorkerMcpEvent| {
                if let Some(w) = workers_weak.upgrade() {
                    w.note_active_desktop_tool(&ev.detail, ev.ok, ev.mutating);
                }
                if ev.mutating || ev.opened_path.is_some() {
                    merge_visual_dirty_atomic(
                        &dirty_flag,
                        &dirty_epoch,
                        VisualDirtyReason::ExternalScreenChange,
                    );
                }
                if let Some(path) = ev.opened_path {
                    if let Some(m) = mem_weak.upgrade() {
                        if let Ok(rt) = tokio::runtime::Handle::try_current() {
                            rt.spawn(async move {
                                let mut g = m.lock().await;
                                let tid = g.current_turn_id().max(1);
                                g.observe_path(
                                    &path,
                                    EntityKind::WorkerOutput,
                                    None,
                                    EntityStatus::Open,
                                    tid,
                                );
                            });
                        }
                    }
                }
            })),
        ));
        match WorkerPriorityProxy::start_with_mcp(
            self.current_kvmem_url(),
            worker_cfg.proxy_port,
            Arc::clone(&self.foreground_gate),
            Some(mcp_bridge),
        )
        .await
        {
            Ok(proxy) => {
                let base_url = proxy.base_url();
                self.workers
                    .set_proxy_base_url(Some(base_url.clone()))
                    .await;
                if let (Some(mcp_url), Some(mcp_tok)) = (proxy.mcp_url(), proxy.mcp_token()) {
                    self.workers
                        .set_mcp_bridge(Some((mcp_url, mcp_tok.to_string())))
                        .await;
                }
                *guard = Some(proxy);
                Some(base_url)
            }
            Err(e) => {
                tracing::warn!("failed to start worker priority proxy: {}", e);
                None
            }
        }
    }

    pub async fn worker_mcp_bridge_url(&self) -> Option<String> {
        self.worker_proxy
            .lock()
            .await
            .as_ref()
            .and_then(|p| p.mcp_url())
    }

    pub async fn worker_proxy_url(&self) -> Option<String> {
        self.worker_proxy
            .lock()
            .await
            .as_ref()
            .map(|p| p.base_url())
    }

    pub async fn worker_proxy_stats(&self) -> Option<WorkerProxyStats> {
        self.worker_proxy.lock().await.as_ref().map(|p| p.stats())
    }

    pub async fn is_worker_proxy_yielding(&self) -> bool {
        self.worker_proxy
            .lock()
            .await
            .as_ref()
            .map(|p| p.is_yielding())
            .unwrap_or(false)
    }

    pub fn clear_speech_active(&self) {
        self.foreground_gate.clear_speech_active();
    }

    pub fn config(&self) -> &EngineConfig {
        &self.cfg
    }

    pub fn kv(&self) -> &KvMemClient {
        &self.kv
    }

    pub async fn capabilities(&self) -> ServerCapabilities {
        self.kv.probe_capabilities().await
    }

    pub async fn is_busy(&self) -> bool {
        self.active_turn.lock().await.is_some()
    }

    pub fn set_soft_hold(&self, hold: bool) {
        let prev = self.soft_hold.swap(hold, Ordering::AcqRel);
        if hold || prev != hold {
            self.soft_hold_epoch.fetch_add(1, Ordering::AcqRel);
        }
        if !hold {
            self.soft_hold_notify.notify_waiters();
        }
    }

    pub fn is_soft_held(&self) -> bool {
        self.soft_hold.load(Ordering::Acquire)
    }

    pub fn soft_hold_epoch(&self) -> u64 {
        self.soft_hold_epoch.load(Ordering::Acquire)
    }

    /// Lock-free signal that earlier screenshots in `AgentSession` history may be stale.
    /// Safe to call from physical takeover / emergency-stop hot paths without waiting on
    /// `AgentSession`'s async mutex so interrupt latency stays 0-2 ms.
    pub fn mark_visual_dirty(&self, reason: VisualDirtyReason) {
        merge_visual_dirty_atomic(&self.pending_visual_dirty, &self.visual_dirty_epoch, reason);
    }

    /// Inspect any queued visual-dirty reason without clearing it.
    pub fn pending_visual_dirty(&self) -> Option<VisualDirtyReason> {
        VisualDirtyReason::from_u8(self.pending_visual_dirty.load(Ordering::Acquire))
    }

    /// Atomically drain any queued visual-dirty reason.
    pub fn take_pending_visual_dirty(&self) -> Option<VisualDirtyReason> {
        VisualDirtyReason::from_u8(self.pending_visual_dirty.swap(0, Ordering::AcqRel))
    }

    /// Inspect the agent session's current `visual_dirty` state.
    pub async fn agent_visual_dirty(&self) -> Option<VisualDirtyReason> {
        self.agent.lock().await.visual_dirty()
    }

    pub async fn active_actions_count(&self) -> usize {
        self.active_turn
            .lock()
            .await
            .as_ref()
            .map(|(_, t)| t.actions_count())
            .unwrap_or(0)
    }

    /// Classify streaming ASR `PreviewText` while a turn is active:
    /// - Explicit short stop words (`停`, `停下`, `算了`, `stop`, ...) immediately interrupt.
    /// - Pure backchannels (`嗯`, `好的`, `ok`, ...) release soft-hold without interrupting.
    /// - Steer/correction prefixes (`不对`, `改成`, ...) hold action dispatch pending final text.
    pub async fn on_preview_text(&self, text: &str) -> PreviewAction {
        let trimmed = text.trim();
        if trimmed.is_empty() || !self.is_busy().await {
            return PreviewAction::Ignore;
        }
        if is_fast_cancel_text(trimmed) {
            let _ = self.interrupt("preview_cancel").await;
            return PreviewAction::Cancel;
        }
        if is_backchannel_text(trimmed) {
            self.set_soft_hold(false);
            return PreviewAction::Resume;
        }
        if is_steer_prefix_text(trimmed) || trimmed.chars().count() >= 4 {
            self.set_soft_hold(true);
            return PreviewAction::SoftHold;
        }
        PreviewAction::Ignore
    }

    pub async fn warm(&self) -> u64 {
        let t0 = Instant::now();
        let cfg = self.effective_cfg();
        let mode_snapshot = cfg.effective_fast_route_mode();
        let _ = self.ensure_worker_proxy().await;
        let (_caps, loopback_refused) = self.kv.probe_capabilities_checked().await;
        // When a local loopback port explicitly refuses TCP connection (e.g. zero-GPU user
        // launching KV-Dive before starting local KVMem or configuring a cloud preset), skip
        // redundant lane prewarms instead of burning 25-40s of Windows TCP SYN retries.
        if loopback_refused {
            return t0.elapsed().as_millis() as u64;
        }
        let fast_cancel = CancellationToken::new();
        {
            let mut slot = self.fast_warm_cancel.lock().await;
            if let Some(old) = slot.replace(fast_cancel.clone()) {
                old.cancel();
            }
        }
        warm_fast(&self.kv, &cfg, fast_cancel).await;
        if self.fast_route_mode() != mode_snapshot {
            self.kv.clear_lane_seed("fast").await;
        }
        let cancel = CancellationToken::new();
        warm_compact(&self.kv, &cfg, cancel.clone()).await;
        if !self.fast_route_mode().allows_compact() {
            self.kv.clear_lane_seed("compact").await;
        }
        AgentSession::warm(&self.kv, &cfg, cancel).await;
        t0.elapsed().as_millis() as u64
    }

    /// Triggered on `SpeechStart` (or explicit duplex pre-warm): captures the
    /// active window's UIA/AT-SPI2 projection (or weak-UIA screenshot) and fires
    /// preemptible zero-decode `prefill_only` / `vision/preencode` while the user speaks.
    pub async fn on_speech_start(&self) -> bool {
        self.foreground_gate
            .mark_speech_active(Duration::from_secs(6));
        if !self.cfg.screen_prewarm {
            return false;
        }
        if self.active_turn.lock().await.is_some() {
            return false;
        }
        let caps = self.kv.probe_capabilities().await;
        if !caps.prefill_only && !caps.vision_preencode {
            return false;
        }
        let backend = self.backend.clone();
        let kv = self.kv.clone();
        let cfg = self.effective_cfg();
        let slot = self.prewarmed_screen.clone();
        let dirty_epoch = Arc::clone(&self.visual_dirty_epoch);
        let epoch_before = dirty_epoch.load(Ordering::Acquire);
        let include_vision = cfg.visual_enabled && caps.vision_supported();
        let agent_sys = AgentSession::system_prompt(&cfg, include_vision);
        let agent_tools = agent_tools_schema_full(
            cfg.worker.is_some(),
            include_vision,
            cfg.shell_actions,
            cfg.folder_actions,
            self.system_audio.is_some(),
        );
        if let Some(old) = self.prewarm_handle.lock().await.take() {
            old.abort();
        }
        let handle = tokio::spawn(async move {
            if let Ok(rows) = backend.list_windows(false, false).await {
                if let Some(win) = rows
                    .iter()
                    .find(|w| w.active && !w.min && !w.is_self_window())
                    .cloned()
                {
                    let others: Vec<WindowInfo> = rows
                        .into_iter()
                        .filter(|w| w.id != win.id && !w.min && !w.is_self_window())
                        .take(5)
                        .collect();
                    if let Some(pw) = prefill_active_screen(
                        backend.as_ref(),
                        &kv,
                        &cfg,
                        &win,
                        &others,
                        &agent_sys,
                        agent_tools,
                    )
                    .await
                    {
                        if dirty_epoch.load(Ordering::Acquire) == epoch_before {
                            *slot.lock().await = Some((epoch_before, pw));
                        }
                    }
                }
            }
        });
        *self.prewarm_handle.lock().await = Some(handle);
        true
    }

    /// Wait for any in-flight `on_speech_start` speculative prefill (used in
    /// deterministic benchmarks to measure the warm-after-speech TTFA path).
    pub async fn await_speech_prefill(&self) -> bool {
        if let Some(h) = self.prewarm_handle.lock().await.take() {
            let _ = h.await;
        }
        self.prewarmed_screen.lock().await.is_some()
    }

    /// Wait for any in-flight post-turn background compaction task to finish
    /// (used in deterministic tests and diagnostics).
    pub async fn await_bg_compaction(&self) {
        let h = self.bg_compact_handle.lock().await.take();
        if let Some(h) = h {
            let _ = h.await;
        }
    }

    pub async fn agent_active_lane(&self) -> AgentSlot {
        self.agent.lock().await.active_lane()
    }

    pub async fn set_compaction_overrides(&self, overrides: CompactionEnvOverrides) {
        self.agent.lock().await.set_compaction_overrides(overrides);
    }

    pub fn set_bg_compact_settle_ms(&self, ms: u64) {
        self.bg_compact_settle_ms.store(ms, Ordering::Release);
    }

    /// Post-turn lock-free background compaction hook: runs AFTER the turn reply is
    /// already produced (zero latency added to user reply). If Soft Watermark or real
    /// idle rollover ratio (default 85% of `effective_max_context`) is exceeded and the
    /// server supports `prefill_only`, compacts a snapshot outside the `AgentSession`
    /// mutex, prefills the standby alternate lane (`dive-agent-a` or `dive-agent-b`)
    /// with `kv_priority: "background"`, and CAS-commits ONLY if `turn_seq` is unchanged
    /// and prefill succeeded cleanly. On backends without `prefill_only`, falls back to
    /// synchronous idle compaction strictly once real `prompt_tokens >= idle_rollover_tokens`.
    async fn maybe_schedule_post_turn_bg_compaction(&self, cfg: &EngineConfig) {
        let caps = self.kv.capabilities().await;
        if !cfg.kvcache_enabled
            || !self.kv.enabled()
            || !self.kv.api_mode().supports_kvmem_extensions()
            || !caps.prefill_only
        {
            let rolled = {
                let mut session = self.agent.lock().await;
                session.maybe_sync_idle_rollover(&caps)
            };
            if let Some((before, after, prompt_tokens, threshold)) = rolled {
                tracing::info!(
                    "post-turn sync idle rollover compacted history (prompt_tokens={}/{}, msgs {} -> {}, est_tokens {} -> {}, images {} -> {})",
                    prompt_tokens,
                    threshold,
                    before.messages,
                    after.messages,
                    before.est_tokens,
                    after.est_tokens,
                    before.live_images,
                    after.live_images
                );
            }
            return;
        }
        let plan = {
            let mut session = self.agent.lock().await;
            session.prepare_post_turn_bg_compaction(&caps)
        };
        let Some(plan) = plan else {
            return;
        };
        let mut draft_history = plan.raw_history.clone();
        sanitize_history_vec(&mut draft_history);
        if draft_history.is_empty()
            || !compaction_has_meaningful_reduction(&plan.raw_history, &draft_history)
        {
            tracing::debug!(
                "post-turn background compaction skipped (seq={}, trigger={}, no meaningful reduction)",
                plan.captured_seq,
                plan.trigger
            );
            return;
        }
        let after_stats = HistoryStats::measure(&draft_history);
        let include_vision = cfg.visual_enabled && caps.vision_supported();
        let sys = AgentSession::system_prompt(cfg, include_vision);
        let tools = agent_tools_schema_full(
            cfg.worker.is_some(),
            include_vision,
            cfg.shell_actions,
            cfg.folder_actions,
            self.system_audio.is_some(),
        );
        let model = cfg.model.clone();
        let enable_thinking =
            cfg.thinking_settings().normalized().mode == crate::types::ThinkingMode::On;
        let settle_ms = self.bg_compact_settle_ms.load(Ordering::Acquire);
        let bg_cancel = self.kv.begin_bg_compact().await;
        let kv = self.kv.clone();
        let agent = Arc::clone(&self.agent);
        let handle = tokio::spawn(async move {
            if settle_ms > 0 {
                tokio::select! {
                    _ = bg_cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(settle_ms)) => {}
                }
            }
            if bg_cancel.is_cancelled() {
                return;
            }
            match kv
                .prefill_compacted_agent_lane_with_thinking(
                    plan.standby_lane.lane_name(),
                    &model,
                    &sys,
                    tools,
                    draft_history.clone(),
                    enable_thinking,
                    bg_cancel.clone(),
                )
                .await
            {
                Ok(res) if res.is_ok() => {
                    if bg_cancel.is_cancelled() {
                        tracing::debug!(
                            "post-turn background compaction discarded after cancel (seq={})",
                            plan.captured_seq
                        );
                        return;
                    }
                    let committed = {
                        let mut session = agent.lock().await;
                        session.commit_post_turn_bg_compaction(
                            plan.captured_seq,
                            plan.standby_lane,
                            draft_history,
                        )
                    };
                    if committed {
                        tracing::info!(
                            "post-turn background compaction CAS committed -> {} (seq={}, trigger={}, last_prompt_tokens={}/{}, msgs {} -> {}, est_tokens {} -> {}, images {} -> {}, prefill_prompt_tokens={}, cached_tokens={}, prefill_ms={})",
                            plan.standby_lane.cache_key(),
                            plan.captured_seq,
                            plan.trigger,
                            plan.prompt_tokens,
                            plan.idle_rollover_tokens,
                            plan.before_stats.messages,
                            after_stats.messages,
                            plan.before_stats.est_tokens,
                            after_stats.est_tokens,
                            plan.before_stats.live_images,
                            after_stats.live_images,
                            res.prompt_tokens,
                            res.cached_tokens,
                            res.prefill_ms
                        );
                    } else {
                        tracing::debug!(
                            "post-turn background compaction CAS aborted due to newer turn (captured_seq={})",
                            plan.captured_seq
                        );
                    }
                }
                Ok(res) => {
                    tracing::debug!(
                        "post-turn background compaction not committed (seq={}, status={}, preempted={})",
                        plan.captured_seq,
                        res.status,
                        res.preempted
                    );
                }
                Err(e) => {
                    tracing::debug!(
                        "post-turn background compaction failed (seq={}): {}",
                        plan.captured_seq,
                        e
                    );
                }
            }
        });
        if let Some(prev) = self.bg_compact_handle.lock().await.replace(handle) {
            prev.abort();
        }
    }

    async fn snapshot_fast_memory(&self) -> Option<serde_json::Value> {
        self.memory.lock().await.render_for_fast()
    }

    async fn snapshot_planner_memory(&self) -> Option<String> {
        self.memory.lock().await.render_for_planner()
    }

    /// Millisecond barge-in / foreground interrupt: cancels KV-Dive's own active turn
    /// and speculative prefill (`scope="fast"`) without aborting concurrent external
    /// tenants sharing the GPU (such as slow-brain workers or an open Web UI session).
    pub async fn interrupt(&self, reason: &str) -> u64 {
        let t0 = Instant::now();
        self.foreground_gate.clear_speech_active();
        let interrupted_turn = {
            let mut slot = self.active_turn.lock().await;
            let taken = slot.take();
            if let Some((ref tok, _)) = taken {
                self.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                tok.cancel();
            }
            taken
        };
        // Release soft-hold ONLY after cancelling the active turn token so any task parked in
        // `gate_action` / `confirm_foreground_and_gate` observes cancellation immediately upon
        // wakeup instead of resuming and dispatching input.
        self.set_soft_hold(false);
        if let Some(h) = self.prewarm_handle.lock().await.take() {
            h.abort();
        }
        *self.prewarmed_screen.lock().await = None;
        let _ = self.kv.interrupt_server("fast", reason).await;
        if interrupted_turn.is_some() && self.active_turn.lock().await.is_none() {
            self.kv.set_steering(false).await;
        }
        // Read the interrupted turn's own telemetry rather than the shared slot, which may
        // already be cleared or replaced by a newer turn after awaiting `interrupt_server`.
        let receipts = interrupted_turn
            .as_ref()
            .map(|(_, tel)| tel.actions_count())
            .unwrap_or(0);
        let mut tr = self.tracker.lock().await;
        tr.set_active_receipts(receipts);
        tr.interrupt();
        t0.elapsed().as_millis() as u64
    }

    pub async fn pause(&self) {
        let _ = self.interrupt("pause").await;
    }

    /// Explicit user stop ("停"/"停止"): interrupts KV-Dive's foreground turn AND clears
    /// agent conversation history & session memory so the stopped task does not leak into
    /// future requests. Use `interrupt(...)` for mid-task steer to preserve context.
    pub async fn stop_and_reset(&self, reason: &str) -> u64 {
        let ms = self.interrupt(reason).await;
        self.agent.lock().await.reset();
        self.pending_visual_dirty.store(0, Ordering::Release);
        self.memory.lock().await.clear();
        ms
    }

    /// Global emergency stop or shutdown (`Alt+Shift+S` / quit): stops foreground turn,
    /// clears history, cancels all running background slow-brain workers, AND broadcasts
    /// `scope="all"` to KVMem to halt every in-flight generation immediately.
    pub async fn stop_and_reset_all(&self, reason: &str) -> u64 {
        let ms = self.stop_and_reset(reason).await;
        let _ = self.workers.cancel_job(None, &self.kv).await;
        let _ = self.kv.interrupt_server("all", reason).await;
        ms
    }

    pub async fn reset_session(&self) {
        if let Some((tok, _)) = self.active_turn.lock().await.take() {
            tok.cancel();
        }
        self.set_soft_hold(false);
        self.kv.set_steering(false).await;
        self.kv.cancel_background().await;
        if let Some(h) = self.bg_compact_handle.lock().await.take() {
            h.abort();
        }
        self.agent.lock().await.reset();
        self.pending_visual_dirty.store(0, Ordering::Release);
        self.memory.lock().await.clear();
        self.tracker.lock().await.clear();
        *self.prewarmed_screen.lock().await = None;
        self.kv.clear_screen_anchor().await;
        self.kv.clear_agent_anchor().await;
    }

    pub async fn run(&self, spoken: &str) -> TurnOutcome {
        self.run_inner(spoken, None).await
    }

    /// Collect dynamic runtime `ScreenVocab` from active/visible window titles, visible
    /// UIA/AT-SPI control labels (reusing any prewarmed snapshot at zero extra latency),
    /// session memory entities, and workspace filenames.
    pub async fn collect_screen_vocab(&self) -> crate::asr_repair::ScreenVocab {
        let windows = tokio::time::timeout(
            Duration::from_millis(150),
            self.backend.list_windows(false, false),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();

        let active_win = windows
            .iter()
            .find(|w| w.active && !w.min && !w.is_self_window())
            .cloned();

        let cached_snap = {
            let pw = self.prewarmed_screen.lock().await;
            pw.as_ref().and_then(|(_, s)| {
                let matches_active = active_win
                    .as_ref()
                    .map(|w| w.id == s.window_id)
                    .unwrap_or(true);
                (matches_active && s.prefilled_at.elapsed() <= Duration::from_secs(15))
                    .then(|| s.snap.clone())
            })
        };

        let uia_snap = match (cached_snap, active_win.as_ref()) {
            (Some(snap), _) => Some(snap),
            (None, Some(win)) => tokio::time::timeout(
                Duration::from_millis(120),
                self.backend.read_uia(win, 120, 24, false),
            )
            .await
            .ok()
            .and_then(|r| r.ok()),
            (None, None) => None,
        };

        let mut mem_terms: Vec<String> = {
            let mem = self.memory.lock().await;
            mem.entities()
                .iter()
                .take(16)
                .map(|e| e.label.clone())
                .collect()
        };
        if let Ok(hw) = self.asr_hotwords.read() {
            mem_terms.extend(hw.iter().cloned());
        }

        let cur_worker = self.current_worker_config();
        let ws_dir = crate::planner::worker::default_workspace_dir(cur_worker.as_ref());
        let ws_opt = ws_dir.is_dir().then_some(ws_dir);

        crate::asr_repair::ScreenVocab::from_runtime_sources(
            &windows,
            uia_snap.as_ref(),
            ws_opt.as_deref(),
            &mem_terms,
        )
    }

    /// Update custom domain/user ASR hotwords merged into live screen-context repair (`ScreenVocab.extra_terms`).
    pub fn set_asr_hotwords(&self, terms: Vec<String>) {
        if let Ok(mut g) = self.asr_hotwords.write() {
            *g = terms;
        }
    }

    pub fn asr_hotwords(&self) -> Vec<String> {
        self.asr_hotwords
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Update local user preferences/habits injected into the agent system prompt when non-empty.
    pub fn set_user_habits(&self, habits: Vec<String>) {
        if let Ok(mut g) = self.user_habits.write() {
            *g = habits;
        }
    }

    pub fn user_habits(&self) -> Vec<String> {
        self.user_habits
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Repair a raw voice ASR transcript against live desktop & workspace context with zero
    /// LLM latency (`DIVE_ASR_REPAIR=0` opts out).
    pub async fn repair_asr_with_screen_context(
        &self,
        raw: &str,
    ) -> crate::asr_repair::AsrRepairOutcome {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !crate::asr_repair::asr_repair_enabled_from_env() {
            return crate::asr_repair::AsrRepairOutcome {
                raw: trimmed.to_string(),
                repaired: trimmed.to_string(),
                planner_text: trimmed.to_string(),
                stripped_fillers: Vec::new(),
                token_repairs: Vec::new(),
                context_hints: Vec::new(),
            };
        }
        let vocab = self.collect_screen_vocab().await;
        crate::asr_repair::repair_transcript(trimmed, &vocab)
    }

    /// Run one foreground turn with a microphone WAV attached directly to the
    /// OpenAI-compatible Omni request. The ordinary text-only entry point above
    /// remains unchanged for every existing model and caller.
    pub async fn run_with_audio(&self, spoken: &str, wav: &[u8]) -> TurnOutcome {
        let raw_b64 = base64::engine::general_purpose::STANDARD.encode(wav);
        self.run_inner(spoken, Some(raw_b64)).await
    }

    async fn run_inner(&self, spoken: &str, audio_data_url: Option<String>) -> TurnOutcome {
        let t0 = Instant::now();
        let audio_prompt = "Follow the user's instruction in the attached microphone audio.";
        let raw = if spoken.trim().is_empty() && audio_data_url.is_some() {
            audio_prompt
        } else {
            spoken.trim()
        };
        if raw.is_empty() {
            return TurnOutcome {
                route: "empty".into(),
                turn_mode: "empty".into(),
                ..Default::default()
            };
        }

        let cfg = self.effective_cfg();
        let _ = self.ensure_worker_proxy().await;
        let _fg_permit = self.foreground_gate.enter_foreground();
        self.kv.begin_turn_stats().await;
        if let Some(ref fkv) = self.fast_kv {
            fkv.begin_turn_stats().await;
        }

        let classified = {
            let mut tr = self.tracker.lock().await;
            let c = tr.classify(raw);
            if matches!(c.mode, TurnMode::New | TurnMode::Steer | TurnMode::Followup) {
                tr.begin(raw);
            }
            c
        };

        if classified.mode == TurnMode::Backchannel {
            self.set_soft_hold(false);
            let stats = self.kv.take_turn_stats().await;
            return TurnOutcome {
                route: "backchannel".into(),
                elapsed_ms: t0.elapsed().as_millis() as u64,
                prompt_tokens: stats.prompt_tokens,
                cached_tokens: stats.cached_tokens,
                kv_evictions: stats.evictions,
                codesign_active: stats.codesign_active,
                turn_mode: classified.mode.as_str().into(),
                ..Default::default()
            };
        }

        let cancel_arc = Arc::new(CancellationToken::new());
        let cancel = (*cancel_arc).clone();
        let telemetry = Arc::new(TurnTelemetry::with_sinks_and_epoch(
            self.soft_hold.clone(),
            self.soft_hold_epoch.clone(),
            self.soft_hold_notify.clone(),
            self.activity_sink.clone(),
            self.kv_metrics_sink.clone(),
        ));
        let was_active = {
            let mut slot = self.active_turn.lock().await;
            if let Some((old, _)) = slot.replace((cancel_arc.clone(), telemetry.clone())) {
                self.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
                old.cancel();
                true
            } else {
                false
            }
        };
        // Release soft-hold ONLY after atomically publishing the new turn and cancelling any
        // superseded turn token so a held prior paste/Enter cannot wake and dispatch before
        // cancellation is visible.
        self.set_soft_hold(false);
        self.kv.cancel_background().await;
        let is_steer = classified.mode == TurnMode::Steer || was_active;
        self.kv.set_steering(is_steer).await;
        if was_active {
            if let Some(h) = self.prewarm_handle.lock().await.take() {
                h.abort();
            }
            *self.prewarmed_screen.lock().await = None;
            let _ = self.kv.interrupt_server("fast", "steer_override").await;
        }

        let turn_id = self.memory.lock().await.next_turn_id();

        // Auto-focus explicitly mentioned target window or step aside from self window,
        // observe the desktop snapshot into SessionMemory, and reuse the snapshot in
        // `route_fast_with_rows` when focus did not change.
        let mut cached_rows = None;
        let mut before_focus: Option<String> = None;
        if let Ok(rows) = self.backend.list_windows(false, false).await {
            before_focus = describe_focus(&rows);
            self.memory.lock().await.observe_windows(&rows, turn_id);
            if let Some(resolved) = resolve_target_window(&rows, raw, &self.cfg.defaults) {
                if telemetry.gate_action(&cancel).await {
                    let t = resolved.window.title.chars().take(24).collect::<String>();
                    telemetry.action(format!("切换至窗口 · {}", t));
                    let _ = self
                        .backend
                        .window_action(&resolved.window, WindowAction::Focus)
                        .await;
                    // Only mark visual dirty when switching to a genuinely different target window
                    // (`mention` / `default:*`); stepping aside from KV-Dive's own HUD/Spotlight/CLI
                    // (`behind`) simply returns focus to the existing desktop target.
                    if resolved.reason != "behind" {
                        self.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
                        *self.prewarmed_screen.lock().await = None;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            } else {
                cached_rows = Some(rows);
            }
        }

        telemetry.thinking("理解指令，规划执行路径…");

        let fast_text = if classified.mode == TurnMode::Followup {
            classified.prompt.as_str()
        } else {
            raw
        };
        let fast_mode = cfg.effective_fast_route_mode();
        // Active multi-turn agent continuation bypass: when the unified agent already holds
        // live conversation history on GPU (`dive-agent-live`) and the user sends a substantive
        // steer/follow-up (>28 chars), go straight into `agent` without parking `dive-agent-live`
        // for a redundant `dive-fast -> delegate` hop.
        let active_agent_followup = fast_mode.uses_fast_router()
            && matches!(classified.mode, TurnMode::Steer | TurnMode::Followup)
            && raw.chars().count() > 28
            && self.agent.lock().await.has_history();
        let read_only_policy = crate::policy::SecurityPolicy::from_env().read_only_mode;
        let fast_res =
            if !fast_mode.uses_fast_router() || active_agent_followup || read_only_policy {
            let rows = match cached_rows {
                Some(r) => r,
                None => self
                    .backend
                    .list_windows(false, false)
                    .await
                    .unwrap_or_default(),
            };
            let focused = rows.iter().find(|w| w.active && !w.min).cloned();
            let others: Vec<WindowInfo> = rows
                .iter()
                .filter(|w| !w.active && !w.min)
                .take(5)
                .cloned()
                .collect();
            FastOutcome::Delegate {
                route: if !fast_mode.uses_fast_router() {
                    "direct".into()
                } else {
                    "delegate".into()
                },
                focused,
                others,
            }
        } else {
            let fast_memory = self.snapshot_fast_memory().await;
            route_fast_with_rows(
                self.backend.as_ref(),
                &self.kv,
                &cfg,
                fast_text,
                cached_rows,
                fast_memory.as_ref(),
                audio_data_url.as_deref(),
                &telemetry,
                cancel.clone(),
            )
            .await
        };

        let mut prewarm_hit = false;
        let mut outcome = match fast_res {
            FastOutcome::Done {
                route,
                reply,
                verify,
                file_result,
            } => {
                if is_screen_changing_fast_route(&route)
                    && (!cancel.is_cancelled() || telemetry.actions_count() > 0)
                    && (route != "desktop" || telemetry.actions_count() > 0)
                {
                    self.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
                    *self.prewarmed_screen.lock().await = None;
                }
                TurnOutcome {
                    reply,
                    route,
                    verify,
                    file_result,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                    cancelled: cancel.is_cancelled(),
                    turn_mode: classified.mode.as_str().into(),
                    ..Default::default()
                }
            }
            FastOutcome::Controls { window } => {
                let cur_dirty_epoch = self.visual_dirty_epoch.load(Ordering::Acquire);
                let prewarmed = self.prewarmed_screen.lock().await.take().and_then(|(ep, pw)| {
                    (ep == cur_dirty_epoch
                        && pw.window_id == window.id
                        && pw.window_title == window.title
                        && pw.prefilled_at.elapsed() <= Duration::from_secs(15))
                    .then_some(pw)
                });
                prewarm_hit = prewarmed
                    .as_ref()
                    .map(|p| p.prefilled_compact || p.vision_preencoded)
                    .unwrap_or(false);
                let compact_task =
                    if matches!(classified.mode, TurnMode::Steer | TurnMode::Followup) {
                        classified.prompt.as_str()
                    } else {
                        raw
                    };
                let compact_memory = self.snapshot_planner_memory().await;
                match run_compact_loop(
                    self.backend.as_ref(),
                    &self.kv,
                    &cfg,
                    &window,
                    compact_task,
                    prewarmed,
                    compact_memory.as_deref(),
                    audio_data_url.as_deref(),
                    &telemetry,
                    cancel.clone(),
                )
                .await
                {
                    CompactOutcome::Completed {
                        reply,
                        verify,
                        compact_calls,
                        compact_final_hits,
                        visual_calls,
                    } => {
                        if telemetry.actions_count() > 0 {
                            self.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
                            *self.prewarmed_screen.lock().await = None;
                        }
                        TurnOutcome {
                            reply,
                            route: "controls".into(),
                            steps: vec!["compact".into()],
                            verify,
                            compact_calls,
                            compact_final_hits,
                            visual_calls,
                            elapsed_ms: t0.elapsed().as_millis() as u64,
                            prewarm_hit,
                            cancelled: cancel.is_cancelled(),
                            turn_mode: classified.mode.as_str().into(),
                            ..Default::default()
                        }
                    }
                    CompactOutcome::Delegate {
                        compact_calls,
                        compact_final_hits,
                        visual_calls,
                        handoff,
                        handoff_image,
                    } => {
                        if telemetry.actions_count() > 0 {
                            self.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
                        }
                        let rows = self
                            .backend
                            .list_windows(false, false)
                            .await
                            .unwrap_or_default();
                        let focused = rows.iter().find(|w| w.active && !w.min).cloned();
                        let others: Vec<_> = rows
                            .into_iter()
                            .filter(|w| !w.active && !w.min)
                            .take(5)
                            .collect();
                        let recent_turns = self.snapshot_planner_memory().await;
                        let mut agent = self.agent.lock().await;
                        if let Some(reason) = self.take_pending_visual_dirty() {
                            agent.mark_visual_dirty(reason);
                        }
                        let ares = Box::pin(agent.run_turn_with_tiered(
                            self.backend.as_ref(),
                            &self.kv,
                            self.fast_kv.as_ref(),
                            &cfg,
                            &classified.prompt,
                            audio_data_url.as_deref(),
                            handoff.as_deref(),
                            handoff_image,
                            focused.as_ref(),
                            &others,
                            None,
                            recent_turns.as_deref(),
                            is_steer,
                            &self.workers,
                            self.async_worker_enabled(),
                            Some(&self.live_thinking),
                            &telemetry,
                            cancel.clone(),
                        ))
                        .await;
                        TurnOutcome {
                            reply: ares.reply,
                            route: "controls->agent".into(),
                            steps: ares.steps,
                            compact_calls,
                            compact_final_hits,
                            visual_calls,
                            agent_calls: ares.calls,
                            elapsed_ms: t0.elapsed().as_millis() as u64,
                            prewarm_hit,
                            cancelled: cancel.is_cancelled(),
                            error: ares.error,
                            turn_mode: classified.mode.as_str().into(),
                            tier_fast_calls: ares.metrics.tier_fast_calls,
                            tier_strong_calls: ares.metrics.tier_strong_calls,
                            tier_escalations: ares.metrics.tier_escalations,
                            recovery_interventions: ares.metrics.recovery_interventions,
                            extended_steps_used: ares.metrics.extended_steps_used,
                            ..Default::default()
                        }
                    }
                }
            }
            FastOutcome::Delegate {
                route,
                focused,
                others,
            } => {
                let cur_dirty_epoch = self.visual_dirty_epoch.load(Ordering::Acquire);
                let prewarmed = match focused.as_ref() {
                    Some(w) => self.prewarmed_screen.lock().await.take().and_then(|(ep, pw)| {
                        (ep == cur_dirty_epoch
                            && pw.window_id == w.id
                            && pw.window_title == w.title
                            && pw.prefilled_at.elapsed() <= Duration::from_secs(15))
                        .then_some(pw)
                    }),
                    None => None,
                };
                prewarm_hit = prewarmed
                    .as_ref()
                    .map(|p| p.agent_prefilled || p.prefilled_compact || p.vision_preencoded)
                    .unwrap_or(false);
                let recent_turns = self.snapshot_planner_memory().await;
                let agent_has_history = self.agent.lock().await.has_history();
                let mut dsl_completed: Option<TurnOutcome> = None;
                let mut dsl_handoff: Option<String> = None;
                let mut dsl_handoff_image = None;
                let mut dsl_prior_steps: Vec<String> = Vec::new();
                let mut dsl_prior_calls: usize = 0;
                let mut dsl_escalated = false;
                if cfg.fast_dsl_mode.is_enabled() && !agent_has_history {
                    match crate::planner::agent::fast_dsl::try_run_fast_dsl(
                        self.backend.as_ref(),
                        &self.kv,
                        &cfg,
                        &classified.prompt,
                        focused.as_ref(),
                        prewarmed.as_ref(),
                        self.system_audio.as_deref(),
                        &telemetry,
                        cancel.clone(),
                    )
                    .await
                    {
                        crate::planner::agent::fast_dsl::FastDslOutcome::Skip => {}
                        crate::planner::agent::fast_dsl::FastDslOutcome::Completed {
                            reply,
                            steps,
                            calls,
                        } => {
                            if telemetry.actions_count() > 0 {
                                self.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
                                *self.prewarmed_screen.lock().await = None;
                            }
                            dsl_completed = Some(TurnOutcome {
                                reply,
                                route: "fast_dsl".into(),
                                steps,
                                agent_calls: calls,
                                elapsed_ms: t0.elapsed().as_millis() as u64,
                                prewarm_hit,
                                cancelled: cancel.is_cancelled(),
                                turn_mode: classified.mode.as_str().into(),
                                ..Default::default()
                            });
                        }
                        crate::planner::agent::fast_dsl::FastDslOutcome::Escalate {
                            reason,
                            handoff,
                            handoff_image,
                            steps,
                            calls,
                        } => {
                            tracing::info!(
                                "fast_dsl escalated to structured agent (calls={}, steps={}, reason={})",
                                calls,
                                steps.len(),
                                reason
                            );
                            dsl_handoff = Some(handoff);
                            dsl_handoff_image = handoff_image;
                            dsl_prior_steps = steps;
                            dsl_prior_calls = calls;
                            dsl_escalated = true;
                        }
                    }
                }
                if let Some(done_outcome) = dsl_completed {
                    done_outcome
                } else {
                    let mut agent = self.agent.lock().await;
                    if let Some(reason) = self.take_pending_visual_dirty() {
                        agent.mark_visual_dirty(reason);
                    }
                    let ares = Box::pin(agent.run_turn_with_tiered(
                        self.backend.as_ref(),
                        &self.kv,
                        self.fast_kv.as_ref(),
                        &cfg,
                        &classified.prompt,
                        audio_data_url.as_deref(),
                        dsl_handoff.as_deref(),
                        dsl_handoff_image,
                        focused.as_ref(),
                        &others,
                        if dsl_escalated { None } else { prewarmed },
                        recent_turns.as_deref(),
                        is_steer,
                        &self.workers,
                        self.async_worker_enabled(),
                        Some(&self.live_thinking),
                        &telemetry,
                        cancel.clone(),
                    ))
                    .await;
                    let mut combined_steps = dsl_prior_steps;
                    combined_steps.extend(ares.steps);
                    TurnOutcome {
                        reply: ares.reply,
                        route: if dsl_escalated {
                            "fast_dsl->agent".into()
                        } else {
                            format!("{}->agent", route)
                        },
                        steps: combined_steps,
                        agent_calls: dsl_prior_calls + ares.calls,
                        elapsed_ms: t0.elapsed().as_millis() as u64,
                        prewarm_hit,
                        cancelled: cancel.is_cancelled(),
                        error: ares.error,
                        turn_mode: classified.mode.as_str().into(),
                        tier_fast_calls: ares.metrics.tier_fast_calls,
                        tier_strong_calls: ares.metrics.tier_strong_calls,
                        tier_escalations: ares.metrics.tier_escalations,
                        recovery_interventions: ares.metrics.recovery_interventions,
                        extended_steps_used: ares.metrics.extended_steps_used,
                        ..Default::default()
                    }
                }
            }
        };

        let owns_turn = {
            let mut slot = self.active_turn.lock().await;
            if slot
                .as_ref()
                .is_some_and(|(cur, _)| Arc::ptr_eq(cur, &cancel_arc))
            {
                *slot = None;
                true
            } else {
                false
            }
        };
        let stats = if owns_turn {
            let mut s = self.kv.take_turn_stats().await;
            if let Some(ref fkv) = self.fast_kv {
                let fs = fkv.take_turn_stats().await;
                s.prompt_tokens = s.prompt_tokens.saturating_add(fs.prompt_tokens);
                s.cached_tokens = s.cached_tokens.saturating_add(fs.cached_tokens);
                s.evictions = s.evictions.saturating_add(fs.evictions);
                if s.first_ttft_ms == 0 && fs.first_ttft_ms > 0 {
                    s.first_ttft_ms = fs.first_ttft_ms;
                }
            }
            self.kv.set_steering(false).await;
            s
        } else {
            kv_client::TurnKvStats::default()
        };
        outcome.elapsed_ms = t0.elapsed().as_millis() as u64;
        outcome.ttfa_ms = telemetry.ttfa_ms().unwrap_or(if stats.first_ttft_ms > 0 {
            stats.first_ttft_ms
        } else {
            outcome.elapsed_ms
        });
        outcome.actions_dispatched = telemetry.actions_count();
        outcome.action_timestamps_ms = telemetry.timestamps();
        outcome.prompt_tokens = stats.prompt_tokens;
        outcome.cached_tokens = stats.cached_tokens;
        outcome.kv_evictions = stats.evictions;
        outcome.speculative_hit = stats.speculative_hit;
        outcome.prewarm_hit = prewarm_hit || stats.speculative_hit;
        outcome.codesign_active = stats.codesign_active;
        outcome.cancelled = cancel.is_cancelled();
        outcome.profile = telemetry.snapshot_profile();
        if !outcome.cancelled {
            self.tracker.lock().await.complete(&outcome.reply);
            if !matches!(
                outcome.route.as_str(),
                "empty" | "backchannel" | "ignore" | "cancelled"
            ) {
                let after_rows = self
                    .backend
                    .list_windows(false, false)
                    .await
                    .unwrap_or_default();
                let after_focus = describe_focus(&after_rows);
                let action_notes = telemetry.take_action_notes();
                let touched_objects = telemetry.take_touched_objects();
                let mut mem = self.memory.lock().await;
                if !after_rows.is_empty() || before_focus.is_some() {
                    mem.observe_windows(&after_rows, turn_id);
                }
                for (kind, locator, status) in touched_objects {
                    match kind {
                        EntityKind::Url => mem.observe_url(&locator, None, turn_id),
                        _ => mem.observe_path(&locator, kind, None, status, turn_id),
                    }
                }
                mem.record_episode(
                    turn_id,
                    raw,
                    &outcome.route,
                    before_focus,
                    after_focus,
                    action_notes,
                    &outcome.reply,
                );
            }
            if outcome.agent_calls > 0 {
                self.maybe_schedule_post_turn_bg_compaction(&cfg).await;
            }
        }
        let kv_hit_pct = if outcome.prompt_tokens > 0 {
            ((outcome.cached_tokens as f64 / outcome.prompt_tokens as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        let include_txt = crate::runtime::trace::include_text_in_trace();
        let tool_steps: Vec<crate::runtime::trace::ToolStepTrace> = outcome
            .profile
            .tool_calls
            .iter()
            .map(|tc| crate::runtime::trace::ToolStepTrace {
                name: tc.name.clone(),
                duration_ms: tc.elapsed_ms,
                ok: tc.ok,
            })
            .collect();
        let anomaly_flags = crate::runtime::trace::compute_anomaly_flags(
            outcome.elapsed_ms,
            outcome.ttfa_ms,
            outcome.actions_dispatched,
            outcome.prompt_tokens,
            kv_hit_pct,
            outcome.prewarm_hit,
            outcome.cancelled,
            outcome.kv_evictions,
            &tool_steps,
        );
        crate::runtime::trace::record_turn_trace(&crate::runtime::trace::TurnTraceRecord {
            ts_epoch_ms: crate::runtime::trace::now_epoch_ms(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            route: outcome.route.clone(),
            turn_mode: outcome.turn_mode.clone(),
            elapsed_ms: outcome.elapsed_ms,
            ttfa_ms: outcome.ttfa_ms,
            actions: outcome.actions_dispatched,
            kv_hit_pct,
            prompt_tokens: outcome.prompt_tokens,
            cached_tokens: outcome.cached_tokens,
            prewarm_hit: outcome.prewarm_hit,
            cancelled: outcome.cancelled,
            spoken_chars: raw.chars().count(),
            reply_chars: outcome.reply.chars().count(),
            llm_calls: outcome.profile.llm_calls.len(),
            llm_ms: outcome.profile.llm_total_ms,
            prefill_ms: outcome.profile.prefill_total_ms,
            decode_ms: outcome.profile.decode_total_ms,
            tool_ms: outcome.profile.tool_total_ms,
            decode_tok_s: outcome.profile.decode_tok_s,
            kv_evictions: outcome.kv_evictions,
            tier_fast_calls: outcome.tier_fast_calls,
            tier_strong_calls: outcome.tier_strong_calls,
            tier_escalations: outcome.tier_escalations,
            recovery_interventions: outcome.recovery_interventions,
            extended_steps_used: outcome.extended_steps_used,
            tool_steps,
            anomaly_flags,
            spoken_preview: include_txt.then(|| raw.chars().take(120).collect()),
            reply_preview: include_txt.then(|| outcome.reply.chars().take(160).collect()),
        });
        outcome
    }
}

fn merge_visual_dirty_atomic(slot: &AtomicU8, epoch: &AtomicU64, reason: VisualDirtyReason) {
    epoch.fetch_add(1, Ordering::AcqRel);
    let mut cur = slot.load(Ordering::Acquire);
    loop {
        let next = VisualDirtyReason::merge(VisualDirtyReason::from_u8(cur), reason).as_u8();
        if cur == next {
            break;
        }
        match slot.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

fn is_screen_changing_fast_route(route: &str) -> bool {
    matches!(
        route,
        "keys"
            | "controls"
            | "window"
            | "open"
            | "launch"
            | "desktop"
            | "overlay"
            | "folder"
            | "mkdir"
            | "rename"
            | "copy"
    )
}
