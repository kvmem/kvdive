//! Line-delimited JSON evaluation server (`--eval-server`) and confirm-gate wrapper.

use super::modes::clear_os_input_cancel;
use anyhow::Result;
use kv_core::runtime::engine::DesktopEngine;
use kv_core::runtime::intent::{is_backchannel_text, is_fast_cancel_text, is_steer_prefix_text};
use kv_core::types::{
    AppEntry, ConfirmDecision, ConfirmRequest, CropCapture, DesktopBackend, FolderOp, HaloTarget,
    MouseButton, OverlayClickResult, ScreenCapture, ShellCommandResult, UiaTreeSnapshot,
    WindowAction, WindowInfo,
};
#[cfg(target_os = "macos")]
use crate::mac::{HudHandle, MacDesktopBackend as PlatformBackend};
#[cfg(target_os = "linux")]
use kv_linux::{HudHandle, LinuxDesktopBackend as PlatformBackend};
#[cfg(target_os = "windows")]
use kv_win::{HudHandle, WinDesktopBackend as PlatformBackend};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[derive(Default)]
pub struct EvalConfirmState {
    pub mode: Option<ConfirmDecision>,
    pub requests: Vec<ConfirmRequest>,
}

pub struct EvalBackendWrapper {
    pub inner: PlatformBackend,
    pub confirm: Arc<Mutex<EvalConfirmState>>,
}

