use crate::types::{event_settle_enabled, EVENT_SETTLE_QUIET_MS};
use crate::grounding::overlay::{
    annotate_crop_anchor_ticks, map_point, needs_crop_refinement, query_vision_hit,
    query_vision_point, WINDOW_REFINE_POLICY, WINDOW_VISUAL_POLICY,
};
use crate::grounding::surface::{
    has_substantive_controls, is_open_only_request, is_search_results_title, lookup_compact_key,
    merge_view, validate_decision, CompactAction, CompactHistoryEntry, ScreenPatch,
    SurfaceProjector, COMPACT_POLICY,
};
use crate::planner::agent::{
    capture_and_process_window_with_som, format_agent_prewarm_context, REANCHOR_WORK_WIDTH,
};
use crate::planner::verify::{assess_change, Verdict, VerifyBudget};
use crate::runtime::engine::TurnTelemetry;
use crate::types::{
    ConfirmDecision, ConfirmRequest, DesktopBackend, EngineConfig, HaloStyle, HaloTarget,
    UiaTreeSnapshot, WindowInfo,
};
use kv_client::{strip_json_fence, KvMemClient, COMPACT_SEED_USER};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// A captured window image whose 0..1000 four-edge coordinate rulers have already been
/// rendered once, paired with its unannotated grayscale working frame. Keeping the exact
/// ruled JPEG bytes unchanged from `SpeechStart` `preencode_vision` into Turn 1 guarantees
/// a byte-exact `VisionShm` cache hit and eliminates duplicate JPEG decode/re-encode work.
#[derive(Debug, Clone)]
pub struct PrewarmedVisual {
    pub data_url: String,
    pub gray: Option<(u32, u32, Vec<u8>)>,
}

pub struct PrewarmedScreen {
    pub window_id: String,
    pub window_title: String,
    pub snap: UiaTreeSnapshot,
    pub patch: ScreenPatch,
    pub projector: SurfaceProjector,
    pub prefilled_compact: bool,
    pub visual: Option<PrewarmedVisual>,
    pub vision_preencoded: bool,
    pub agent_context: Option<String>,
    pub agent_prefilled: bool,
    pub prefilled_at: Instant,
}

async fn capture_prewarmed_visual(
    backend: &dyn DesktopBackend,
    window: &WindowInfo,
    max_edge: u32,
) -> Option<PrewarmedVisual> {
    let (ruled_url, gray_opt, _, _, _) =
        capture_and_process_window_with_som(
            backend,
            window,
            max_edge,
            None,
            REANCHOR_WORK_WIDTH,
            false,
        )
        .await?;
    Some(PrewarmedVisual {
        data_url: ruled_url,
        gray: gray_opt,
    })
}

fn uia_snapshot_fingerprint(snap: &UiaTreeSnapshot) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    snap.title.hash(&mut h);
    snap.elements.len().hash(&mut h);
    for el in &snap.elements {
        el.key.hash(&mut h);
        el.kind.hash(&mut h);
        el.name.hash(&mut h);
        el.value.hash(&mut h);
        el.focused.hash(&mut h);
        el.enabled.hash(&mut h);
        el.selected.hash(&mut h);
    }
    h.finish()
}

/// Capture the focused window's UIA/AT-SPI2 projection (and weak-UIA screenshot if needed)
/// and fire a preemptible zero-decode `prefill_only` request while the user is speaking.
pub async fn prefill_active_screen(
    backend: &dyn DesktopBackend,
    kv: &KvMemClient,
    cfg: &EngineConfig,
    window: &WindowInfo,
    others: &[WindowInfo],
    agent_sys_prompt: &str,
    agent_tools: Value,
) -> Option<PrewarmedScreen> {
    if !cfg.screen_prewarm || !window.active || window.min || window.is_self_window() {
        return None;
    }
    let snap = backend.read_uia(window, 700, 42, false).await.ok()?;
    let mut projector = SurfaceProjector::new();
    let patch = projector.project(&snap, false);
    let substantive = has_substantive_controls(&patch);
    let is_folder_win = window.folder.is_some();
    let include_controls = substantive && !is_folder_win;
    let agent_ctx =
        format_agent_prewarm_context(Some(window), others, include_controls.then_some(&snap));
    let agent_ctx_opt = (!agent_ctx.is_empty()).then_some(agent_ctx);

    let caps = kv.probe_capabilities().await;
    let vision_ok = cfg.visual_enabled && caps.vision_supported();

    if !substantive && !is_folder_win {
        if !vision_ok {
            return None;
        }
        let visual_opt =
            capture_prewarmed_visual(backend, window, cfg.visual_max_edge).await;
        let vis_fut = async {
            if let Some(ref pv) = visual_opt {
                if caps.vision_preencode {
                    return matches!(
                        kv.preencode_vision(&pv.data_url, CancellationToken::new())
                            .await,
                        Ok(true)
                    );
                }
            }
            false
        };
        let agent_fut = async {
            if caps.prefill_only && kv.is_lane_warmed("agent").await {
                if let Some(ref ctx) = agent_ctx_opt {
                    if let Ok(pr) = kv
                        .prefill_agent_anchor(
                            &cfg.model,
                            agent_sys_prompt,
                            agent_tools,
                            &window.id,
                            &window.title,
                            ctx.clone(),
                        )
                        .await
                    {
                        return pr.status == "prefilled" && pr.prompt_tokens > 0;
                    }
                }
            }
            false
        };
        let (vision_preencoded, agent_prefilled) = tokio::join!(vis_fut, agent_fut);
        return Some(PrewarmedScreen {
            window_id: window.id.clone(),
            window_title: window.title.clone(),
            snap,
            patch,
            projector,
            prefilled_compact: false,
            visual: visual_opt,
            vision_preencoded,
            agent_context: agent_ctx_opt,
            agent_prefilled,
            prefilled_at: Instant::now(),
        });
    }

    // Sparse-UIA windows (<= 32 controls, e.g. browser tabs hosting a canvas/diagram/web app
    // that only expose browser toolbar buttons via UIA) benefit from lock-free CPU vision
    // pre-encoding overlapped concurrently with GPU text prefill during SpeechStart.
    let want_sparse_vision =
        caps.vision_preencode && vision_ok && !is_folder_win && patch.order.len() <= 32;

    if cfg.effective_compact_enabled() && !is_folder_win && !patch.order.is_empty() {
        let screen_user_msg = json!({"screen": &patch}).to_string();
        let text_fut = async {
            if caps.prefill_only {
                matches!(
                    kv.prefill_screen_anchor(
                        &cfg.model,
                        COMPACT_POLICY,
                        &window.id,
                        &window.title,
                        screen_user_msg,
                    )
                    .await,
                    Ok(res) if res.status == "prefilled"
                )
            } else {
                false
            }
        };
        let vis_fut = async {
            if !want_sparse_vision {
                return (None, false);
            }
            let visual_opt =
                capture_prewarmed_visual(backend, window, cfg.visual_max_edge).await;
            let ok = match visual_opt.as_ref() {
                Some(pv) => matches!(
                    kv.preencode_vision(&pv.data_url, CancellationToken::new())
                        .await,
                    Ok(true)
                ),
                None => false,
            };
            (visual_opt, ok)
        };
        let (prefilled_compact, (visual, vision_preencoded)) =
            tokio::join!(text_fut, vis_fut);
        if prefilled_compact || vision_preencoded {
            return Some(PrewarmedScreen {
                window_id: window.id.clone(),
                window_title: window.title.clone(),
                snap,
                patch,
                projector,
                prefilled_compact,
                visual,
                vision_preencoded,
                agent_context: agent_ctx_opt,
                agent_prefilled: false,
                prefilled_at: Instant::now(),
            });
        }
        return None;
    }

    if !cfg.effective_compact_enabled() && (caps.prefill_only || want_sparse_vision) {
        let text_fut = async {
            if caps.prefill_only && kv.is_lane_warmed("agent").await {
                if let Some(ref ctx) = agent_ctx_opt {
                    if let Ok(pr) = kv
                        .prefill_agent_anchor(
                            &cfg.model,
                            agent_sys_prompt,
                            agent_tools,
                            &window.id,
                            &window.title,
                            ctx.clone(),
                        )
                        .await
                    {
                        return pr.status == "prefilled" && pr.prompt_tokens > 0;
                    }
                }
            }
            false
        };
        let vis_fut = async {
            if !want_sparse_vision {
                return (None, false);
            }
            let visual_opt =
                capture_prewarmed_visual(backend, window, cfg.visual_max_edge).await;
            let ok = match visual_opt.as_ref() {
                Some(pv) => matches!(
                    kv.preencode_vision(&pv.data_url, CancellationToken::new())
                        .await,
                    Ok(true)
                ),
                None => false,
            };
            (visual_opt, ok)
        };
        let (agent_prefilled, (visual, vision_preencoded)) =
            tokio::join!(text_fut, vis_fut);
        if agent_prefilled || vision_preencoded {
            return Some(PrewarmedScreen {
                window_id: window.id.clone(),
                window_title: window.title.clone(),
                snap,
                patch,
                projector,
                prefilled_compact: false,
                visual,
                vision_preencoded,
                agent_context: agent_ctx_opt,
                agent_prefilled,
                prefilled_at: Instant::now(),
            });
        }
    }
    None
}

