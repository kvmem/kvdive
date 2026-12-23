use crate::grounding::resolve::resolve_target_window;
use crate::planner::agent::AgentSession;
use crate::planner::fast::{route_fast_with_rows, warm_fast, FastOutcome};
use crate::planner::loop_engine::{
    prefill_active_screen, run_compact_loop, warm_compact, CompactOutcome, PrewarmedScreen,
};
use crate::runtime::intent::{TurnMode, TurnTracker};
use crate::types::{DesktopBackend, EngineConfig, WindowAction};
use kv_client::{KvMemClient, ServerCapabilities};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub prompt_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub speculative_hit: bool,
    #[serde(default)]
    pub codesign_active: bool,
}

pub struct DesktopEngine {
    backend: Arc<dyn DesktopBackend>,
    kv: KvMemClient,
    cfg: EngineConfig,
    tracker: Mutex<TurnTracker>,
    agent: Mutex<AgentSession>,
    active_cancel: Mutex<Option<CancellationToken>>,
    prewarmed_screen: Arc<Mutex<Option<PrewarmedScreen>>>,
    prewarm_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl DesktopEngine {
    pub fn new(backend: Arc<dyn DesktopBackend>, cfg: EngineConfig) -> Self {
        let kv = KvMemClient::new(&cfg.kvmem_url, cfg.kvcache_enabled, true);
        Self {
            backend,
            kv,
            cfg,
            tracker: Mutex::new(TurnTracker::new(30_000)),
            agent: Mutex::new(AgentSession::new()),
            active_cancel: Mutex::new(None),
            prewarmed_screen: Arc::new(Mutex::new(None)),
            prewarm_handle: Mutex::new(None),
        }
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

    pub async fn warm(&self) -> u64 {
        let t0 = Instant::now();
        let _ = self.kv.probe_capabilities().await;
        let cancel = CancellationToken::new();
        warm_fast(&self.kv, &self.cfg, cancel.clone()).await;
        warm_compact(&self.kv, &self.cfg, cancel.clone()).await;
        AgentSession::warm(&self.kv, &self.cfg, cancel).await;
        t0.elapsed().as_millis() as u64
    }

    /// Triggered on `SpeechStart` (or explicit duplex pre-warm): captures the
    /// active window's UIA/AT-SPI2 projection and fires a preemptible zero-decode
    /// `prefill_only` request while the user is still speaking.
    pub async fn on_speech_start(&self) -> bool {
        if !self.cfg.screen_prewarm || !self.cfg.compact_enabled {
            return false;
        }
        let caps = self.kv.probe_capabilities().await;
        if !caps.prefill_only {
            return false;
        }
        let backend = self.backend.clone();
        let kv = self.kv.clone();
        let cfg = self.cfg.clone();
        let slot = self.prewarmed_screen.clone();
        if let Some(old) = self.prewarm_handle.lock().await.take() {
            old.abort();
        }
        let handle = tokio::spawn(async move {
            if let Ok(rows) = backend.list_windows(true, false).await {
                if let Some(win) = rows
                    .into_iter()
                    .find(|w| w.active && !w.min && !w.is_self_window())
                {
                    if let Some(pw) = prefill_active_screen(backend.as_ref(), &kv, &cfg, &win).await
                    {
                        *slot.lock().await = Some(pw);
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

    /// Millisecond barge-in / emergency stop: cancels local tasks AND triggers
    /// KVMem's server-side `POST /v1/kv/interrupt` so generation stops immediately
    /// with zero trailing OS actions dispatched.
    pub async fn interrupt(&self, reason: &str) -> u64 {
        let t0 = Instant::now();
        if let Some(h) = self.prewarm_handle.lock().await.take() {
            h.abort();
        }
        if let Some(tok) = self.active_cancel.lock().await.take() {
            tok.cancel();
        }
        let _ = self.kv.interrupt_server("all", reason).await;
        self.tracker.lock().await.interrupt();
        t0.elapsed().as_millis() as u64
    }

    pub async fn pause(&self) {
        let _ = self.interrupt("pause").await;
    }

    pub async fn reset_session(&self) {
        self.agent.lock().await.reset();
        self.tracker.lock().await.clear();
        *self.prewarmed_screen.lock().await = None;
        self.kv.clear_screen_anchor().await;
    }

    pub async fn run(&self, spoken: &str) -> TurnOutcome {
        let t0 = Instant::now();
        let raw = spoken.trim();
        if raw.is_empty() {
            return TurnOutcome {
                reply: String::new(),
                route: "empty".into(),
                steps: vec![],
                verify: None,
                file_result: None,
                compact_calls: 0,
                compact_final_hits: 0,
                visual_calls: 0,
                agent_calls: 0,
                elapsed_ms: 0,
                ttfa_ms: 0,
                prompt_tokens: 0,
                cached_tokens: 0,
                speculative_hit: false,
                codesign_active: false,
            };
        }

        self.kv.begin_turn_stats().await;

        let classified = {
            let mut tr = self.tracker.lock().await;
            let c = tr.classify(raw);
            if matches!(c.mode, TurnMode::New | TurnMode::Steer | TurnMode::Followup) {
                tr.begin(raw);
            }
            c
        };

        if classified.mode == TurnMode::Backchannel {
            let stats = self.kv.take_turn_stats().await;
            return TurnOutcome {
                reply: String::new(),
                route: "backchannel".into(),
                steps: vec![],
                verify: None,
                file_result: None,
                compact_calls: 0,
                compact_final_hits: 0,
                visual_calls: 0,
                agent_calls: 0,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                ttfa_ms: 0,
                prompt_tokens: stats.prompt_tokens,
                cached_tokens: stats.cached_tokens,
                speculative_hit: false,
                codesign_active: stats.codesign_active,
            };
        }

        let cancel = CancellationToken::new();
        let was_active = {
            let mut slot = self.active_cancel.lock().await;
            if let Some(old) = slot.replace(cancel.clone()) {
                old.cancel();
                true
            } else {
                false
            }
        };
        let is_steer = classified.mode == TurnMode::Steer || was_active;
        self.kv.set_steering(is_steer).await;
        if was_active {
            let _ = self.kv.interrupt_server("all", "steer_override").await;
        }

        // Auto-focus explicitly mentioned target window or step aside from self window,
        // and reuse the snapshot in `route_fast` when focus did not change.
        let mut cached_rows = None;
        if let Ok(rows) = self.backend.list_windows(false, false).await {
            if let Some(resolved) = resolve_target_window(&rows, raw, &self.cfg.defaults) {
                let _ = self
                    .backend
                    .window_action(&resolved.window, WindowAction::Focus)
                    .await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            } else {
                cached_rows = Some(rows);
            }
        }

        let fast_res = route_fast_with_rows(
            self.backend.as_ref(),
            &self.kv,
            &self.cfg,
            raw,
            cached_rows,
            cancel.clone(),
        )
        .await;

        let mut outcome = match fast_res {
            FastOutcome::Done {
                route,
                reply,
                verify,
                file_result,
            } => TurnOutcome {
                reply,
                route,
                steps: vec![],
                verify,
                file_result,
                compact_calls: 0,
                compact_final_hits: 0,
                visual_calls: 0,
                agent_calls: 0,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                ttfa_ms: 0,
                prompt_tokens: 0,
                cached_tokens: 0,
                speculative_hit: false,
                codesign_active: false,
            },
            FastOutcome::Controls { window } => {
                let prewarmed = self.prewarmed_screen.lock().await.take();
                match run_compact_loop(
                    self.backend.as_ref(),
                    &self.kv,
                    &self.cfg,
                    &window,
                    raw,
                    prewarmed,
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
                    } => TurnOutcome {
                        reply,
                        route: "controls".into(),
                        steps: vec!["compact".into()],
                        verify,
                        file_result: None,
                        compact_calls,
                        compact_final_hits,
                        visual_calls,
                        agent_calls: 0,
                        elapsed_ms: t0.elapsed().as_millis() as u64,
                        ttfa_ms: 0,
                        prompt_tokens: 0,
                        cached_tokens: 0,
                        speculative_hit: false,
                        codesign_active: false,
                    },
                    CompactOutcome::Delegate {
                        compact_calls,
                        compact_final_hits,
                        visual_calls,
                        handoff,
                        handoff_image,
                    } => {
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
                        let mut agent = self.agent.lock().await;
                        let ares = agent
                            .run_turn(
                                self.backend.as_ref(),
                                &self.kv,
                                &self.cfg,
                                &classified.prompt,
                                handoff.as_deref(),
                                handoff_image,
                                focused.as_ref(),
                                &others,
                                cancel.clone(),
                            )
                            .await;
                        TurnOutcome {
                            reply: ares.reply,
                            route: "controls->agent".into(),
                            steps: ares.steps,
                            verify: None,
                            file_result: None,
                            compact_calls,
                            compact_final_hits,
                            visual_calls,
                            agent_calls: ares.calls,
                            elapsed_ms: t0.elapsed().as_millis() as u64,
                            ttfa_ms: 0,
                            prompt_tokens: 0,
                            cached_tokens: 0,
                            speculative_hit: false,
                            codesign_active: false,
                        }
                    }
                }
            }
            FastOutcome::Delegate {
                route,
                focused,
                others,
            } => {
                let mut agent = self.agent.lock().await;
                let ares = agent
                    .run_turn(
                        self.backend.as_ref(),
                        &self.kv,
                        &self.cfg,
                        &classified.prompt,
                        None,
                        None,
                        focused.as_ref(),
                        &others,
                        cancel.clone(),
                    )
                    .await;
                TurnOutcome {
                    reply: ares.reply,
                    route: format!("{}->agent", route),
                    steps: ares.steps,
                    verify: None,
                    file_result: None,
                    compact_calls: 0,
                    compact_final_hits: 0,
                    visual_calls: 0,
                    agent_calls: ares.calls,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                    ttfa_ms: 0,
                    prompt_tokens: 0,
                    cached_tokens: 0,
                    speculative_hit: false,
                    codesign_active: false,
                }
            }
        };

        let stats = self.kv.take_turn_stats().await;
        outcome.elapsed_ms = t0.elapsed().as_millis() as u64;
        outcome.ttfa_ms = if stats.first_ttft_ms > 0 {
            stats.first_ttft_ms
        } else {
            outcome.elapsed_ms
        };
        outcome.prompt_tokens = stats.prompt_tokens;
        outcome.cached_tokens = stats.cached_tokens;
        outcome.speculative_hit = stats.speculative_hit;
        outcome.codesign_active = stats.codesign_active;

        {
            let mut slot = self.active_cancel.lock().await;
            *slot = None;
        }
        self.kv.set_steering(false).await;
        self.tracker.lock().await.complete(&outcome.reply);
        outcome
    }
}
