use crate::planner::agent::{
    assemble_send_keys_chords, attach_ui_diff, format_visible_controls, is_destructive_gui_target,
    project_control_rows, resolve_window_arg,
};
use crate::runtime::engine::DesktopEngine;
use crate::types::{
    ConfirmDecision, ConfirmRequest, DesktopBackend, EngineConfig, HaloStyle, HaloTarget,
    MouseButton, WindowAction, WindowInfo,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MCP_DEFAULT_PROTOCOL: &str = "2024-11-05";
const MCP_SUPPORTED_PROTOCOLS: &[&str] = &["2024-11-05", "2025-03-26"];

pub type VoidHook = Arc<dyn Fn() + Send + Sync>;

/// High-speed, zero-dependency native Rust MCP (Model Context Protocol) JSON-RPC 2.0 server.
///
/// Exposes both:
/// - **Autonomous fast-brain execution** (`desktop_do`): delegates complete natural-language GUI
///   subtasks to KV-Dive's local AT-SPI2/UIA + KVMem engine (~1-3s, zero caller vision tokens),
/// - **Zero-vision structured accessibility primitives** (`list_windows`, `inspect_window`,
///   `act_control`),
/// - **Native-resolution visual & low-level input primitives** (`screenshot`, `click_point`,
///   `drag_point`, `send_keys`, `paste_text`, `scroll`, `window_action`, `launch_app`,
///   `overlay_annotate`), and
/// - **Real-time safety & takeover controls** (`session_status`, `session_stop`, `session_resume`).
pub struct McpServer {
    engine: Arc<DesktopEngine>,
    backend: Arc<dyn DesktopBackend>,
    cfg: EngineConfig,
    started_at: Instant,
    seq: AtomicU64,
    warmed: AtomicBool,
    paused_reason: Mutex<Option<String>>,
    ui_state: tokio::sync::Mutex<(BTreeMap<String, String>, String)>,
    release_hook: Option<VoidHook>,
    clear_cancel_hook: Option<VoidHook>,
}

impl McpServer {
    pub fn new(
        engine: Arc<DesktopEngine>,
        backend: Arc<dyn DesktopBackend>,
        cfg: EngineConfig,
    ) -> Self {
        Self {
            engine,
            backend,
            cfg,
            started_at: Instant::now(),
            seq: AtomicU64::new(0),
            warmed: AtomicBool::new(false),
            paused_reason: Mutex::new(None),
            ui_state: tokio::sync::Mutex::new((BTreeMap::new(), String::new())),
            release_hook: None,
            clear_cancel_hook: None,
        }
    }

    pub fn with_input_hooks(
        mut self,
        release_hook: VoidHook,
        clear_cancel_hook: VoidHook,
    ) -> Self {
        self.release_hook = Some(release_hook);
        self.clear_cancel_hook = Some(clear_cancel_hook);
        self
    }

    /// Pause the MCP session externally (e.g. physical mouse micro-movement takeover or double-Esc
    /// stop from the OS monitor), immediately releasing held inputs and stopping any active turn.
    pub async fn pause_external(&self, reason: &str) -> u64 {
        if let Some(ref hook) = self.release_hook {
            hook();
        }
        {
            let mut g = self
                .paused_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *g = Some(reason.to_string());
        }
        self.engine.stop_and_reset_all(reason).await
    }

    pub fn is_paused(&self) -> Option<String> {
        self.paused_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Parse and process one JSON-RPC 2.0 request/notification line.
    /// Returns `None` for notifications (requests without an `id`), per JSON-RPC 2.0 spec.
    pub async fn handle_rpc_line(&self, raw_line: &str) -> Option<Value> {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                return Some(rpc_error(
                    Value::Null,
                    -32700,
                    format!("Parse error: {}", e),
                ));
            }
        };
        let id_opt = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(|v| v.as_str()) else {
            return id_opt.map(|id| rpc_error(id, -32600, "Invalid Request: missing method".into()));
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications have no `id` and MUST NOT emit a response.
        if id_opt.is_none() || method.starts_with("notifications/") {
            if method == "notifications/cancelled" {
                let _ = self.engine.interrupt("mcp_cancelled").await;
            }
            return None;
        }
        let id = id_opt.unwrap_or(Value::Null);

        match method {
            "initialize" => {
                let client_proto = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or(MCP_DEFAULT_PROTOCOL);
                let negotiated = if MCP_SUPPORTED_PROTOCOLS.contains(&client_proto) {
                    client_proto
                } else {
                    MCP_DEFAULT_PROTOCOL
                };
                Some(rpc_ok(
                    id,
                    json!({
                        "protocolVersion": negotiated,
                        "capabilities": {
                            "tools": { "listChanged": false }
                        },
                        "serverInfo": {
                            "name": "kv-dive",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": "KV-Dive high-speed native desktop MCP server. Prefer `desktop_do` to delegate full multi-step GUI tasks to KV-Dive's local AT-SPI2/UIA + KVMem fast-brain (~1-3s, zero caller vision tokens), or use zero-vision structured `list_windows` -> `inspect_window` -> `act_control` (~0.4px accuracy). Use `screenshot` + `click_point`/`drag_point` for canvas or custom-drawn UIs. If physical takeover or `session_stop` pauses the session, inspect `session_status` and call `session_resume` after confirming intent."
                    }),
                ))
            }
            "ping" => Some(rpc_ok(id, json!({}))),
            "tools/list" => Some(rpc_ok(id, json!({ "tools": mcp_tools_schema() }))),
            "tools/call" => {
                let Some(tool_name) = params.get("name").and_then(|v| v.as_str()) else {
                    return Some(rpc_error(
                        id,
                        -32602,
                        "Invalid params: missing tool `name`".into(),
                    ));
                };
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let result = self.dispatch_tool(tool_name, &args).await;
                Some(rpc_ok(id, result))
            }
            other => Some(rpc_error(
                id,
                -32601,
                format!("Method not found: {}", other),
            )),
        }
    }

    async fn dispatch_tool(&self, name: &str, args: &Value) -> Value {
        let is_mutating = matches!(
            name,
            "desktop_do"
                | "act_control"
                | "click_point"
                | "drag_point"
                | "send_keys"
                | "paste_text"
                | "scroll"
                | "window_action"
                | "launch_app"
        );
        if is_mutating {
            if let Some(reason) = self.is_paused() {
                return mcp_tool_json(
                    json!({
                        "ok": false,
                        "paused": true,
                        "reason": reason,
                        "hint": "Session is paused by safety stop or physical takeover. Call `session_resume` to re-enable desktop actuation."
                    }),
                    true,
                );
            }
            self.seq.fetch_add(1, Ordering::SeqCst);
            if let Some(ref hook) = self.clear_cancel_hook {
                hook();
            }
        }

        let t0 = Instant::now();
        match name {
            "session_status" => {
                let paused = self.is_paused();
                let busy = self.engine.is_busy().await;
                let caps = self.engine.capabilities().await;
                let active = self
                    .backend
                    .list_windows(true, false)
                    .await
                    .ok()
                    .and_then(|v| v.into_iter().find(|w| w.active && !w.min));
                let state = if paused.is_some() {
                    "paused"
                } else if busy {
                    "busy"
                } else {
                    "idle"
                };
                mcp_tool_json(
                    json!({
                        "ok": true,
                        "state": state,
                        "paused": paused.is_some(),
                        "pause_reason": paused,
                        "seq": self.seq.load(Ordering::SeqCst),
                        "uptime_ms": self.started_at.elapsed().as_millis() as u64,
                        "os": std::env::consts::OS,
                        "kvmem_codesign": caps.has_codesign(),
                        "active_window": active.map(|w| json!({
                            "id": w.id,
                            "pid": w.pid,
                            "app": w.uwp.as_deref().unwrap_or(&w.name),
                            "title": w.title,
                            "bounds": w.bounds,
                        })),
                    }),
                    false,
                )
            }
            "session_stop" => {
                let reason = args
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("mcp_session_stop");
                let stop_ms = self.pause_external(reason).await;
                mcp_tool_json(
                    json!({
                        "ok": true,
                        "paused": true,
                        "reason": reason,
                        "stop_ms": stop_ms,
                    }),
                    false,
                )
            }
            "session_resume" => {
                {
                    let mut g = self
                        .paused_reason
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *g = None;
                }
                if let Some(ref hook) = self.clear_cancel_hook {
                    hook();
                }
                mcp_tool_json(
                    json!({
                        "ok": true,
                        "paused": false,
                        "state": "idle",
                    }),
                    false,
                )
            }
            "desktop_do" => {
                let Some(task) = args
                    .get("task")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return mcp_tool_json(json!({"ok": false, "error": "missing `task`"}), true);
                };
                if args
                    .get("reset_history")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    self.engine.reset_session().await;
                }
                if !self.warmed.swap(true, Ordering::SeqCst) {
                    let _ = self.engine.warm().await;
                }
                let out = self.engine.run(task).await;
                let kv_hit_pct = if out.prompt_tokens > 0 {
                    ((out.cached_tokens as f64 / out.prompt_tokens as f64) * 1000.0).round() / 10.0
                } else {
                    0.0
                };
                mcp_tool_json(
                    json!({
                        "ok": !out.cancelled,
                        "reply": out.reply,
                        "route": out.route,
                        "elapsed_ms": out.elapsed_ms,
                        "ttfa_ms": out.ttfa_ms,
                        "kv_hit_pct": kv_hit_pct,
                        "steps": out.steps,
                        "verify": out.verify,
                        "cancelled": out.cancelled,
                    }),
                    false,
                )
            }
            "list_windows" => {
                let fg_only = args
                    .get("foreground_only")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match self.backend.list_windows(fg_only, false).await {
                    Ok(rows) => {
                        let list: Vec<Value> = rows
                            .into_iter()
                            .filter(|w| !w.is_self_window())
                            .map(|w| {
                                json!({
                                    "id": w.id,
                                    "pid": w.pid,
                                    "app": w.uwp.as_deref().unwrap_or(&w.name),
                                    "title": w.title,
                                    "active": w.active,
                                    "minimized": w.min,
                                    "bounds": w.bounds,
                                    "folder": w.folder,
                                    "doc_path": w.doc_path,
                                })
                            })
                            .collect();
                        mcp_tool_json(
                            json!({
                                "ok": true,
                                "count": list.len(),
                                "elapsed_ms": t0.elapsed().as_millis() as u64,
                                "windows": list,
                            }),
                            false,
                        )
                    }
                    Err(e) => mcp_tool_json(json!({"ok": false, "error": e.to_string()}), true),
                }
            }
            "inspect_window" => {
                let wid = args.get("window_id").and_then(|v| v.as_str());
                let filter = args
                    .get("filter")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                let include_text = args
                    .get("include_text")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let Some(w) = resolve_window_arg(self.backend.as_ref(), wid).await else {
                    return mcp_tool_json(
                        json!({"ok": false, "error": "target window not found"}),
                        true,
                    );
                };
                match self.backend.read_uia(&w, 900, 46, include_text).await {
                    Ok(snap) => {
                        let controls_text = if filter.is_empty() {
                            format_visible_controls(&snap, 160)
                        } else {
                            project_control_rows(&snap)
                                .into_iter()
                                .map(|(_, row)| row)
                                .filter(|r| r.to_lowercase().contains(&filter))
                                .take(160)
                                .collect::<Vec<_>>()
                                .join("\n")
                        };
                        let texts: Vec<String> = if include_text {
                            snap.elements
                                .iter()
                                .filter(|e| e.kind == "Text" && !e.name.trim().is_empty())
                                .filter(|e| {
                                    filter.is_empty()
                                        || e.name.to_lowercase().contains(&filter)
                                })
                                .take(48)
                                .map(|e| e.name.trim().chars().take(120).collect())
                                .collect()
                        } else {
                            Vec::new()
                        };
                        {
                            let mut st = self.ui_state.lock().await;
                            st.0 = project_control_rows(&snap).into_iter().collect();
                            st.1 = w.id.clone();
                        }
                        mcp_tool_json(
                            json!({
                                "ok": true,
                                "window_id": snap.window_id,
                                "title": snap.title,
                                "bounds": snap.bounds,
                                "truncated": snap.truncated,
                                "elapsed_ms": t0.elapsed().as_millis() as u64,
                                "controls": controls_text,
                                "texts": texts,
                            }),
                            false,
                        )
                    }
                    Err(e) => mcp_tool_json(json!({"ok": false, "error": e.to_string()}), true),
                }
            }
            "act_control" => {
                let wid = args.get("window_id").and_then(|v| v.as_str());
                let Some(raw_key) = args.get("key").and_then(|v| v.as_str()) else {
                    return mcp_tool_json(json!({"ok": false, "error": "missing `key`"}), true);
                };
                let key = normalize_key(raw_key);
                if key.is_empty() {
                    return mcp_tool_json(json!({"ok": false, "error": "empty `key`"}), true);
                }
                let act = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("invoke");
                let Some(w) = resolve_window_arg(self.backend.as_ref(), wid).await else {
                    return mcp_tool_json(json!({"ok": false, "error": "window not found"}), true);
                };
                if w.is_self_window() {
                    return mcp_tool_json(
                        json!({"ok": false, "error": "protected assistant window"}),
                        true,
                    );
                }
                if self.cfg.confirm_destructive && matches!(act, "invoke" | "click") {
                    let row_lbl = {
                        let st = self.ui_state.lock().await;
                        st.0.get(key).cloned().unwrap_or_default()
                    };
                    if is_destructive_gui_target(&row_lbl) {
                        let dec = self
                            .backend
                            .request_confirmation(&ConfirmRequest {
                                action_label: format!("MCP act_control({})", row_lbl),
                                detail: "Destructive GUI control requires local confirmation".into(),
                                timeout_secs: 10,
                                target: None,
                            })
                            .await;
                        if dec != ConfirmDecision::Confirmed {
                            return mcp_tool_json(
                                json!({
                                    "ok": false,
                                    "cancelled_by_user": true,
                                    "control": row_lbl,
                                }),
                                true,
                            );
                        }
                    }
                }
                if !w.active {
                    let _ = self.backend.window_action(&w, WindowAction::Focus).await;
                    tokio::time::sleep(Duration::from_millis(45)).await;
                }
                let ok = match act {
                    "click" => {
                        let r = self.backend.click_uia(&w, key).await.unwrap_or(false);
                        if r {
                            true
                        } else {
                            self.backend.invoke_uia(&w, key, false).await.unwrap_or(false)
                        }
                    }
                    "select" => {
                        let r = self.backend.invoke_uia(&w, key, true).await.unwrap_or(false);
                        if r {
                            true
                        } else {
                            self.backend.click_uia(&w, key).await.unwrap_or(false)
                        }
                    }
                    "fill" => {
                        let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        let ok_v = self
                            .backend
                            .set_value_uia(&w, key, text)
                            .await
                            .unwrap_or(false);
                        if ok_v {
                            true
                        } else if self.backend.click_uia(&w, key).await.unwrap_or(false) {
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            let _ = self
                                .backend
                                .send_keys(&w, &[("a".into(), vec!["ctrl".into()])])
                                .await;
                            tokio::time::sleep(Duration::from_millis(35)).await;
                            self.backend.paste_text(&w, text).await.unwrap_or(false)
                        } else {
                            false
                        }
                    }
                    _ => {
                        let r = self.backend.invoke_uia(&w, key, false).await.unwrap_or(false);
                        if r {
                            true
                        } else {
                            self.backend.click_uia(&w, key).await.unwrap_or(false)
                        }
                    }
                };
                let mut out_text = json!({
                    "ok": ok,
                    "action": act,
                    "key": key,
                    "window_id": w.id,
                    "elapsed_ms": t0.elapsed().as_millis() as u64,
                })
                .to_string();
                if ok {
                    let mut st = self.ui_state.lock().await;
                    let (ref mut cmap, ref mut last_wid) = *st;
                    attach_ui_diff(self.backend.as_ref(), cmap, last_wid, &mut out_text).await;
                }
                let parsed: Value = serde_json::from_str(&out_text).unwrap_or_else(|_| json!({"ok": ok}));
                mcp_tool_json(parsed, !ok)
            }
            "screenshot" => {
                let full_screen = args
                    .get("full_screen")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let max_edge = args
                    .get("max_edge")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32)
                    .unwrap_or(self.cfg.visual_max_edge);
                if let Some(arr) = args.get("region").and_then(|v| v.as_array()) {
                    if arr.len() >= 3 {
                        let cx = arr[0].as_i64().unwrap_or(0) as i32;
                        let cy = arr[1].as_i64().unwrap_or(0) as i32;
                        let sz = arr[2].as_u64().unwrap_or(420).clamp(64, 1600) as u32;
                        return match self.backend.crop_screen(cx, cy, sz).await {
                            Ok(crop) => mcp_tool_with_image(
                                json!({
                                    "ok": true,
                                    "mode": "region_crop",
                                    "crop_bounds": crop.crop_bounds,
                                    "capture_ms": t0.elapsed().as_millis() as u64,
                                }),
                                &crop.image_data_url,
                            ),
                            Err(e) => {
                                mcp_tool_json(json!({"ok": false, "error": e.to_string()}), true)
                            }
                        };
                    }
                }
                if full_screen {
                    return match self.backend.capture_screen(max_edge).await {
                        Ok(sc) => mcp_tool_with_image(
                            json!({
                                "ok": true,
                                "mode": "full_screen",
                                "screen": [sc.screen.left, sc.screen.top, sc.screen.right, sc.screen.bottom],
                                "protected_count": sc.protected.len(),
                                "overlays": sc.overlays,
                                "capture_ms": t0.elapsed().as_millis() as u64,
                            }),
                            &sc.image_data_url,
                        ),
                        Err(e) => mcp_tool_json(json!({"ok": false, "error": e.to_string()}), true),
                    };
                }
                let wid = args.get("window_id").and_then(|v| v.as_str());
                let Some(w) = resolve_window_arg(self.backend.as_ref(), wid).await else {
                    return mcp_tool_json(
                        json!({"ok": false, "error": "target window not found"}),
                        true,
                    );
                };
                match self.backend.capture_window(&w, max_edge).await {
                    Ok(url) => mcp_tool_with_image(
                        json!({
                            "ok": true,
                            "mode": "window",
                            "window_id": w.id,
                            "title": w.title,
                            "bounds": w.bounds,
                            "capture_ms": t0.elapsed().as_millis() as u64,
                        }),
                        &url,
                    ),
                    Err(e) => mcp_tool_json(json!({"ok": false, "error": e.to_string()}), true),
                }
            }
            "click_point" => {
                let Some(x) = args.get("x").and_then(|v| v.as_i64()).map(|v| v as i32) else {
                    return mcp_tool_json(json!({"ok": false, "error": "missing `x`"}), true);
                };
                let Some(y) = args.get("y").and_then(|v| v.as_i64()).map(|v| v as i32) else {
                    return mcp_tool_json(json!({"ok": false, "error": "missing `y`"}), true);
                };
                let coord_mode = args
                    .get("coord_mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("window");
                if coord_mode == "screen" {
                    return match self.backend.click_screen(x, y).await {
                        Ok(res) => {
                            let ok = res.dispatched && res.blocked.is_none();
                            let clicked_control = if ok {
                                self.backend
                                    .control_at_point(res.x, res.y)
                                    .await
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                            } else {
                                None
                            };
                            let mut out = json!({
                                "ok": ok,
                                "coord_mode": "screen",
                                "x": res.x,
                                "y": res.y,
                                "blocked": res.blocked,
                                "changed": res.changed,
                                "window_gone": res.window_gone,
                                "elapsed_ms": t0.elapsed().as_millis() as u64,
                            });
                            if let Some(ctrl) = clicked_control {
                                out["clicked_control"] = json!(ctrl);
                            }
                            mcp_tool_json(out, !ok)
                        }
                        Err(e) => mcp_tool_json(json!({"ok": false, "error": e.to_string()}), true),
                    };
                }
                let wid = args.get("window_id").and_then(|v| v.as_str());
                let Some(w) = resolve_window_arg(self.backend.as_ref(), wid).await else {
                    return mcp_tool_json(json!({"ok": false, "error": "window not found"}), true);
                };
                if w.is_self_window() {
                    return mcp_tool_json(
                        json!({"ok": false, "error": "protected assistant window"}),
                        true,
                    );
                }
                let btn = match args.get("button").and_then(|v| v.as_str()).unwrap_or("left") {
                    "right" => MouseButton::Right,
                    "double" => MouseButton::Double,
                    "hover" => MouseButton::Hover,
                    _ => MouseButton::Left,
                };
                let cx = x.clamp(0, 1000);
                let cy = y.clamp(0, 1000);
                let ok = self
                    .backend
                    .click_window_relative_button(&w, cx, cy, btn)
                    .await
                    .unwrap_or(false);
                let clicked_control = if ok {
                    if let Some(wb) = w.bounds.as_deref().and_then(|b| {
                        let nums: Vec<i32> =
                            b.split(',').filter_map(|p| p.trim().parse().ok()).collect();
                        (nums.len() == 4 && nums[2] > nums[0] && nums[3] > nums[1])
                            .then_some([nums[0], nums[1], nums[2], nums[3]])
                    }) {
                        let sx = wb[0]
                            + (((wb[2] - wb[0]) as f64) * (cx as f64 / 1000.0)).round() as i32;
                        let sy = wb[1]
                            + (((wb[3] - wb[1]) as f64) * (cy as f64 / 1000.0)).round() as i32;
                        self.backend
                            .control_at_point(sx, sy)
                            .await
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut out = json!({
                    "ok": ok,
                    "coord_mode": "window",
                    "window_id": w.id,
                    "x": x,
                    "y": y,
                    "elapsed_ms": t0.elapsed().as_millis() as u64,
                });
                if let Some(ctrl) = clicked_control {
                    out["clicked_control"] = json!(ctrl);
                }
                mcp_tool_json(out, !ok)
            }
            "drag_point" => {
                let wid = args.get("window_id").and_then(|v| v.as_str());
                let (Some(fx), Some(fy), Some(tx), Some(ty)) = (
                    args.get("from_x").and_then(|v| v.as_i64()).map(|v| v as i32),
                    args.get("from_y").and_then(|v| v.as_i64()).map(|v| v as i32),
                    args.get("to_x").and_then(|v| v.as_i64()).map(|v| v as i32),
                    args.get("to_y").and_then(|v| v.as_i64()).map(|v| v as i32),
                ) else {
                    return mcp_tool_json(
                        json!({"ok": false, "error": "missing drag coordinates (from_x/from_y/to_x/to_y)"}),
                        true,
                    );
                };
                let Some(w) = resolve_window_arg(self.backend.as_ref(), wid).await else {
                    return mcp_tool_json(json!({"ok": false, "error": "window not found"}), true);
                };
                if w.is_self_window() {
                    return mcp_tool_json(
                        json!({"ok": false, "error": "protected assistant window"}),
                        true,
                    );
                }
                let ok = self
                    .backend
                    .drag_window_relative(
                        &w,
                        fx.clamp(0, 1000),
                        fy.clamp(0, 1000),
                        tx.clamp(0, 1000),
                        ty.clamp(0, 1000),
                    )
                    .await
                    .unwrap_or(false);
                mcp_tool_json(
                    json!({
                        "ok": ok,
                        "window_id": w.id,
                        "from": [fx, fy],
                        "to": [tx, ty],
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                    }),
                    !ok,
                )
            }
            "send_keys" => {
                let wid = args.get("window_id").and_then(|v| v.as_str());
                let Some(w) = resolve_window_arg(self.backend.as_ref(), wid).await else {
                    return mcp_tool_json(json!({"ok": false, "error": "window not found"}), true);
                };
                if w.is_self_window() {
                    return mcp_tool_json(
                        json!({"ok": false, "error": "protected assistant window"}),
                        true,
                    );
                }
                let mut raw_chords: Vec<(String, Vec<String>)> = Vec::new();
                if let Some(arr) = args.get("chords").and_then(|v| v.as_array()) {
                    for c in arr {
                        if let Some(k) = c.get("key").and_then(|v| v.as_str()) {
                            let mods: Vec<String> = c
                                .get("mods")
                                .and_then(|v| v.as_array())
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|x| x.as_str().map(String::from))
                                        .collect()
                                })
                                .unwrap_or_default();
                            raw_chords.push((k.to_string(), mods));
                        }
                    }
                }
                let text = args.get("text").and_then(|v| v.as_str());
                let chords = assemble_send_keys_chords(text, raw_chords);
                if chords.is_empty() {
                    return mcp_tool_json(
                        json!({"ok": false, "error": "provide `text` or `chords`"}),
                        true,
                    );
                }
                let ok = self
                    .backend
                    .send_keys(&w, &chords)
                    .await
                    .unwrap_or(false);
                mcp_tool_json(
                    json!({
                        "ok": ok,
                        "window_id": w.id,
                        "dispatched": chords.len(),
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                    }),
                    !ok,
                )
            }
            "paste_text" => {
                let wid = args.get("window_id").and_then(|v| v.as_str());
                let Some(text) = args.get("text").and_then(|v| v.as_str()) else {
                    return mcp_tool_json(json!({"ok": false, "error": "missing `text`"}), true);
                };
                let submit = args.get("submit").and_then(|v| v.as_bool()).unwrap_or(false);
                let Some(w) = resolve_window_arg(self.backend.as_ref(), wid).await else {
                    return mcp_tool_json(json!({"ok": false, "error": "window not found"}), true);
                };
                if w.is_self_window() {
                    return mcp_tool_json(
                        json!({"ok": false, "error": "protected assistant window"}),
                        true,
                    );
                }
                let mut ok = self.backend.paste_text(&w, text).await.unwrap_or(false);
                if ok && submit {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    ok = self
                        .backend
                        .send_keys(&w, &[("enter".into(), vec![])])
                        .await
                        .unwrap_or(false);
                }
                mcp_tool_json(
                    json!({
                        "ok": ok,
                        "window_id": w.id,
                        "chars": text.chars().count(),
                        "submit": submit,
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                    }),
                    !ok,
                )
            }
            "scroll" => {
                let wid = args.get("window_id").and_then(|v| v.as_str());
                let dir = args
                    .get("direction")
                    .and_then(|v| v.as_str())
                    .unwrap_or("down");
                let lines = args
                    .get("lines")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(6)
                    .clamp(1, 20) as i32;
                let Some(w) = resolve_window_arg(self.backend.as_ref(), wid).await else {
                    return mcp_tool_json(json!({"ok": false, "error": "window not found"}), true);
                };
                let delta = if dir == "up" { lines } else { -lines };
                let ok = self
                    .backend
                    .scroll_window(&w, delta)
                    .await
                    .unwrap_or(false);
                mcp_tool_json(
                    json!({
                        "ok": ok,
                        "window_id": w.id,
                        "direction": dir,
                        "lines": lines,
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                    }),
                    !ok,
                )
            }
            "window_action" => {
                let wid = args.get("window_id").and_then(|v| v.as_str());
                let act_s = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("focus");
                let act = match act_s {
                    "close" => WindowAction::Close,
                    "closeAll" => WindowAction::CloseAll,
                    "minimize" => WindowAction::Minimize,
                    "maximize" => WindowAction::Maximize,
                    "restore" => WindowAction::Restore,
                    _ => WindowAction::Focus,
                };
                let Some(w) = resolve_window_arg(self.backend.as_ref(), wid).await else {
                    return mcp_tool_json(json!({"ok": false, "error": "window not found"}), true);
                };
                if matches!(act, WindowAction::Close | WindowAction::CloseAll)
                    && w.is_self_window()
                {
                    return mcp_tool_json(
                        json!({"ok": false, "error": "protected assistant window"}),
                        true,
                    );
                }
                let pre_close_ids: HashSet<String> = if act == WindowAction::Close {
                    self.backend
                        .list_windows(false, false)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|r| r.id)
                        .collect()
                } else {
                    HashSet::new()
                };
                let ok = self.backend.window_action(&w, act).await.unwrap_or(false);
                if ok && act == WindowAction::Close {
                    let mut still_open = true;
                    let mut modal_win: Option<WindowInfo> = None;
                    for wait_ms in [110u64, 120, 140] {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                        let rows = self
                            .backend
                            .list_windows(false, false)
                            .await
                            .unwrap_or_default();
                        still_open = rows.iter().any(|r| r.id == w.id);
                        modal_win = rows
                            .iter()
                            .find(|r| {
                                !pre_close_ids.contains(&r.id)
                                    && !r.min
                                    && ((w.pid != 0 && r.pid == w.pid) || r.active)
                            })
                            .cloned();
                        if !still_open || modal_win.is_some() {
                            break;
                        }
                    }
                    let mut out_text = json!({
                        "ok": true,
                        "action": act_s,
                        "window_id": w.id,
                        "title": w.title,
                        "closed": !still_open,
                        "still_open": still_open,
                        "modal_window_id": modal_win.as_ref().map(|m| m.id.as_str()),
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                    })
                    .to_string();
                    if still_open {
                        let mut st = self.ui_state.lock().await;
                        let (ref mut cmap, ref mut last_wid) = *st;
                        if last_wid.is_empty() {
                            *last_wid = w.id.clone();
                        }
                        attach_ui_diff(self.backend.as_ref(), cmap, last_wid, &mut out_text).await;
                    }
                    let parsed: Value =
                        serde_json::from_str(&out_text).unwrap_or_else(|_| json!({"ok": true}));
                    return mcp_tool_json(parsed, false);
                }
                mcp_tool_json(
                    json!({
                        "ok": ok,
                        "action": act_s,
                        "window_id": w.id,
                        "title": w.title,
                        "elapsed_ms": t0.elapsed().as_millis() as u64,
                    }),
                    !ok,
                )
            }
            "launch_app" => {
                let Some(app_name) = args.get("name").and_then(|v| v.as_str()) else {
                    return mcp_tool_json(json!({"ok": false, "error": "missing `name`"}), true);
                };
                let alt = args.get("alt").and_then(|v| v.as_str());
                match self.backend.launch_app(app_name, alt).await {
                    Ok(Some(w)) => mcp_tool_json(
                        json!({
                            "ok": true,
                            "window_id": w.id,
                            "title": w.title,
                            "pid": w.pid,
                            "elapsed_ms": t0.elapsed().as_millis() as u64,
                        }),
                        false,
                    ),
                    Ok(None) => mcp_tool_json(
                        json!({"ok": false, "error": format!("app '{}' not found or did not open", app_name)}),
                        true,
                    ),
                    Err(e) => mcp_tool_json(json!({"ok": false, "error": e.to_string()}), true),
                }
            }
            "overlay_annotate" => {
                if args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false) {
                    self.backend.clear_halo();
                    return mcp_tool_json(json!({"ok": true, "cleared": true}), false);
                }
                let Some(x) = args.get("x").and_then(|v| v.as_i64()).map(|v| v as i32) else {
                    return mcp_tool_json(json!({"ok": false, "error": "missing `x`"}), true);
                };
                let Some(y) = args.get("y").and_then(|v| v.as_i64()).map(|v| v as i32) else {
                    return mcp_tool_json(json!({"ok": false, "error": "missing `y`"}), true);
                };
                let style = match args
                    .get("style")
                    .and_then(|v| v.as_str())
                    .unwrap_or("preview")
                {
                    "risky" => HaloStyle::Risky,
                    "click" => HaloStyle::Click,
                    _ => HaloStyle::Preview,
                };
                let halo = HaloTarget {
                    x,
                    y,
                    width: args.get("width").and_then(|v| v.as_i64()).map(|v| v as i32),
                    height: args
                        .get("height")
                        .and_then(|v| v.as_i64())
                        .map(|v| v as i32),
                    label: args
                        .get("label")
                        .and_then(|v| v.as_str())
                        .unwrap_or("MCP target")
                        .to_string(),
                    style,
                };
                self.backend.emit_halo(&halo);
                mcp_tool_json(
                    json!({"ok": true, "annotated": {"x": x, "y": y, "label": halo.label}}),
                    false,
                )
            }
            other => mcp_tool_json(
                json!({"ok": false, "error": format!("unknown tool '{}'", other)}),
                true,
            ),
        }
    }
}