#[derive(Debug)]
pub enum CompactOutcome {
    Completed {
        reply: String,
        verify: Option<String>,
        compact_calls: usize,
        compact_final_hits: usize,
        visual_calls: usize,
    },
    Delegate {
        compact_calls: usize,
        compact_final_hits: usize,
        visual_calls: usize,
        handoff: Option<String>,
        handoff_image: Option<PrewarmedVisual>,
    },
}

pub(crate) fn build_compact_handoff(
    window: &WindowInfo,
    projector: &SurfaceProjector,
    executed_ledger: &[String],
    action_counts: &BTreeMap<String, usize>,
    reason: &str,
) -> Option<String> {
    let items = projector.current_items();
    if items.is_empty() && executed_ledger.is_empty() {
        return None;
    }
    let title = if !projector.last_title.is_empty() {
        projector.last_title.as_str()
    } else {
        window.title.as_str()
    };
    let mut lines = vec![format!(
        "[Handoff from compact control inspector ({}): window id={} title=\"{}\"]",
        reason,
        window.id,
        title.chars().take(90).collect::<String>()
    )];
    if !executed_ledger.is_empty() {
        lines.push(format!(
            "Already executed steps (do NOT repeat completed steps — count them toward the user's requested total and execute ONLY the remaining work): {}",
            executed_ledger.join(" ; ")
        ));
    }
    if !action_counts.is_empty() {
        if let Ok(counts_json) = serde_json::to_string(action_counts) {
            lines.push(format!("Executed action counts so far: {}", counts_json));
        }
    }
    if !items.is_empty() {
        lines.push(
            "Observed interactive controls (top 24; use these exact [key] IDs directly with act_control without re-calling inspect_window unless you need static text):"
                .into(),
        );
        for it in items.iter().take(24) {
            lines.push(format!("  [{}] {} \"{}\"", it.key, it.kind, it.label));
        }
    }
    Some(lines.join("\n"))
}

