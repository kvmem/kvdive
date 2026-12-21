use crate::grounding::resolve::resolve_target_window;
use crate::planner::agent::AgentSession;
use crate::planner::fast::{route_fast, warm_fast, FastOutcome};
use crate::planner::loop_engine::{run_compact_loop, warm_compact, CompactOutcome};
use crate::runtime::intent::{TurnMode, TurnTracker};
use crate::types::{DesktopBackend, EngineConfig, WindowAction};
use kv_client::KvMemClient;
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
}

pub struct DesktopEngine {
    backend: Arc<dyn DesktopBackend>,
    kv: KvMemClient,
    cfg: EngineConfig,
    tracker: Mutex<TurnTracker>,
    agent: Mutex<AgentSession>,
    active_cancel: Mutex<Option<CancellationToken>>,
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
        }
    }

    pub fn config(&self) -> &EngineConfig {
        &self.cfg
    }

    pub fn kv(&self) -> &KvMemClient {
        &self.kv
    }

    pub async fn warm(&self) -> u64 {
        let t0 = Instant::now();
        let cancel = CancellationToken::new();
        warm_fast(&self.kv, &self.cfg, cancel.clone()).await;
        warm_compact(&self.kv, &self.cfg, cancel.clone()).await;
        AgentSession::warm(&self.kv, &self.cfg, cancel).await;
        t0.elapsed().as_millis() as u64
    }

    pub async fn pause(&self) {
        self.kv.cancel_background().await;
        if let Some(tok) = self.active_cancel.lock().await.take() {
            tok.cancel();
        }
        self.tracker.lock().await.interrupt();
    }

    pub async fn reset_session(&self) {
        self.agent.lock().await.reset();
        self.tracker.lock().await.clear();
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
            };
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
            };
        }

        let cancel = CancellationToken::new();
        {
            let mut slot = self.active_cancel.lock().await;
            if let Some(old) = slot.replace(cancel.clone()) {
                old.cancel();
            }
        }
        self.kv
            .set_steering(classified.mode == TurnMode::Steer)
            .await;

        // Auto-focus explicitly mentioned target window or step aside from self window
        if let Ok(rows) = self.backend.list_windows(false, false).await {
            if let Some(resolved) = resolve_target_window(&rows, raw, &self.cfg.defaults) {
                let _ = self
                    .backend
                    .window_action(&resolved.window, WindowAction::Focus)
                    .await;
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
        }

        let fast_res = route_fast(
            self.backend.as_ref(),
            &self.kv,
            &self.cfg,
            raw,
            cancel.clone(),
        )
        .await;

        let outcome = match fast_res {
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
            },
            FastOutcome::Controls { window } => {
                match run_compact_loop(
                    self.backend.as_ref(),
                    &self.kv,
                    &self.cfg,
                    &window,
                    raw,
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
                    },
                    CompactOutcome::Delegate {
                        compact_calls,
                        compact_final_hits,
                        visual_calls,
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
                }
            }
        };

        {
            let mut slot = self.active_cancel.lock().await;
            *slot = None;
        }
        self.tracker.lock().await.complete(&outcome.reply);
        outcome
    }
}