fn normalize_key(raw: &str) -> &str {
    let s = raw.trim();
    if s.starts_with('[') && s.ends_with(']') && s.len() >= 2 {
        s[1..s.len() - 1].trim()
    } else {
        s
    }
}

fn split_data_url(url: &str) -> (&str, &str) {
    if let Some(rest) = url.strip_prefix("data:") {
        if let Some((meta, b64)) = rest.split_once(",") {
            let mime = meta.split(';').next().unwrap_or("image/jpeg");
            return (mime, b64);
        }
    }
    ("image/jpeg", url)
}

fn mcp_tool_json(payload: Value, is_error: bool) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": payload.to_string(),
        }],
        "isError": is_error,
    })
}

fn mcp_tool_with_image(meta: Value, data_url: &str) -> Value {
    let (mime, b64) = split_data_url(data_url);
    json!({
        "content": [
            { "type": "text", "text": meta.to_string() },
            { "type": "image", "data": b64, "mimeType": mime },
        ],
        "isError": false,
    })
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_error(id: Value, code: i32, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

pub fn mcp_tools_schema() -> Vec<Value> {
    vec![
        json!({
            "name": "desktop_do",
            "description": "Fast autonomous execution: delegate a complete natural-language desktop GUI task to KV-Dive's local AT-SPI2/UIA + KVMem fast-brain (~1-3s, zero caller vision tokens). Prefer this for multi-step UI operations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string", "description": "Natural-language desktop instruction (Chinese or English)" },
                    "reset_history": { "type": "boolean", "description": "Clear prior multi-turn KV-Dive agent history before running (default false)" }
                },
                "required": ["task"]
            }
        }),
        json!({
            "name": "list_windows",
            "description": "List open desktop windows with window_id, pid, app, title, active state, bounds, open folder, and document path (~1-5ms, zero vision tokens).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "foreground_only": { "type": "boolean", "description": "Return only the active foreground window (default false)" }
                }
            }
        }),
        json!({
            "name": "inspect_window",
            "description": "Read structured accessibility controls (AT-SPI2/UIA) and visible text from a window with exact [key] IDs and normalized @(x,y) positions (~15-30ms, zero vision tokens).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "Target window_id (defaults to active window)" },
                    "filter": { "type": "string", "description": "Optional case-insensitive substring filter" },
                    "include_text": { "type": "boolean", "description": "Include static Text nodes (default true)" }
                }
            }
        }),
        json!({
            "name": "act_control",
            "description": "Directly click, invoke, select, or fill an accessibility control by [key] from inspect_window (~0.4px precision) and return incremental UI diff / dialog_controls.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string", "description": "Control key from inspect_window (e.g. '0/1/2')" },
                    "action": { "type": "string", "enum": ["invoke", "click", "select", "fill"], "description": "Operation to perform (default 'invoke')" },
                    "text": { "type": "string", "description": "Text to enter when action='fill'" },
                    "window_id": { "type": "string", "description": "Optional target window_id" }
                },
                "required": ["key"]
            }
        }),
        json!({
            "name": "screenshot",
            "description": "Capture a native-resolution screenshot (focused window, full screen via X11 MIT-SHM, or 1:1 region crop) returning an MCP image block and bounds metadata.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "Optional window_id to capture" },
                    "full_screen": { "type": "boolean", "description": "Capture entire desktop screen (default false)" },
                    "region": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 3,
                        "maxItems": 3,
                        "description": "Optional 1:1 screen crop [center_x, center_y, size_px]"
                    },
                    "max_edge": { "type": "integer", "description": "Optional max edge downscale (0 for native 1:1)" }
                }
            }
        }),
        json!({
            "name": "click_point",
            "description": "Click at window-relative 0..1000 coordinates (coord_mode='window') or guarded screen-absolute pixels (coord_mode='screen').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "coord_mode": { "type": "string", "enum": ["window", "screen"] },
                    "button": { "type": "string", "enum": ["left", "right", "double", "hover"] },
                    "window_id": { "type": "string" }
                },
                "required": ["x", "y"]
            }
        }),
        json!({
            "name": "drag_point",
            "description": "Smooth cancellable mouse drag inside a window using 0..1000 relative coordinates with guaranteed Button1 release on cancel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from_x": { "type": "integer" },
                    "from_y": { "type": "integer" },
                    "to_x": { "type": "integer" },
                    "to_y": { "type": "integer" },
                    "window_id": { "type": "string" }
                },
                "required": ["from_x", "from_y", "to_x", "to_y"]
            }
        }),
        json!({
            "name": "send_keys",
            "description": "Send keyboard shortcut chords and/or IME-safe literal text to a window.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Literal text (supports \\n and \\t)" },
                    "chords": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "key": { "type": "string" },
                                "mods": { "type": "array", "items": { "type": "string" } }
                            },
                            "required": ["key"]
                        }
                    },
                    "window_id": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "paste_text",
            "description": "Paste UTF-8 text via native clipboard (automatically uses Ctrl+Shift+V for PTY terminal emulators).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "submit": { "type": "boolean" },
                    "window_id": { "type": "string" }
                },
                "required": ["text"]
            }
        }),
        json!({
            "name": "scroll",
            "description": "Scroll mouse wheel up or down inside a window.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "direction": { "type": "string", "enum": ["down", "up"] },
                    "lines": { "type": "integer" },
                    "window_id": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "window_action",
            "description": "Focus, maximize, minimize, restore, or close a window. On close, polls and surfaces `still_open` + `dialog_controls` if an unsaved confirmation modal appears.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["focus", "close", "closeAll", "minimize", "maximize", "restore"] },
                    "window_id": { "type": "string" }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "launch_app",
            "description": "Launch a desktop application by display name or executable.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "alt": { "type": "string" }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "overlay_annotate",
            "description": "Draw or clear a non-focus-stealing visual halo rectangle on the desktop at screen pixel coordinates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" },
                    "label": { "type": "string" },
                    "style": { "type": "string", "enum": ["preview", "click", "risky"] },
                    "clear": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "session_status",
            "description": "Inspect live session state (idle/busy/paused), physical takeover status, action sequence counter, KVMem codesign status, and active window.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "session_stop",
            "description": "Immediately cancel active automation, release all held keyboard/mouse inputs (<1ms), and pause further mutating calls until session_resume.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reason": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "session_resume",
            "description": "Resume desktop actuation after a session_stop or physical mouse/keyboard takeover pause.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
    ]
}