fn compact_prewarm_enabled() -> bool {
    std::env::var("DIVE_WARM_COMPACT")
        .map(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

pub async fn warm_compact(kv: &KvMemClient, cfg: &EngineConfig, cancel: CancellationToken) {
    if !cfg.effective_compact_enabled() || !compact_prewarm_enabled() {
        return;
    }
    let _ = kv
        .warm_lane(
            "compact",
            &cfg.model,
            COMPACT_POLICY,
            COMPACT_SEED_USER,
            true,
            None,
            64,
            cancel,
        )
        .await;
}

fn is_transient_title(title: &str) -> bool {
    let base = title
        .split(" - ")
        .next()
        .unwrap_or(title)
        .trim()
        .to_lowercase();
    let looks_like_raw_url =
        (base.starts_with("http://") || base.starts_with("https://") || base.contains('/'))
            && !base.contains(' ');
    base.is_empty()
        || looks_like_raw_url
        || matches!(
            base.as_str(),
            "untitled"
                | "loading"
                | "loading..."
                | "正在加载"
                | "正在加载..."
                | "new tab"
                | "新标签页"
                | "about:blank"
        )
}

fn looks_like_multi_step_visual_request(spoken: &str) -> bool {
    let lower = spoken.to_lowercase();
    let has_typing = [
        "type ",
        "write ",
        "enter text",
        "press enter",
        "and press ",
        "then press ",
        "输入",
        "打字",
        "写上",
        "填入",
        "回车",
    ]
    .iter()
    .any(|k| lower.contains(k));
    if has_typing {
        return true;
    }
    let has_multi_click = [
        "then click",
        "and click",
        ", click ",
        "然后点",
        "再点",
        "并点击",
    ]
    .iter()
    .any(|k| lower.contains(k));
    has_multi_click
}

#[allow(clippy::too_many_arguments)]
pub async fn run_compact_loop(
    backend: &dyn DesktopBackend,
    kv: &KvMemClient,
    cfg: &EngineConfig,
    window: &WindowInfo,
    spoken: &str,
    prewarmed: Option<PrewarmedScreen>,
    session_memory: Option<&str>,
    audio_data_url: Option<&str>,
    telemetry: &TurnTelemetry,
    cancel: CancellationToken,
) -> CompactOutcome {
    let mut compact_calls = 0usize;
    let mut compact_final_hits = 0usize;
    let mut visual_calls = 0usize;

    if !window.active || window.min || window.id.is_empty() || window.is_self_window() {
        return CompactOutcome::Delegate {
            compact_calls,
            compact_final_hits,
            visual_calls,
            handoff: None,
            handoff_image: None,
        };
    }

    let screen_anchor = kv
        .take_screen_anchor(&window.id, &window.title, Duration::from_secs(15))
        .await;
    let (mut projector, initial_patch, live_anchor_msg, prewarm_image, mut last_uia_sig) =
        match (prewarmed, screen_anchor) {
            (Some(pw), Some(anchor))
                if pw.window_id == window.id
                    && pw.window_title == window.title
                    && pw.prefilled_at.elapsed() <= Duration::from_secs(15) =>
            {
                let sig = uia_snapshot_fingerprint(&pw.snap);
                (
                    pw.projector,
                    pw.patch,
                    Some(anchor.screen_user_msg),
                    pw.visual,
                    sig,
                )
            }
            (Some(pw), None)
                if pw.window_id == window.id
                    && pw.window_title == window.title
                    && pw.prefilled_at.elapsed() <= Duration::from_secs(15) =>
            {
                let sig = uia_snapshot_fingerprint(&pw.snap);
                (pw.projector, pw.patch, None, pw.visual, sig)
            }
            _ => {
                telemetry.observe(format!(
                    "扫描窗口控件 · {}",
                    window.title.chars().take(24).collect::<String>()
                ));
                let Ok(initial_snap) = backend.read_uia(window, 700, 42, false).await else {
                    return CompactOutcome::Delegate {
                        compact_calls,
                        compact_final_hits,
                        visual_calls,
                        handoff: None,
                        handoff_image: None,
                    };
                };
                let sig = uia_snapshot_fingerprint(&initial_snap);
                let mut proj = SurfaceProjector::new();
                let patch = proj.project(&initial_snap, false);
                telemetry.observe(format!("已读取界面控件（{} 个）", patch.order.len()));
                (proj, patch, None, None, sig)
            }
        };
    if !has_substantive_controls(&initial_patch) {
        let vision_ok = cfg.visual_enabled && kv.capabilities().await.vision_supported();
        let mut handoff_image = None;
        if vision_ok && !looks_like_multi_step_visual_request(spoken) {
            telemetry.observe("界面控件较少，截屏视觉定位…");
            let (reply_opt, live_img) = try_window_visual(
                backend,
                kv,
                cfg,
                window,
                spoken,
                prewarm_image.as_ref(),
                &mut visual_calls,
                telemetry,
                cancel.clone(),
            )
            .await;
            if let Some(reply) = reply_opt {
                kv.schedule_keepalive(cfg.model.clone(), 450);
                return CompactOutcome::Completed {
                    reply,
                    verify: Some("confirmed/visual".into()),
                    compact_calls,
                    compact_final_hits,
                    visual_calls,
                };
            }
            handoff_image = live_img;
        } else if vision_ok {
            handoff_image = match prewarm_image {
                Some(pv) => Some(pv),
                None => capture_prewarmed_visual(backend, window, cfg.visual_max_edge).await,
            };
        }
        return CompactOutcome::Delegate {
            compact_calls,
            compact_final_hits,
            visual_calls,
            handoff: build_compact_handoff(
                window,
                &projector,
                &[],
                &BTreeMap::new(),
                "empty-controls",
            ),
            handoff_image,
        };
    }

    let mut view = merge_view(None, &initial_patch);
    let mut first_turn_obj = if live_anchor_msg.is_some() {
        json!({"task": spoken})
    } else {
        json!({"task": spoken, "screen": initial_patch})
    };
    if let Some(mem) = session_memory.filter(|s| !s.trim().is_empty()) {
        first_turn_obj["memory"] = Value::String(mem.to_string());
    }
    let first_turn_text = first_turn_obj.to_string();
    let first_turn_content = if let Some(audio_url) = audio_data_url.filter(|u| !u.is_empty()) {
        json!([
            {"type": "text", "text": first_turn_text},
            {"type": "input_audio", "input_audio": {"data": audio_url, "format": "wav"}}
        ])
    } else {
        Value::String(first_turn_text)
    };
    let mut turn_msgs: Vec<Value> = vec![json!({
        "role": "user",
        "content": first_turn_content
    })];
    let mut history: Vec<CompactHistoryEntry> = Vec::new();
    let mut executed_ledger: Vec<String> = Vec::new();
    let mut action_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut budget = VerifyBudget::new(3);
    let mut last_verify: Option<String> = None;

    for _step in 0..14 {
        if cancel.is_cancelled() {
            return CompactOutcome::Completed {
                reply: "已停止。".into(),
                verify: last_verify,
                compact_calls,
                compact_final_hits,
                visual_calls,
            };
        }

        let use_live_anchor = compact_calls == 0 && live_anchor_msg.is_some();
        let messages = if let Some(ref screen_msg) = live_anchor_msg {
            let mut m = vec![
                json!({"role": "system", "content": COMPACT_POLICY}),
                json!({"role": "user", "content": screen_msg}),
                json!({"role": "assistant", "content": "{\"ready\":true}"}),
            ];
            m.extend(turn_msgs.clone());
            m
        } else {
            kv.anchored_messages("compact", COMPACT_POLICY, turn_msgs.clone())
                .await
        };
        let mut payload = json!({
            "model": cfg.model,
            "temperature": 0,
            "max_tokens": 180,
            "response_format": {"type": "json_object"},
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": messages,
        });
        // Keep step 1 on the dedicated "compact" (or prewarmed "compact-live") 2-turn
        // anchor slot so multi-step turns (step 2+) never overwrite the prefix boundary.
        let cache_lane = if use_live_anchor {
            "compact-live"
        } else if compact_calls == 0 {
            "compact"
        } else {
            "compact-s2"
        };
        if let Some(k) = kv.lane_key(cache_lane).await {
            payload["prompt_cache_key"] = Value::String(k);
        }

        telemetry.thinking(format!("思考第 {} 步操作…", compact_calls + 1));
        let Ok(res) = kv
            .complete_stream(&payload, Duration::from_secs(18), cancel.clone())
            .await
        else {
            return CompactOutcome::Delegate {
                compact_calls,
                compact_final_hits,
                visual_calls,
                handoff: build_compact_handoff(
                    window,
                    &projector,
                    &executed_ledger,
                    &action_counts,
                    "llm-error",
                ),
                handoff_image: None,
            };
        };
        if use_live_anchor {
            if res.usage.cached_tokens > 0 {
                kv.mark_speculative_hit().await;
            }
            kv.clear_screen_anchor().await;
        }
        kv.touch_lane(cache_lane, compact_calls == 0).await;
        if compact_calls == 0 && !use_live_anchor {
            kv.observe_usage("compact", &res.usage).await;
        }
        compact_calls += 1;
        telemetry.record_llm_call(cache_lane, compact_calls, &res);

        let raw_content = res.content.trim().to_string();
        tracing::info!("compact step {}: {}", compact_calls, raw_content);
        let Ok(plan) = serde_json::from_str::<Value>(strip_json_fence(&raw_content)) else {
            return CompactOutcome::Delegate {
                compact_calls,
                compact_final_hits,
                visual_calls,
                handoff: build_compact_handoff(
                    window,
                    &projector,
                    &executed_ledger,
                    &action_counts,
                    "invalid-json",
                ),
                handoff_image: None,
            };
        };

        if let Some(blocked) = plan.get("blocked").and_then(|v| v.as_str()) {
            let vision_ok = cfg.visual_enabled && kv.capabilities().await.vision_supported();
            let mut handoff_image = None;
            if blocked == "visual" && vision_ok && !looks_like_multi_step_visual_request(spoken) {
                let (reply_opt, live_img) = try_window_visual(
                    backend,
                    kv,
                    cfg,
                    window,
                    spoken,
                    None,
                    &mut visual_calls,
                    telemetry,
                    cancel.clone(),
                )
                .await;
                if let Some(reply) = reply_opt {
                    kv.schedule_keepalive(cfg.model.clone(), 450);
                    return CompactOutcome::Completed {
                        reply,
                        verify: Some("confirmed/visual".into()),
                        compact_calls,
                        compact_final_hits,
                        visual_calls,
                    };
                }
                handoff_image = live_img;
            } else if blocked == "visual" && vision_ok {
                handoff_image =
                    capture_prewarmed_visual(backend, window, cfg.visual_max_edge).await;
            }
            return CompactOutcome::Delegate {
                compact_calls,
                compact_final_hits,
                visual_calls,
                handoff: build_compact_handoff(
                    window,
                    &projector,
                    &executed_ledger,
                    &action_counts,
                    blocked,
                ),
                handoff_image,
            };
        }

        let Some(action) = validate_decision(&plan, &view, spoken, &history) else {
            return CompactOutcome::Delegate {
                compact_calls,
                compact_final_hits,
                visual_calls,
                handoff: build_compact_handoff(
                    window,
                    &projector,
                    &executed_ledger,
                    &action_counts,
                    "validation-reject",
                ),
                handoff_image: None,
            };
        };

        if let CompactAction::Done { evidence } = action {
            kv.schedule_keepalive(cfg.model.clone(), 450);
            let reply = if !view.title.is_empty() {
                format!(
                    "已完成操作，当前窗口为「{}」（核验：{}）。",
                    view.title, evidence
                )
            } else {
                format!("已完成操作（核验：{}）。", evidence)
            };
            return CompactOutcome::Completed {
                reply,
                verify: last_verify.or_else(|| Some(format!("confirmed/{}", evidence))),
                compact_calls,
                compact_final_hits,
                visual_calls,
            };
        }

        // Verify window is still the exact foreground target before acting.
        // If a same-PID modal/child dialog took focus (e.g. unsaved close or save-as prompt),
        // project the new modal's controls and hand off to the agent instead of aborting.
        let active_now = backend
            .list_windows(true, cfg.verify_enabled)
            .await
            .ok()
            .and_then(|v| v.into_iter().find(|w| w.active));
        let Some(before_win) = active_now
            .as_ref()
            .filter(|w| w.same_identity(window))
            .cloned()
        else {
            if let Some(aw) = active_now {
                if window.pid != 0 && aw.pid == window.pid {
                    let mut modal_proj = SurfaceProjector::new();
                    if let Ok(snap) = backend.read_uia(&aw, 360, 28, false).await {
                        let _ = modal_proj.project(&snap, false);
                    }
                    return CompactOutcome::Delegate {
                        compact_calls,
                        compact_final_hits,
                        visual_calls,
                        handoff: build_compact_handoff(
                            &aw,
                            &modal_proj,
                            &executed_ledger,
                            &action_counts,
                            "same-app-modal-opened",
                        ),
                        handoff_image: None,
                    };
                }
            }
            return CompactOutcome::Completed {
                reply: "操作期间前台窗口发生变化，已停止本轮。".into(),
                verify: last_verify,
                compact_calls,
                compact_final_hits,
                visual_calls,
            };
        };

        if !telemetry.gate_action(&cancel).await {
            return CompactOutcome::Completed {
                reply: "已停止。".into(),
                verify: last_verify,
                compact_calls,
                compact_final_hits,
                visual_calls,
            };
        }

        let before_title = view.title.clone();
        let mut target_sig: Option<(String, String)> = None;
        let mut filled_text: Option<String> = None;
        let is_final;
        let mut expects_navigation = false;
        let mut fast_tab_key = false;
        let mut before_text_sig: Option<u64> = None;
        let mut uia_confirmed_after_action = false;
        let mut uia_confirmed_win: Option<WindowInfo> = None;

        let compact_watch_tok = if event_settle_enabled() {
            backend.begin_visual_watch(Some(&before_win)).await
        } else {
            None
        };
        let dispatched = match &action {
            CompactAction::Invoke { ref_id, final_step } => {
                is_final = *final_step;
                if let Some(item) = projector.find_ref(*ref_id).cloned() {
                    expects_navigation = matches!(item.kind.as_str(), "Hyperlink" | "TabItem");
                    let short_lbl: String = item.label.chars().take(28).collect();
                    let halo_opt =
                        item.bounds
                            .filter(|b| b[2] > b[0] && b[3] > b[1])
                            .map(|b| HaloTarget {
                                x: (b[0] + b[2]) / 2,
                                y: (b[1] + b[3]) / 2,
                                width: Some((b[2] - b[0]).max(24)),
                                height: Some((b[3] - b[1]).max(24)),
                                label: format!(
                                    "点击 · {}",
                                    item.label.chars().take(16).collect::<String>()
                                ),
                                style: HaloStyle::Click,
                            });
                    if cfg.confirm_destructive
                        && crate::planner::agent::is_destructive_gui_target(&item.label)
                    {
                        let risky = halo_opt.as_ref().map(|h| HaloTarget {
                            style: HaloStyle::Risky,
                            label: format!(
                                "待确认 · {}",
                                item.label.chars().take(16).collect::<String>()
                            ),
                            ..h.clone()
                        });
                        if let Some(ref rh) = risky {
                            backend.emit_halo(rh);
                        }
                        let dec = backend
                            .request_confirmation(&ConfirmRequest {
                                action_label: format!("点击「{}」", short_lbl),
                                detail: "此操作将发送内容或执行不可逆修改，请确认是否继续".into(),
                                timeout_secs: 10,
                                target: risky,
                            })
                            .await;
                        backend.clear_halo();
                        if dec != ConfirmDecision::Confirmed {
                            if dec == ConfirmDecision::Stopped {
                                cancel.cancel();
                            }
                            return CompactOutcome::Completed {
                                reply: format!("已在本地确认门禁取消高危操作「{}」。", short_lbl),
                                verify: Some("cancelled/confirm_gate".into()),
                                compact_calls,
                                compact_final_hits,
                                visual_calls,
                            };
                        }
                    }
                    telemetry.action(format!("点击「{}」", short_lbl));
                    if let Some(ref ch) = halo_opt {
                        backend.emit_halo(ch);
                    }
                    let already_sel = item.label.contains("[selected]");
                    target_sig = Some((item.kind.clone(), item.label.clone()));
                    if cfg.verify_enabled && !expects_navigation && !already_sel {
                        before_text_sig = backend
                            .read_uia(&before_win, 400, 28, true)
                            .await
                            .ok()
                            .map(|s| uia_snapshot_fingerprint(&s));
                    }
                    let ok = backend
                        .invoke_uia(&before_win, &item.key, item.select_only)
                        .await
                        .unwrap_or(false);
                    if !ok {
                        backend
                            .click_uia(&before_win, &item.key)
                            .await
                            .unwrap_or(false)
                    } else if cfg.verify_enabled && !already_sel {
                        // Some Electron/WebView controls return S_OK on UIA Invoke/Select without
                        // firing their JS click handler; probe for visual/title OR accessibility
                        // tree change before falling back to a real pointer click (avoids
                        // double-clicking small buttons whose pixel delta is below 48x32 luma).
                        tokio::time::sleep(Duration::from_millis(140)).await;
                        let active_after = backend
                            .list_windows(true, true)
                            .await
                            .ok()
                            .and_then(|v| v.into_iter().find(|w| w.active && !w.min));
                        let verdict = active_after
                            .as_ref()
                            .map(|aw| assess_change(&before_win, aw).verdict);
                        if verdict == Some(Verdict::Unchanged) {
                            let aw_ref = active_after.as_ref().unwrap_or(&before_win);
                            let a11y_changed = if let Some(prev_tsig) = before_text_sig {
                                backend
                                    .read_uia(aw_ref, 400, 28, true)
                                    .await
                                    .ok()
                                    .map(|s| uia_snapshot_fingerprint(&s) != prev_tsig)
                                    .unwrap_or(false)
                            } else {
                                backend
                                    .read_uia(aw_ref, 700, 42, false)
                                    .await
                                    .ok()
                                    .map(|s| uia_snapshot_fingerprint(&s) != last_uia_sig)
                                    .unwrap_or(false)
                            };
                            if a11y_changed {
                                uia_confirmed_after_action = true;
                                uia_confirmed_win = active_after;
                            } else {
                                let _ = backend.click_uia(&before_win, &item.key).await;
                            }
                        } else if verdict == Some(Verdict::Confirmed) {
                            uia_confirmed_win = active_after;
                        }
                        true
                    } else {
                        true
                    }
                } else {
                    false
                }
            }
            CompactAction::Fill {
                ref_id,
                text,
                submit,
                invoke,
                final_step,
            } => {
                is_final = *final_step;
                expects_navigation = *submit || invoke.is_some();
                filled_text = Some(text.clone());
                if let Some(field) = projector.find_ref(*ref_id).cloned() {
                    let clip_txt: String = text.chars().take(22).collect();
                    let suffix = if *submit || invoke.is_some() {
                        " 并提交"
                    } else {
                        ""
                    };
                    telemetry.action(format!("输入「{}」{}", clip_txt, suffix));
                    let typed = if field.kind == "Document" {
                        let clicked = backend
                            .click_uia(&before_win, &field.key)
                            .await
                            .unwrap_or(false);
                        if clicked {
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            backend.paste_text(&before_win, text).await.unwrap_or(false)
                        } else {
                            false
                        }
                    } else {
                        let via_val = backend
                            .set_value_uia(&before_win, &field.key, text)
                            .await
                            .unwrap_or(false);
                        if via_val {
                            true
                        } else {
                            let clicked = backend
                                .click_uia(&before_win, &field.key)
                                .await
                                .unwrap_or(false);
                            if clicked {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                let _ = backend
                                    .send_keys(&before_win, &[("a".into(), vec!["ctrl".into()])])
                                    .await;
                                tokio::time::sleep(Duration::from_millis(40)).await;
                                backend.paste_text(&before_win, text).await.unwrap_or(false)
                            } else {
                                false
                            }
                        }
                    };
                    if !typed {
                        false
                    } else if let Some(inv_ref) = invoke {
                        if let Some(btn) = projector.find_ref(*inv_ref).cloned() {
                            if cfg.confirm_destructive
                                && crate::planner::agent::is_destructive_gui_target(&btn.label)
                            {
                                let short_b: String = btn.label.chars().take(28).collect();
                                let risky =
                                    btn.bounds.filter(|b| b[2] > b[0] && b[3] > b[1]).map(|b| {
                                        HaloTarget {
                                            x: (b[0] + b[2]) / 2,
                                            y: (b[1] + b[3]) / 2,
                                            width: Some((b[2] - b[0]).max(24)),
                                            height: Some((b[3] - b[1]).max(24)),
                                            label: format!(
                                                "待确认 · {}",
                                                btn.label.chars().take(16).collect::<String>()
                                            ),
                                            style: HaloStyle::Risky,
                                        }
                                    });
                                if let Some(ref rh) = risky {
                                    backend.emit_halo(rh);
                                }
                                let dec = backend
                                    .request_confirmation(&ConfirmRequest {
                                        action_label: format!("点击「{}」", short_b),
                                        detail: "此操作将发送内容或执行不可逆修改，请确认是否继续".into(),
                                        timeout_secs: 10,
                                        target: risky,
                                    })
                                    .await;
                                backend.clear_halo();
                                if dec != ConfirmDecision::Confirmed {
                                    if dec == ConfirmDecision::Stopped {
                                        cancel.cancel();
                                    }
                                    return CompactOutcome::Completed {
                                        reply: format!(
                                            "已在本地确认门禁取消高危操作「{}」。",
                                            short_b
                                        ),
                                        verify: Some("cancelled/confirm_gate".into()),
                                        compact_calls,
                                        compact_final_hits,
                                        visual_calls,
                                    };
                                }
                            }
                            target_sig = Some((btn.kind.clone(), btn.label.clone()));
                            let ok = backend
                                .invoke_uia(&before_win, &btn.key, btn.select_only)
                                .await
                                .unwrap_or(false);
                            if ok {
                                true
                            } else {
                                backend
                                    .click_uia(&before_win, &btn.key)
                                    .await
                                    .unwrap_or(false)
                            }
                        } else {
                            false
                        }
                    } else if *submit {
                        tokio::time::sleep(Duration::from_millis(70)).await;
                        backend
                            .send_keys(&before_win, &[("enter".into(), vec![])])
                            .await
                            .unwrap_or(false)
                    } else {
                        true
                    }
                } else {
                    false
                }
            }
            CompactAction::Scroll {
                direction,
                final_step,
            } => {
                is_final = *final_step;
                telemetry.action(if direction == "down" {
                    "向下滚动页面"
                } else {
                    "向上滚动页面"
                });
                let delta = if direction == "down" { -10 } else { 10 };
                backend
                    .scroll_window(&before_win, delta)
                    .await
                    .unwrap_or(false)
            }
            CompactAction::Key { name, final_step } => {
                is_final = *final_step;
                telemetry.action(format!("快捷键 · {}", name));
                fast_tab_key = matches!(name.as_str(), "closeTab" | "previousTab" | "nextTab");
                expects_navigation =
                    fast_tab_key || matches!(name.as_str(), "newTab" | "back" | "forward");
                if let Some(chord) = lookup_compact_key(name) {
                    backend
                        .send_keys(&before_win, &[chord])
                        .await
                        .unwrap_or(false)
                } else {
                    false
                }
            }
            CompactAction::Done { .. } => unreachable!(),
        };

        if !dispatched {
            return CompactOutcome::Delegate {
                compact_calls,
                compact_final_hits,
                visual_calls,
                handoff: build_compact_handoff(
                    window,
                    &projector,
                    &executed_ledger,
                    &action_counts,
                    "dispatch-failed",
                ),
                handoff_image: None,
            };
        }
        telemetry.record_action();

        // Fast-path completion for `final: true` without extra UIA tree crawl + extra LLM round-trip
        let is_web_doc = projector.has_doc;
        if is_final {
            if !expects_navigation {
                if uia_confirmed_after_action {
                    let title = uia_confirmed_win
                        .as_ref()
                        .map(|w| w.title.as_str())
                        .unwrap_or(before_win.title.as_str());
                    if !is_transient_title(title) {
                        compact_final_hits += 1;
                        kv.schedule_keepalive(cfg.model.clone(), 450);
                        return CompactOutcome::Completed {
                            reply: format!("已完成操作（{}）。", title),
                            verify: Some("confirmed/uia".into()),
                            compact_calls,
                            compact_final_hits,
                            visual_calls,
                        };
                    }
                }
                let fallback_ms = if is_web_doc { 180 } else { 70 };
                if let Some(tok) = compact_watch_tok {
                    if backend
                        .wait_for_visual_settle(
                            Some(&before_win),
                            tok,
                            EVENT_SETTLE_QUIET_MS,
                            fallback_ms,
                            if is_web_doc { 95 } else { 65 },
                        )
                        .await
                        .is_none()
                    {
                        tokio::time::sleep(Duration::from_millis(fallback_ms)).await;
                    }
                } else {
                    tokio::time::sleep(Duration::from_millis(fallback_ms)).await;
                }
                if let Some(after_win) = backend
                    .list_windows(true, cfg.verify_enabled)
                    .await
                    .ok()
                    .and_then(|v| v.into_iter().find(|w| w.active && !w.min))
                {
                    let check = assess_change(&before_win, &after_win);
                    let vstr = format!("{}/{}", verdict_str(check.verdict), check.signal);
                    if !is_transient_title(&after_win.title)
                        && (check.verdict == Verdict::Confirmed || filled_text.is_some())
                    {
                        compact_final_hits += 1;
                        kv.schedule_keepalive(cfg.model.clone(), 450);
                        return CompactOutcome::Completed {
                            reply: format!("已完成操作（{}）。", after_win.title),
                            verify: Some(vstr),
                            compact_calls,
                            compact_final_hits,
                            visual_calls,
                        };
                    }
                    // Small buttons / toggles may update DOM/UIA text or focus without moving
                    // enough cells in the 48x32 luma grid; confirm via accessibility tree diff.
                    if !is_transient_title(&after_win.title) {
                        let a11y_changed = if let Some(prev_tsig) = before_text_sig {
                            backend
                                .read_uia(&after_win, 400, 28, true)
                                .await
                                .ok()
                                .map(|s| uia_snapshot_fingerprint(&s) != prev_tsig)
                                .unwrap_or(false)
                        } else if matches!(&action, CompactAction::Invoke { .. }) {
                            backend
                                .read_uia(&after_win, 700, 42, false)
                                .await
                                .ok()
                                .map(|s| uia_snapshot_fingerprint(&s) != last_uia_sig)
                                .unwrap_or(false)
                        } else {
                            false
                        };
                        if a11y_changed {
                            compact_final_hits += 1;
                            kv.schedule_keepalive(cfg.model.clone(), 450);
                            return CompactOutcome::Completed {
                                reply: format!("已完成操作（{}）。", after_win.title),
                                verify: Some("confirmed/uia".into()),
                                compact_calls,
                                compact_final_hits,
                                visual_calls,
                            };
                        }
                    }
                }
            } else {
                // Poll foreground title past transient loading titles; tab keys & native apps settle quickly.
                let (poll_iters, poll_ms) = if fast_tab_key {
                    (12, 45)
                } else if is_web_doc {
                    (32, 90)
                } else {
                    (8, 45)
                };
                let mut confirmed_title: Option<WindowInfo> = None;
                for _ in 0..poll_iters {
                    tokio::time::sleep(Duration::from_millis(poll_ms)).await;
                    if cancel.is_cancelled() {
                        break;
                    }
                    if let Some(cur) = backend
                        .list_windows(true, false)
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|w| w.active && !w.min))
                    {
                        if cur.title != before_win.title && !is_transient_title(&cur.title) {
                            confirmed_title = Some(cur);
                            break;
                        }
                    }
                }
                if let Some(after_win) = confirmed_title {
                    let blocked_search =
                        is_open_only_request(spoken) && is_search_results_title(&after_win.title);
                    if !blocked_search {
                        compact_final_hits += 1;
                        kv.schedule_keepalive(cfg.model.clone(), 450);
                        return CompactOutcome::Completed {
                            reply: format!("已完成，当前页面为「{}」。", after_win.title),
                            verify: Some("confirmed/title".into()),
                            compact_calls,
                            compact_final_hits,
                            visual_calls,
                        };
                    }
                } else if let Some(after_win) = backend
                    .list_windows(true, cfg.verify_enabled)
                    .await
                    .ok()
                    .and_then(|v| v.into_iter().find(|w| w.active && !w.min))
                {
                    let check = assess_change(&before_win, &after_win);
                    if check.verdict == Verdict::Confirmed
                        && !is_transient_title(&after_win.title)
                        && !(is_open_only_request(spoken)
                            && is_search_results_title(&after_win.title))
                    {
                        compact_final_hits += 1;
                        kv.schedule_keepalive(cfg.model.clone(), 450);
                        return CompactOutcome::Completed {
                            reply: format!("已完成操作，页面已更新（{}）。", after_win.title),
                            verify: Some(format!("confirmed/{}", check.signal)),
                            compact_calls,
                            compact_final_hits,
                            visual_calls,
                        };
                    }
                }
            }
        }

        // Standard post-action settle and UIA re-read.
        // Tab closes need ~150 ms so browser tab-strip animation finishes before re-reading
        // `[tab i/N]` indices; other tab switches & native apps settle quickly.
        let is_close_tab_key = matches!(&action, CompactAction::Key { name, .. } if name == "closeTab");
        if expects_navigation {
            let (poll_iters, poll_ms, dom_settle_ms) = if is_close_tab_key {
                (12, 45, 150)
            } else if fast_tab_key {
                (12, 45, 0)
            } else if is_web_doc {
                (20, 100, 360)
            } else {
                (5, 45, 0)
            };
            let mut changed = false;
            for _ in 0..poll_iters {
                tokio::time::sleep(Duration::from_millis(poll_ms)).await;
                if cancel.is_cancelled() {
                    break;
                }
                if let Some(cur) = backend
                    .list_windows(true, false)
                    .await
                    .ok()
                    .and_then(|v| v.into_iter().find(|w| w.active && !w.min))
                {
                    if cur.title != before_win.title && !is_transient_title(&cur.title) {
                        changed = true;
                        break;
                    }
                }
            }
            if changed && dom_settle_ms > 0 {
                // Brief settle so DOM links finish painting after title updates
                tokio::time::sleep(Duration::from_millis(dom_settle_ms)).await;
            }
        } else {
            let fallback_ms = if is_web_doc { 200 } else { 75 };
            if let Some(tok) = compact_watch_tok {
                if backend
                    .wait_for_visual_settle(
                        Some(&before_win),
                        tok,
                        EVENT_SETTLE_QUIET_MS,
                        fallback_ms,
                        if is_web_doc { 95 } else { 65 },
                    )
                    .await
                    .is_none()
                {
                    tokio::time::sleep(Duration::from_millis(fallback_ms)).await;
                }
            } else {
                tokio::time::sleep(Duration::from_millis(fallback_ms)).await;
            }
        }

        let after_win = backend
            .list_windows(true, cfg.verify_enabled)
            .await
            .ok()
            .and_then(|v| v.into_iter().find(|w| w.active && !w.min));
        let target_for_uia = after_win.as_ref().unwrap_or(&before_win);
        let Ok(next_snap) = backend.read_uia(target_for_uia, 700, 42, false).await else {
            return CompactOutcome::Delegate {
                compact_calls,
                compact_final_hits,
                visual_calls,
                handoff: build_compact_handoff(
                    window,
                    &projector,
                    &executed_ledger,
                    &action_counts,
                    "uia-read-failed",
                ),
                handoff_image: None,
            };
        };
        let next_uia_sig = uia_snapshot_fingerprint(&next_snap);
        let uia_sig_changed = uia_confirmed_after_action || next_uia_sig != last_uia_sig;
        last_uia_sig = next_uia_sig;
        let mut next_patch = projector.project(&next_snap, false);
        let a11y_changed = uia_sig_changed || next_patch.changed == Some(true);

        let already_selected_invoke = matches!(&action, CompactAction::Invoke { .. })
            && target_sig
                .as_ref()
                .map(|(_, l)| l.contains("[selected]"))
                .unwrap_or(false);
        let mut visual_changed = false;
        let mut verify_tag = "uncertain".to_string();
        if let Some(aw) = &after_win {
            let check = assess_change(&before_win, aw);
            let effective_verdict =
                if already_selected_invoke || check.verdict == Verdict::Confirmed || a11y_changed {
                    Verdict::Confirmed
                } else {
                    check.verdict
                };
            let effective_signal = if check.verdict != Verdict::Confirmed && a11y_changed {
                "uia"
            } else {
                check.signal.as_str()
            };
            verify_tag = verdict_str(effective_verdict).to_string();
            visual_changed = check.verdict == Verdict::Confirmed;
            last_verify = Some(format!("{}/{}", verify_tag, effective_signal));
            if !already_selected_invoke && budget.record(effective_verdict) {
                return CompactOutcome::Delegate {
                    compact_calls,
                    compact_final_hits,
                    visual_calls,
                    handoff: build_compact_handoff(
                        window,
                        &projector,
                        &executed_ledger,
                        &action_counts,
                        "verify-budget",
                    ),
                    handoff_image: None,
                };
            }
        }

        if next_patch.changed != Some(true) && (visual_changed || uia_sig_changed) {
            next_patch.changed = Some(true);
        }
        next_patch.filled = filled_text.clone();
        next_patch.verify = Some(verify_tag);
        view = merge_view(Some(&view), &next_patch);
        view.visual_changed = visual_changed;

        let (count_key, base_desc) = match &action {
            CompactAction::Invoke { ref_id, .. } => {
                let lbl: String = target_sig
                    .as_ref()
                    .map(|(_, l)| l.chars().take(40).collect())
                    .unwrap_or_default();
                (
                    "invoke".to_string(),
                    format!("invoke(#{}, \"{}\")", ref_id, lbl),
                )
            }
            CompactAction::Fill {
                ref_id,
                text,
                submit,
                ..
            } => {
                let txt: String = text.chars().take(32).collect();
                (
                    "fill".to_string(),
                    format!("fill(#{}, \"{}\", submit={})", ref_id, txt, submit),
                )
            }
            CompactAction::Scroll { direction, .. } => {
                let k = format!("scroll({})", direction);
                (k.clone(), k)
            }
            CompactAction::Key { name, .. } => {
                let k = format!("key({})", name);
                (k.clone(), k)
            }
            CompactAction::Done { .. } => ("done".to_string(), "done".into()),
        };
        *action_counts.entry(count_key).or_insert(0) += 1;
        let b_short: String = before_title.chars().take(52).collect();
        let a_short: String = next_patch.title.chars().take(52).collect();
        let transition = if already_selected_invoke {
            format!("already selected: \"{}\"", a_short)
        } else if b_short != a_short && !a_short.is_empty() {
            format!("\"{}\" -> \"{}\"", b_short, a_short)
        } else {
            format!("title unchanged: \"{}\"", a_short)
        };
        executed_ledger.push(format!(
            "{}. {} [{}]",
            executed_ledger.len() + 1,
            base_desc,
            transition
        ));

        let mut step_payload = json!({
            "executed": executed_ledger,
            "counts": action_counts,
            "screen": next_patch
        });
        if fast_tab_key
            || target_sig
                .as_ref()
                .is_some_and(|(k, _)| k == "TabItem")
        {
            let mut open_tabs = Vec::new();
            let tab_total = next_snap
                .elements
                .iter()
                .filter(|e| {
                    !e.inside_doc
                        && e.enabled
                        && e.kind == "TabItem"
                        && !e.name.trim().is_empty()
                })
                .count();
            let mut idx = 0usize;
            for el in &next_snap.elements {
                if !el.inside_doc
                    && el.enabled
                    && el.kind == "TabItem"
                    && !el.name.trim().is_empty()
                {
                    idx += 1;
                    let sel = if el.selected { " [selected]" } else { "" };
                    open_tabs.push(format!(
                        "[{}/{}]{} {}",
                        idx,
                        tab_total.max(idx),
                        sel,
                        el.name.trim().chars().take(48).collect::<String>()
                    ));
                }
            }
            if !open_tabs.is_empty() {
                step_payload["open_tabs"] = json!(open_tabs);
            }
        }
        turn_msgs.push(json!({"role": "assistant", "content": raw_content}));
        turn_msgs.push(json!({
            "role": "user",
            "content": step_payload.to_string()
        }));
        history.push(CompactHistoryEntry {
            action,
            before_title,
            target_sig,
        });
    }

    CompactOutcome::Delegate {
        compact_calls,
        compact_final_hits,
        visual_calls,
        handoff: build_compact_handoff(
            window,
            &projector,
            &executed_ledger,
            &action_counts,
            "step-limit",
        ),
        handoff_image: None,
    }
}