#[async_trait::async_trait]
impl DesktopBackend for EvalBackendWrapper {
    async fn list_windows(
        &self,
        foreground_only: bool,
        with_frame: bool,
    ) -> Result<Vec<WindowInfo>> {
        self.inner.list_windows(foreground_only, with_frame).await
    }
    async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool> {
        self.inner.window_action(target, action).await
    }
    async fn send_keys(
        &self,
        target: &WindowInfo,
        chords: &[(String, Vec<String>)],
    ) -> Result<bool> {
        self.inner.send_keys(target, chords).await
    }
    async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool> {
        self.inner.paste_text(target, text).await
    }
    async fn scroll_window(&self, target: &WindowInfo, delta_lines: i32) -> Result<bool> {
        self.inner.scroll_window(target, delta_lines).await
    }
    async fn click_window_relative(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
    ) -> Result<bool> {
        self.inner
            .click_window_relative(target, x_thousandths, y_thousandths)
            .await
    }
    async fn click_window_relative_button(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
        button: MouseButton,
    ) -> Result<bool> {
        self.inner
            .click_window_relative_button(target, x_thousandths, y_thousandths, button)
            .await
    }
    async fn drag_window_relative(
        &self,
        target: &WindowInfo,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
    ) -> Result<bool> {
        self.inner
            .drag_window_relative(target, from_x, from_y, to_x, to_y)
            .await
    }
    async fn stroke_paths(
        &self,
        target: &WindowInfo,
        strokes: &[Vec<[i32; 2]>],
    ) -> Result<bool> {
        self.inner.stroke_paths(target, strokes).await
    }
    async fn read_uia(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot> {
        self.inner
            .read_uia(target, max_elements, max_depth, include_text)
            .await
    }
    async fn invoke_uia(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool> {
        self.inner.invoke_uia(target, key, select_only).await
    }
    async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool> {
        self.inner.set_value_uia(target, key, text).await
    }
    async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool> {
        self.inner.click_uia(target, key).await
    }
    async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String> {
        self.inner.capture_window(target, max_edge).await
    }
    async fn capture_window_gray(
        &self,
        target: &WindowInfo,
        max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        self.inner.capture_window_gray(target, max_edge).await
    }
    async fn capture_window_rgb(
        &self,
        target: &WindowInfo,
        max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        self.inner.capture_window_rgb(target, max_edge).await
    }
    async fn begin_visual_watch(&self, target: Option<&WindowInfo>) -> Option<u64> {
        self.inner.begin_visual_watch(target).await
    }
    async fn wait_for_visual_settle(
        &self,
        target: Option<&WindowInfo>,
        watch_token: u64,
        quiet_ms: u64,
        max_wait_ms: u64,
        no_change_timeout_ms: u64,
    ) -> Option<kv_core::types::VisualSettleOutcome> {
        self.inner
            .wait_for_visual_settle(
                target,
                watch_token,
                quiet_ms,
                max_wait_ms,
                no_change_timeout_ms,
            )
            .await
    }
    async fn capture_window_region(
        &self,
        target: &WindowInfo,
        region_norm: [i32; 4],
        max_edge: u32,
    ) -> Result<String> {
        self.inner
            .capture_window_region(target, region_norm, max_edge)
            .await
    }
    async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture> {
        self.inner.capture_screen(max_edge).await
    }
    async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture> {
        self.inner.crop_screen(x, y, size).await
    }
    async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult> {
        self.inner.click_screen(x, y).await
    }
    async fn list_apps(&self) -> Result<Vec<AppEntry>> {
        self.inner.list_apps().await
    }
    async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>> {
        self.inner.launch_app(query, alt).await
    }
    async fn apply_folder(&self, folder_path: &str, op: &FolderOp) -> Result<String> {
        self.inner.apply_folder(folder_path, op).await
    }
    async fn run_command(
        &self,
        command: &str,
        cwd: Option<&str>,
        timeout_ms: u64,
    ) -> Result<ShellCommandResult> {
        self.inner.run_command(command, cwd, timeout_ms).await
    }
    fn emit_halo(&self, halo: &HaloTarget) {
        self.inner.emit_halo(halo);
    }
    fn clear_halo(&self) {
        self.inner.clear_halo();
    }
    fn available_memory_mb(&self) -> Option<u64> {
        self.inner.available_memory_mb()
    }
    async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision {
        let mode = {
            let mut st = self.confirm.lock().unwrap_or_else(|e| e.into_inner());
            st.requests.push(req.clone());
            st.mode
        };
        match mode {
            Some(dec) => dec,
            None => self.inner.request_confirmation(req).await,
        }
    }
}

pub async fn run_eval_server(
    engine: Arc<DesktopEngine>,
    confirm_state: Arc<Mutex<EvalConfirmState>>,
    hud: Option<HudHandle>,
) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let mut out = io::stdout().lock();
    let mut active_async: Option<tokio::task::JoinHandle<kv_core::runtime::engine::TurnOutcome>> =
        None;
    let mut turn_counter = 0u64;
    while let Some(line) = rx.recv().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            writeln!(out, "{}", json!({"ok": false, "error": "invalid json"}))?;
            out.flush()?;
            continue;
        };
        let cmd = req.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
        match cmd {
            "capabilities" => {
                let caps = engine.capabilities().await;
                writeln!(out, "{}", json!({"ok": true, "capabilities": caps}))?;
                out.flush()?;
            }
            "warm" => {
                let ms = engine.warm().await;
                let caps = engine.capabilities().await;
                writeln!(
                    out,
                    "{}",
                    json!({
                        "ok": true,
                        "warmup_ms": ms,
                        "duplex": caps.has_codesign(),
                        "capabilities": caps
                    })
                )?;
                out.flush()?;
            }
            "speech_start" => {
                let is_active = active_async
                    .as_ref()
                    .map(|h| !h.is_finished())
                    .unwrap_or(false);
                if is_active {
                    engine.set_soft_hold(true);
                    writeln!(
                        out,
                        "{}",
                        json!({"ok": true, "action": "soft_hold", "started": false, "prefilled": false})
                    )?;
                } else {
                    let t0 = Instant::now();
                    let started = engine.on_speech_start().await;
                    let wait = req
                        .get("wait")
                        .and_then(|v| v.as_bool())
                        .unwrap_or_else(|| {
                            req.get("async")
                                .and_then(|v| v.as_bool())
                                .map(|a| !a)
                                .unwrap_or(false)
                        });
                    let prefilled = if started && wait {
                        engine.await_speech_prefill().await
                    } else {
                        false
                    };
                    let prefill_ms = t0.elapsed().as_millis() as u64;
                    let action = if prefilled {
                        "prewarmed"
                    } else if started {
                        "prewarm_spawned"
                    } else {
                        "skipped"
                    };
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "ok": true,
                            "action": action,
                            "started": started,
                            "prefilled": prefilled,
                            "info": {"prefilled": prefilled, "prefill_ms": prefill_ms}
                        })
                    )?;
                }
                out.flush()?;
            }
            "run" => {
                if let Some(h) = active_async.take() {
                    let _ = engine.interrupt("override").await;
                    h.abort();
                }
                clear_os_input_cancel();
                let spoken = req.get("spoken").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(ref h) = hud {
                    h.begin_turn(spoken);
                }
                let outcome = engine.run(spoken).await;
                if let Some(ref h) = hud {
                    if outcome.cancelled {
                        h.finish_turn("ready", "已停止", &outcome.reply, outcome.elapsed_ms);
                    } else {
                        h.finish_turn("ready", "已完成", &outcome.reply, outcome.elapsed_ms);
                    }
                }
                writeln!(out, "{}", json!({"ok": true, "outcome": outcome}))?;
                out.flush()?;
            }
            "run_async" | "start" => {
                if let Some(h) = active_async.take() {
                    let _ = engine.interrupt("steer_async").await;
                    h.abort();
                }
                clear_os_input_cancel();
                let spoken = req
                    .get("spoken")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                turn_counter += 1;
                if let Some(ref h) = hud {
                    h.begin_turn(&spoken);
                }
                let eng = engine.clone();
                let hud_c = hud.clone();
                active_async = Some(tokio::spawn(async move {
                    let outcome = eng.run(&spoken).await;
                    if let Some(h) = hud_c {
                        if outcome.cancelled {
                            h.finish_turn("ready", "已停止", &outcome.reply, outcome.elapsed_ms);
                        } else {
                            h.finish_turn("ready", "已完成", &outcome.reply, outcome.elapsed_ms);
                        }
                    }
                    outcome
                }));
                writeln!(
                    out,
                    "{}",
                    json!({"ok": true, "started": true, "turn_id": turn_counter})
                )?;
                out.flush()?;
            }
            "preview" => {
                let txt = req.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let is_active = active_async
                    .as_ref()
                    .map(|h| !h.is_finished())
                    .unwrap_or(false);
                let t0 = Instant::now();
                let actions_before = engine.active_actions_count().await;
                let action = if !is_active {
                    "idle"
                } else if is_fast_cancel_text(txt) {
                    let _ = engine.interrupt("eval_preview_cancel").await;
                    if let Some(h) = active_async.take() {
                        let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
                    }
                    "cancelled"
                } else if is_backchannel_text(txt) {
                    engine.set_soft_hold(false);
                    "backchannel"
                } else if is_steer_prefix_text(txt) {
                    let _ = engine.interrupt("eval_preview_steer").await;
                    if let Some(h) = active_async.take() {
                        let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
                    }
                    "steer_cancelled"
                } else {
                    engine.set_soft_hold(true);
                    "hold"
                };
                let barge_in_ms = t0.elapsed().as_millis() as u64;
                writeln!(
                    out,
                    "{}",
                    json!({
                        "ok": true,
                        "action": action,
                        "barge_in_ms": barge_in_ms,
                        "actions_before": actions_before
                    })
                )?;
                out.flush()?;
            }
            "await_run" | "wait" => {
                if let Some(h) = active_async.take() {
                    match h.await {
                        Ok(outcome) => {
                            writeln!(out, "{}", json!({"ok": true, "outcome": outcome}))?;
                        }
                        Err(_) => {
                            writeln!(out, "{}", json!({"ok": true, "aborted": true}))?;
                        }
                    }
                } else if cmd == "wait" {
                    writeln!(out, "{}", json!({"ok": true, "outcome": Value::Null}))?;
                } else {
                    writeln!(out, "{}", json!({"ok": false, "error": "no active run"}))?;
                }
                out.flush()?;
            }
            "interrupt" | "takeover" => {
                let reason = req.get("reason").and_then(|v| v.as_str()).unwrap_or(cmd);
                let t0 = Instant::now();
                let actions_before = engine.active_actions_count().await;
                let stop_ms = engine.interrupt(reason).await;
                let outcome = if let Some(h) = active_async.take() {
                    match tokio::time::timeout(Duration::from_millis(600), h).await {
                        Ok(Ok(o)) => Some(o),
                        _ => None,
                    }
                } else {
                    None
                };
                let barge_in_ms = t0.elapsed().as_millis() as u64;
                writeln!(
                    out,
                    "{}",
                    json!({
                        "ok": true,
                        "kind": cmd,
                        "stop_ms": stop_ms,
                        "barge_in_ms": barge_in_ms,
                        "actions_before": actions_before,
                        "outcome": outcome
                    })
                )?;
                out.flush()?;
            }
            "metrics" => {
                let caps = engine.capabilities().await;
                writeln!(
                    out,
                    "{}",
                    json!({
                        "ok": true,
                        "duplex": caps.has_codesign(),
                        "capabilities": caps,
                        "lanes": {}
                    })
                )?;
                out.flush()?;
            }
            "pause" => {
                engine.pause().await;
                if let Some(h) = active_async.take() {
                    h.abort();
                }
                writeln!(out, "{}", json!({"ok": true}))?;
                out.flush()?;
            }
            "reset" => {
                if let Some(h) = active_async.take() {
                    h.abort();
                }
                engine.reset_session().await;
                writeln!(out, "{}", json!({"ok": true}))?;
                out.flush()?;
            }
            "set_confirm_mode" => {
                let mode_str = req.get("mode").and_then(|v| v.as_str()).unwrap_or("live");
                let dec = match mode_str {
                    "confirm" => Some(ConfirmDecision::Confirmed),
                    "cancel" => Some(ConfirmDecision::Cancelled),
                    "stop" => Some(ConfirmDecision::Stopped),
                    "timeout" => Some(ConfirmDecision::TimedOut),
                    _ => None,
                };
                let mut st = confirm_state.lock().unwrap_or_else(|e| e.into_inner());
                st.mode = dec;
                if req.get("clear").and_then(|v| v.as_bool()).unwrap_or(false) {
                    st.requests.clear();
                }
                writeln!(
                    out,
                    "{}",
                    json!({"ok": true, "mode": mode_str, "requests": st.requests.len()})
                )?;
                out.flush()?;
            }
            "confirm_stats" => {
                let st = confirm_state.lock().unwrap_or_else(|e| e.into_inner());
                writeln!(
                    out,
                    "{}",
                    json!({"ok": true, "count": st.requests.len(), "requests": st.requests})
                )?;
                out.flush()?;
            }
            "confirm_rects" => {
                let rects = hud.as_ref().and_then(|h| h.confirm_button_rects_screen());
                writeln!(
                    out,
                    "{}",
                    json!({
                        "ok": true,
                        "visible": rects.is_some(),
                        "confirm": rects.map(|r| r.0),
                        "cancel": rects.map(|r| r.1),
                        "stop": rects.map(|r| r.2),
                    })
                )?;
                out.flush()?;
            }
            "set_async_worker" => {
                let enabled = req.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                engine.set_async_worker(enabled);
                writeln!(out, "{}", json!({"ok": true, "async_worker": enabled}))?;
                out.flush()?;
            }
            "worker_jobs" => {
                let jobs = engine.worker_jobs().await;
                writeln!(out, "{}", json!({"ok": true, "jobs": jobs}))?;
                out.flush()?;
            }
            "await_workers" => {
                let timeout_s = req
                    .get("timeout_s")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(180)
                    .clamp(1, 600);
                let jobs = engine.await_workers(Duration::from_secs(timeout_s)).await;
                writeln!(out, "{}", json!({"ok": true, "jobs": jobs}))?;
                out.flush()?;
            }
            "cancel_workers" => {
                let job_id = req.get("job_id").and_then(|v| v.as_str());
                let cancelled = engine.cancel_workers(job_id).await;
                writeln!(out, "{}", json!({"ok": true, "cancelled": cancelled}))?;
                out.flush()?;
            }
            "quit" => {
                if let Some(h) = active_async.take() {
                    let _ = engine.stop_and_reset_all("quit").await;
                    h.abort();
                } else {
                    let _ = engine.stop_and_reset_all("quit").await;
                }
                writeln!(out, "{}", json!({"ok": true}))?;
                out.flush()?;
                break;
            }
            other => {
                writeln!(
                    out,
                    "{}",
                    json!({"ok": false, "error": format!("unknown cmd: {}", other)})
                )?;
                out.flush()?;
            }
        }
    }
    Ok(())
}