/// Returns `(completed_reply, live_unmutated_screenshot_for_handoff)`.
/// When vision declines with `{"blocked":true}` (e.g. visual Q&A / reading / multi-step task),
/// the already-captured live window screenshot is returned so the escalated `agent` can inspect
/// it directly on Turn 1 without taking a duplicate screenshot.
#[allow(clippy::too_many_arguments)]
async fn try_window_visual(
    backend: &dyn DesktopBackend,
    kv: &KvMemClient,
    cfg: &EngineConfig,
    window: &WindowInfo,
    spoken: &str,
    prewarm_visual: Option<&PrewarmedVisual>,
    visual_calls: &mut usize,
    telemetry: &TurnTelemetry,
    cancel: CancellationToken,
) -> (Option<String>, Option<PrewarmedVisual>) {
    let visual = match prewarm_visual {
        Some(pv) if !pv.data_url.is_empty() => pv.clone(),
        _ => match capture_prewarmed_visual(backend, window, cfg.visual_max_edge).await {
            Some(pv) => pv,
            None => return (None, None),
        },
    };
    let prompt = format!(
        "User spoken request: {}\nActive window title: {}\nLocate the exact single clickable target (returning point, tight box, and label) or return {{\"blocked\":true}}.",
        serde_json::to_string(spoken).unwrap_or_default(),
        serde_json::to_string(&window.title).unwrap_or_default(),
    );
    *visual_calls += 1;
    let Some(hit) = query_vision_hit(
        kv,
        &cfg.model,
        WINDOW_VISUAL_POLICY,
        &prompt,
        &visual.data_url,
        8,
        992,
        cancel.clone(),
    )
    .await
    else {
        return (None, Some(visual));
    };
    let coarse_pt = hit.point;
    let mut label = hit.label;
    let Some(before) = backend
        .list_windows(true, cfg.verify_enabled)
        .await
        .ok()
        .and_then(|v| v.into_iter().find(|w| w.active && w.same_identity(window)))
    else {
        return (None, None);
    };

    let mut final_pt = coarse_pt;
    let win_bounds: Option<[i32; 4]> = before.bounds.as_deref().and_then(|b| {
        let nums: Vec<i32> = b.split(',').filter_map(|p| p.trim().parse().ok()).collect();
        if nums.len() == 4 && nums[2] > nums[0] && nums[3] > nums[1] {
            Some([nums[0], nums[1], nums[2], nums[3]])
        } else {
            None
        }
    });

    if cfg.window_visual_refine {
        if let Some(wb) = win_bounds {
            if needs_crop_refinement(hit.box_norm, wb) {
                telemetry.observe(format!(
                    "放大局部精定位 · {}",
                    if label.is_empty() {
                        "目标控件"
                    } else {
                        label.as_str()
                    }
                ));
                let (cx, cy) = map_point(coarse_pt, wb);
                let crop_sz = (((wb[2] - wb[0]) as f64) * 0.20)
                    .round()
                    .clamp(520.0, 640.0) as u32;
                if let Ok(crop) = backend.crop_screen(cx, cy, crop_sz).await {
                    if cancel.is_cancelled() {
                        return (None, None);
                    }
                    let cw = (crop.crop_bounds[2] - crop.crop_bounds[0]).max(1) as f64;
                    let ch = (crop.crop_bounds[3] - crop.crop_bounds[1]).max(1) as f64;
                    let anchor_nx = (((cx - crop.crop_bounds[0]) as f64 * 1000.0) / cw)
                        .round()
                        .clamp(1.0, 999.0) as i32;
                    let anchor_ny = (((cy - crop.crop_bounds[1]) as f64 * 1000.0) / ch)
                        .round()
                        .clamp(1.0, 999.0) as i32;
                    let marked_crop =
                        annotate_crop_anchor_ticks(&crop.image_data_url, anchor_nx, anchor_ny);
                    let refine_prompt = format!(
                        "User spoken request: {}\nCandidate target from full window: {}\nCoarse full-window anchor in THIS crop: ({}, {}) — marked by the red tick marks on the 4 outer edges. Stay on the row/group near y={} unless it is blank space, and return the exact visual center of the requested target (or {{\"blocked\":true}} if absent).",
                        serde_json::to_string(spoken).unwrap_or_default(),
                        serde_json::to_string(if label.is_empty() {
                            "target control"
                        } else {
                            &label
                        })
                        .unwrap_or_default(),
                        anchor_nx,
                        anchor_ny,
                        anchor_ny,
                    );
                    *visual_calls += 1;
                    if let Some((fine_pt, fine_label)) = query_vision_point(
                        kv,
                        &cfg.model,
                        WINDOW_REFINE_POLICY,
                        &refine_prompt,
                        &marked_crop,
                        2,
                        998,
                        cancel.clone(),
                    )
                    .await
                    {
                        let (fx, fy) = map_point(fine_pt, crop.crop_bounds);
                        let rx = (((fx - wb[0]) as f64 * 1000.0) / (wb[2] - wb[0]) as f64)
                            .round()
                            .clamp(4.0, 996.0) as i32;
                        let ry = (((fy - wb[1]) as f64 * 1000.0) / (wb[3] - wb[1]) as f64)
                            .round()
                            .clamp(4.0, 996.0) as i32;
                        final_pt = [rx, ry];
                        if !fine_label.is_empty() {
                            label = fine_label;
                        }
                    } else {
                        return (None, Some(visual));
                    }
                }
            }
        }
    }
    if !telemetry.gate_action(&cancel).await {
        return (None, None);
    }
    telemetry.action(format!(
        "视觉点击 · {}",
        if label.is_empty() {
            "目标位置"
        } else {
            label.as_str()
        }
    ));
    telemetry.record_action();
    let confirm_lbl = if cfg.confirm_destructive {
        crate::planner::agent::visual_click_confirm_label(
            &label,
            &label,
            None,
            spoken,
            crate::types::MouseButton::Left,
            false,
        )
    } else {
        None
    };
    if let Some(lbl) = confirm_lbl {
        let risky = win_bounds.map(|wb| {
            let (hx, hy) = map_point(final_pt, wb);
            HaloTarget {
                x: hx,
                y: hy,
                width: Some(180),
                height: Some(36),
                label: format!("待确认 · {}", lbl.chars().take(16).collect::<String>()),
                style: HaloStyle::Risky,
            }
        });
        if let Some(ref rh) = risky {
            backend.emit_halo(rh);
        }
        let dec = backend
            .request_confirmation(&ConfirmRequest {
                action_label: format!("点击「{}」", lbl),
                detail: "此操作将发送内容或执行不可逆修改，请确认是否继续".into(),
                timeout_secs: 10,
                target: risky,
            })
            .await;
        backend.clear_halo();
        if dec != ConfirmDecision::Confirmed {
            if dec == ConfirmDecision::Stopped {
                cancel.cancel();
            }
            return (
                Some(format!("已在本地确认门禁取消高危操作「{}」。", lbl)),
                None,
            );
        }
    } else if let Some(wb) = win_bounds {
        let (hx, hy) = map_point(final_pt, wb);
        let preview = HaloTarget {
            x: hx,
            y: hy,
            width: Some(44),
            height: Some(36),
            label: if label.is_empty() {
                "准备点击".into()
            } else {
                format!("准备点击 · {}", label.chars().take(12).collect::<String>())
            },
            style: HaloStyle::Preview,
        };
        backend.emit_halo(&preview);
    }
    let vclick_watch_tok = if event_settle_enabled() {
        backend.begin_visual_watch(Some(&before)).await
    } else {
        None
    };
    if !backend
        .click_window_relative(&before, final_pt[0], final_pt[1])
        .await
        .unwrap_or(false)
    {
        return (None, None);
    }
    if let Some(wb) = win_bounds {
        let (hx, hy) = map_point(final_pt, wb);
        backend.emit_halo(&HaloTarget {
            x: hx,
            y: hy,
            width: Some(36),
            height: Some(36),
            label: if label.is_empty() {
                "点击".into()
            } else {
                label.clone()
            },
            style: HaloStyle::Click,
        });
    }
    // Adaptive early-exit settle: native apps repaint/retitle in <80ms; keep full 500ms budget
    // before falling through to browser navigation polling.
    let mut after: Option<WindowInfo> = None;
    let settled_by_event = if let Some(tok) = vclick_watch_tok {
        backend
            .wait_for_visual_settle(Some(&before), tok, EVENT_SETTLE_QUIET_MS, 220, 95)
            .await
            .is_some()
    } else {
        false
    };
    if settled_by_event {
        after = backend
            .list_windows(true, cfg.verify_enabled)
            .await
            .ok()
            .and_then(|v| v.into_iter().find(|w| w.active && !w.min));
    } else {
        for delay_ms in [80u64, 100, 140, 180] {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            if let Some(cur) = backend
                .list_windows(true, cfg.verify_enabled)
                .await
                .ok()
                .and_then(|v| v.into_iter().find(|w| w.active && !w.min))
            {
                let confirmed = assess_change(&before, &cur).verdict == Verdict::Confirmed
                    && !is_transient_title(&cur.title);
                after = Some(cur);
                if confirmed {
                    break;
                }
            }
        }
    }
    let Some(mut after) = after else {
        return (None, None);
    };
    // If click hasn't visibly navigated yet (e.g. browser opening a new tab), briefly poll up to 1.2s
    if assess_change(&before, &after).verdict == Verdict::Unchanged
        && !is_transient_title(&after.title)
    {
        let wait_deadline = std::time::Instant::now() + Duration::from_millis(1200);
        while std::time::Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(240)).await;
            if let Some(cur) = backend
                .list_windows(true, cfg.verify_enabled)
                .await
                .ok()
                .and_then(|v| v.into_iter().find(|w| w.active && !w.min))
            {
                let v = assess_change(&before, &cur).verdict;
                after = cur;
                if v == Verdict::Confirmed || is_transient_title(&after.title) {
                    break;
                }
            }
        }
    }
    if is_transient_title(&after.title) {
        let deadline = std::time::Instant::now() + Duration::from_millis(4500);
        while std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Some(cur) = backend
                .list_windows(true, cfg.verify_enabled)
                .await
                .ok()
                .and_then(|v| v.into_iter().find(|w| w.active && !w.min))
            {
                let settled = !is_transient_title(&cur.title);
                after = cur;
                if settled {
                    break;
                }
            }
        }
    }
    let check = assess_change(&before, &after);
    if check.verdict == Verdict::Confirmed {
        let name = if label.is_empty() {
            "目标控件"
        } else {
            label.as_str()
        };
        if !after.title.is_empty() && after.title != before.title {
            (
                Some(format!(
                    "已点击「{}」，当前页面已更新为「{}」。",
                    name, after.title
                )),
                None,
            )
        } else {
            (
                Some(format!("已点击「{}」，并确认界面已更新。", name)),
                None,
            )
        }
    } else {
        (None, Some(visual))
    }
}

fn verdict_str(v: Verdict) -> &'static str {
    match v {
        Verdict::Confirmed => "confirmed",
        Verdict::Unchanged => "unchanged",
        Verdict::Uncertain => "uncertain",
    }
}
