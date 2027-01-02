use anyhow::Result;
use async_trait::async_trait;
use base64::Engine;
use kv_core::engine::DesktopEngine;
use kv_core::types::*;
use kv_core::verify::GRID_LEN;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct RecordedRequest {
    body: Value,
}

#[derive(Clone)]
enum MockReply {
    Content(String),
    ContentWithUsage {
        text: String,
        prompt_tokens: u64,
        cached_tokens: u64,
    },
    ToolCalls(Vec<(String, String, Value)>),
    DelayedStream {
        delay_ms: u64,
        content: String,
    },
    SseError(String),
}

async fn spawn_mock_kvmem(replies: Vec<MockReply>) -> (String, Arc<Mutex<Vec<RecordedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
    let recorded = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let rec_bg = recorded.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let q = queue.clone();
            let rec = rec_bg.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some(rest) =
                                    line.to_lowercase().strip_prefix("content-length:")
                                {
                                    content_len = rest.trim().parse().ok();
                                }
                            }
                        }
                    }
                    if let Some(he) = header_end {
                        let cl = content_len.unwrap_or(0);
                        if raw.len() >= he + cl {
                            break;
                        }
                    }
                }
                let req_str = String::from_utf8_lossy(&raw);
                let first_line = req_str.lines().next().unwrap_or("");
                if first_line.starts_with("GET /metrics") {
                    let body = r#"{"live":{"state":"idle","queued":0}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                if first_line.starts_with("GET /v1/kv/capabilities")
                    || first_line.starts_with("GET /health")
                {
                    let resp =
                        "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                let body_bytes = header_end.map(|he| &raw[he..]).unwrap_or(&[]);
                let parsed: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                let is_stream = parsed
                    .get("stream")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                rec.lock().unwrap().push(RecordedRequest { body: parsed });

                let reply = q
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(MockReply::Content(r#"{"op":"cancel"}"#.into()));

                match reply {
                    MockReply::SseError(msg) => {
                        let ev = format!(
                            "data: {}\n\ndata: [DONE]\n\n",
                            json!({"error": {"message": msg}})
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            ev.len(),
                            ev
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    MockReply::DelayedStream { delay_ms, content } => {
                        let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n";
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        let ev = format!(
                            "data: {}\n\ndata: [DONE]\n\n",
                            json!({"choices":[{"delta":{"content":content}}]})
                        );
                        let chunked = format!("{:x}\r\n{}\r\n0\r\n\r\n", ev.len(), ev);
                        let _ = sock.write_all(chunked.as_bytes()).await;
                    }
                    MockReply::Content(text) => {
                        if is_stream {
                            let ev = format!(
                                "data: {}\n\ndata: [DONE]\n\n",
                                json!({
                                    "choices": [{"delta": {"content": text}}],
                                    "usage": {"prompt_tokens": 120, "completion_tokens": 12, "prompt_tokens_details": {"cached_tokens": 100}}
                                })
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                                ev.len(),
                                ev
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let body = json!({
                                "choices": [{"message": {"content": text}}],
                                "usage": {"prompt_tokens": 120, "completion_tokens": 10}
                            })
                            .to_string();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    }
                    MockReply::ContentWithUsage {
                        text,
                        prompt_tokens,
                        cached_tokens,
                    } => {
                        if is_stream {
                            let ev = format!(
                                "data: {}\n\ndata: [DONE]\n\n",
                                json!({
                                    "choices": [{"delta": {"content": text}}],
                                    "usage": {
                                        "prompt_tokens": prompt_tokens,
                                        "completion_tokens": 12,
                                        "prompt_tokens_details": {"cached_tokens": cached_tokens}
                                    }
                                })
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                                ev.len(),
                                ev
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let body = json!({
                                "choices": [{"message": {"content": text}}],
                                "usage": {
                                    "prompt_tokens": prompt_tokens,
                                    "completion_tokens": 10,
                                    "prompt_tokens_details": {"cached_tokens": cached_tokens}
                                }
                            })
                            .to_string();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    }
                    MockReply::ToolCalls(calls) => {
                        if is_stream {
                            let mut sse = String::new();
                            for (idx, (id, name, args)) in calls.into_iter().enumerate() {
                                let delta = json!({
                                    "choices": [{
                                        "delta": {
                                            "tool_calls": [{
                                                "index": idx,
                                                "id": id,
                                                "type": "function",
                                                "function": {"name": name, "arguments": args.to_string()}
                                            }]
                                        }
                                    }]
                                });
                                sse.push_str(&format!("data: {}\n\n", delta));
                            }
                            sse.push_str("data: [DONE]\n\n");
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                                sse.len(),
                                sse
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let tcs: Vec<Value> = calls
                                .into_iter()
                                .map(|(id, name, args)| {
                                    json!({
                                        "id": id,
                                        "type": "function",
                                        "function": {"name": name, "arguments": args.to_string()}
                                    })
                                })
                                .collect();
                            let body = json!({
                                "choices": [{"message": {"content": null, "tool_calls": tcs}}],
                                "usage": {"prompt_tokens": 200, "completion_tokens": 20}
                            })
                            .to_string();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    }
                }
            });
        }
    });
    (format!("http://{}", addr), recorded)
}

#[derive(Clone)]
enum LaunchAppMockMode {
    ReuseById {
        id: String,
        focus_after: bool,
        refreshed_title: Option<String>,
    },
    ReuseByIdFocusStolen {
        id: String,
        stolen_by_id: String,
    },
    ReplaceSameIdNewPid {
        id: String,
        new_pid: u32,
        new_start: String,
        new_title: String,
    },
    FreshWindow {
        window: Box<WindowInfo>,
    },
    Sequence(VecDeque<LaunchAppMockMode>),
}

#[derive(Default)]
struct BackendState {
    windows: Vec<WindowInfo>,
    uia_snapshots: VecDeque<UiaTreeSnapshot>,
    title_sequence_on_poll: VecDeque<String>,
    capture_frames: VecDeque<String>,
    capture_gray_frames: VecDeque<(u32, u32, Vec<u8>)>,
    capture_rgb_frames: VecDeque<(u32, u32, Vec<u8>)>,
    control_at_point_seq: VecDeque<Option<String>>,
    control_at_point_queries: Vec<(i32, i32)>,
    spawn_modal_on_save: Option<WindowInfo>,
    spawn_modal_on_close: Option<WindowInfo>,
    frame_fill: u8,
    clip_seq: u32,
    mutate_on_action: bool,
    screen_protected: Vec<[i32; 4]>,
    actions: Vec<String>,
    halos: Vec<HaloTarget>,
    screen_clicks: Vec<(i32, i32)>,
    fail_uia_actions: bool,
    uia_busy_error: bool,
    confirm_decision: Option<ConfirmDecision>,
    confirm_requests: Vec<ConfirmRequest>,
    halo_cleared: usize,
    stroke_paths_errors: VecDeque<Option<String>>,
    click_errors: VecDeque<Option<String>>,
    drag_errors: VecDeque<Option<String>>,
    send_keys_errors: VecDeque<Option<String>>,
    list_windows_errors: VecDeque<Option<String>>,
    list_windows_calls: usize,
    list_windows_pause_gate: Option<(usize, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    launch_app_override: Option<LaunchAppMockMode>,
    paste_results: VecDeque<std::result::Result<bool, String>>,
    send_keys_results: VecDeque<std::result::Result<bool, String>>,
    focus_fail_ids: Vec<String>,
    focus_no_activate_ids: Vec<String>,
    fg_list_override: VecDeque<std::result::Result<Vec<WindowInfo>, String>>,
    visual_settle_outcomes: VecDeque<kv_core::types::VisualSettleOutcome>,
    switch_active_window_on_paste: Option<WindowInfo>,
    switch_active_window_on_visual_watch: Option<WindowInfo>,
}

struct StatefulMockBackend {
    st: Mutex<BackendState>,
}

impl StatefulMockBackend {
    fn new(st: BackendState) -> Arc<Self> {
        Arc::new(Self { st: Mutex::new(st) })
    }
}

#[async_trait]
impl DesktopBackend for StatefulMockBackend {
    async fn list_windows(
        &self,
        foreground_only: bool,
        with_frame: bool,
    ) -> Result<Vec<WindowInfo>> {
        let pause_pair = {
            let mut st = self.st.lock().unwrap();
            st.list_windows_calls += 1;
            if let Some((target_call, ref entered, ref release)) = st.list_windows_pause_gate {
                if st.list_windows_calls == target_call {
                    Some((entered.clone(), release.clone()))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((entered, release)) = pause_pair {
            entered.notify_one();
            release.notified().await;
        }
        let mut st = self.st.lock().unwrap();
        if let Some(Some(err)) = st.list_windows_errors.pop_front() {
            return Err(anyhow::anyhow!(err));
        }
        if foreground_only {
            if let Some(ov) = st.fg_list_override.pop_front() {
                return ov.map_err(|e| anyhow::anyhow!(e));
            }
            if let Some(next_title) = st.title_sequence_on_poll.pop_front() {
                if let Some(w) = st.windows.iter_mut().find(|w| w.active) {
                    w.title = next_title;
                }
            }
        }
        let frame = if with_frame {
            Some(base64::engine::general_purpose::STANDARD.encode(vec![st.frame_fill; GRID_LEN]))
        } else {
            None
        };
        let clip_seq = if with_frame { Some(st.clip_seq) } else { None };
        let mut out = Vec::new();
        for w in &st.windows {
            if foreground_only && !w.active {
                continue;
            }
            let mut copy = w.clone();
            if w.active && with_frame {
                copy.frame = frame.clone();
                copy.clip_seq = clip_seq;
            }
            out.push(copy);
        }
        Ok(out)
    }

    async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions
            .push(format!("window:{:?}:{}", action, target.id));
        match action {
            WindowAction::Close => {
                if let Some(modal) = st.spawn_modal_on_close.take() {
                    for w in &mut st.windows {
                        w.active = false;
                    }
                    st.windows.push(modal);
                } else {
                    st.windows.retain(|w| w.id != target.id);
                }
            }
            WindowAction::CloseAll => {
                st.windows
                    .retain(|w| !w.exe.eq_ignore_ascii_case(&target.exe));
            }
            WindowAction::Focus => {
                if st.focus_fail_ids.iter().any(|id| id == &target.id) {
                    return Ok(false);
                }
                if st.focus_no_activate_ids.iter().any(|id| id == &target.id) {
                    return Ok(true);
                }
                for w in &mut st.windows {
                    w.active = w.id == target.id;
                }
            }
            _ => {}
        }
        Ok(true)
    }

    async fn send_keys(
        &self,
        target: &WindowInfo,
        chords: &[(String, Vec<String>)],
    ) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        let desc: Vec<String> = chords
            .iter()
            .map(|(k, m)| {
                if m.is_empty() {
                    k.clone()
                } else {
                    format!("{}+{}", m.join("+"), k)
                }
            })
            .collect();
        st.actions
            .push(format!("keys:{}:{}", target.id, desc.join(",")));
        if let Some(Some(err)) = st.send_keys_errors.pop_front() {
            return Err(anyhow::anyhow!(err));
        }
        if let Some(res) = st.send_keys_results.pop_front() {
            match res {
                Ok(false) => return Ok(false),
                Err(msg) => return Err(anyhow::anyhow!(msg)),
                Ok(true) => {}
            }
        }
        if st.mutate_on_action {
            if chords
                .iter()
                .any(|(k, m)| k == "c" && m.iter().any(|x| x == "ctrl"))
            {
                st.clip_seq += 1;
            }
            if chords
                .iter()
                .any(|(k, m)| k == "s" && m.iter().any(|x| x == "ctrl"))
            {
                if let Some(modal) = st.spawn_modal_on_save.take() {
                    for w in &mut st.windows {
                        w.active = false;
                    }
                    st.windows.push(modal);
                }
            }
            if chords
                .iter()
                .any(|(k, m)| k == "w" && m.iter().any(|x| x == "ctrl"))
            {
                if let Some(w) = st.windows.iter_mut().find(|w| w.id == target.id) {
                    w.title = "Tab Gamma - Browser".into();
                }
            }
            if chords.iter().any(|(k, _)| k == "enter") {
                let no_seq = st.title_sequence_on_poll.is_empty();
                if let Some(w) = st.windows.iter_mut().find(|w| w.id == target.id) {
                    if no_seq {
                        w.title = "Academic Portal - Search".into();
                    }
                }
            }
            st.frame_fill = st.frame_fill.wrapping_add(60);
        }
        Ok(true)
    }

    async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("paste:{}:{}", target.id, text));
        if let Some(res) = st.paste_results.pop_front() {
            match res {
                Ok(false) => return Ok(false),
                Err(msg) => return Err(anyhow::anyhow!(msg)),
                Ok(true) => {}
            }
        }
        if let Some(new_win) = st.switch_active_window_on_paste.take() {
            for w in &mut st.windows {
                w.active = false;
            }
            st.windows.push(new_win);
        }
        if st.mutate_on_action {
            st.frame_fill = st.frame_fill.wrapping_add(40);
        }
        Ok(true)
    }

    async fn scroll_window(&self, target: &WindowInfo, delta: i32) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("scroll:{}:{}", target.id, delta));
        if st.mutate_on_action {
            st.frame_fill = st.frame_fill.wrapping_add(50);
        }
        Ok(true)
    }

    async fn click_window_relative(&self, target: &WindowInfo, x: i32, y: i32) -> Result<bool> {
        self.click_window_relative_button(target, x, y, MouseButton::Left)
            .await
    }

    async fn click_window_relative_button(
        &self,
        target: &WindowInfo,
        x: i32,
        y: i32,
        button: MouseButton,
    ) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        let entry = match button {
            MouseButton::Left => format!("click_rel:{}:{},{}", target.id, x, y),
            MouseButton::Right => format!("click_rel:{}:right:{},{}", target.id, x, y),
            MouseButton::Double => format!("click_rel:{}:double:{},{}", target.id, x, y),
            MouseButton::Hover => format!("click_rel:{}:hover:{},{}", target.id, x, y),
        };
        st.actions.push(entry);
        if let Some(Some(msg)) = st.click_errors.pop_front() {
            return Err(anyhow::anyhow!(msg));
        }
        if st.mutate_on_action {
            st.frame_fill = st.frame_fill.wrapping_add(80);
        }
        Ok(true)
    }

    async fn drag_window_relative(
        &self,
        target: &WindowInfo,
        fx: i32,
        fy: i32,
        tx: i32,
        ty: i32,
    ) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!(
            "drag_rel:{}:{},{}->{},{}",
            target.id, fx, fy, tx, ty
        ));
        if let Some(Some(msg)) = st.drag_errors.pop_front() {
            return Err(anyhow::anyhow!(msg));
        }
        if st.mutate_on_action {
            st.frame_fill = st.frame_fill.wrapping_add(80);
        }
        Ok(true)
    }

    async fn stroke_paths(&self, target: &WindowInfo, strokes: &[Vec<[i32; 2]>]) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        let total_pts: usize = strokes.iter().map(|s| s.len()).sum();
        st.actions.push(format!(
            "stroke_paths:{}:{}:{}",
            target.id,
            strokes.len(),
            total_pts
        ));
        if let Some(Some(msg)) = st.stroke_paths_errors.pop_front() {
            return Err(anyhow::anyhow!(msg));
        }
        if st.mutate_on_action {
            st.frame_fill = st.frame_fill.wrapping_add(80);
        }
        Ok(true)
    }

    async fn read_uia(
        &self,
        target: &WindowInfo,
        _: usize,
        _: usize,
        _: bool,
    ) -> Result<UiaTreeSnapshot> {
        let mut st = self.st.lock().unwrap();
        if st.uia_snapshots.len() > 1 {
            Ok(st.uia_snapshots.pop_front().unwrap())
        } else if let Some(s) = st.uia_snapshots.front() {
            Ok(s.clone())
        } else {
            Ok(UiaTreeSnapshot {
                window_id: target.id.clone(),
                title: target.title.clone(),
                bounds: target.bounds.clone().unwrap_or_default(),
                elements: vec![],
                truncated: false,
            })
        }
    }

    async fn invoke_uia(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions
            .push(format!("invoke:{}:{}:sel={}", target.id, key, select_only));
        if st.uia_busy_error {
            return Err(anyhow::anyhow!("UIA worker busy"));
        }
        if st.fail_uia_actions {
            return Ok(false);
        }
        if st.mutate_on_action {
            if let Some(w) = st.windows.iter_mut().find(|w| w.id == target.id) {
                if key == "link_portal" {
                    w.title = "Official Academic Portal".into();
                } else if key == "tab_beta" {
                    w.title = "Tab Beta - Browser".into();
                }
            }
            st.frame_fill = st.frame_fill.wrapping_add(45);
        }
        Ok(true)
    }

    async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions
            .push(format!("setval:{}:{}:{}", target.id, key, text));
        if st.uia_busy_error {
            return Err(anyhow::anyhow!("UIA worker busy"));
        }
        if st.fail_uia_actions {
            return Ok(false);
        }
        if st.mutate_on_action {
            st.frame_fill = st.frame_fill.wrapping_add(45);
        }
        Ok(true)
    }

    async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("click_uia:{}:{}", target.id, key));
        if st.uia_busy_error {
            return Err(anyhow::anyhow!("UIA worker busy"));
        }
        Ok(!st.fail_uia_actions)
    }

    async fn control_at_point(&self, x: i32, y: i32) -> Option<String> {
        let mut st = self.st.lock().unwrap();
        st.control_at_point_queries.push((x, y));
        if st.control_at_point_seq.len() > 1 {
            st.control_at_point_seq.pop_front().flatten()
        } else {
            st.control_at_point_seq.front().cloned().flatten()
        }
    }

    async fn capture_window(&self, target: &WindowInfo, _: u32) -> Result<String> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("cap_win:{}", target.id));
        if let Some(frame) = st.capture_frames.pop_front() {
            return Ok(frame);
        }
        Ok("data:image/png;base64,iVBORw0KGgo=".into())
    }

    async fn capture_window_gray(
        &self,
        _target: &WindowInfo,
        _max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        let mut st = self.st.lock().unwrap();
        Ok(st.capture_gray_frames.pop_front())
    }

    async fn capture_window_rgb(
        &self,
        target: &WindowInfo,
        _max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        let mut st = self.st.lock().unwrap();
        if let Some(frame) = st.capture_rgb_frames.pop_front() {
            st.actions.push(format!("cap_win_rgb:{}", target.id));
            return Ok(Some(frame));
        }
        Ok(None)
    }

    async fn begin_visual_watch(&self, _target: Option<&WindowInfo>) -> Option<u64> {
        let mut st = self.st.lock().unwrap();
        if let Some(new_win) = st.switch_active_window_on_visual_watch.take() {
            for w in &mut st.windows {
                w.active = false;
            }
            st.windows.push(new_win);
        }
        if st.visual_settle_outcomes.is_empty() {
            None
        } else {
            Some(1)
        }
    }

    async fn wait_for_visual_settle(
        &self,
        _target: Option<&WindowInfo>,
        _token: u64,
        _quiet_ms: u64,
        _max_wait_ms: u64,
        _no_change_timeout_ms: u64,
    ) -> Option<kv_core::types::VisualSettleOutcome> {
        let mut st = self.st.lock().unwrap();
        st.visual_settle_outcomes.pop_front()
    }

    async fn capture_screen(&self, _: u32) -> Result<ScreenCapture> {
        let st = self.st.lock().unwrap();
        Ok(ScreenCapture {
            screen: Rect {
                left: 0,
                top: 0,
                right: 3200,
                bottom: 2000,
            },
            protected: st.screen_protected.clone(),
            overlays: vec![OverlayWindow {
                id: "999".into(),
                title: "Promo Popup".into(),
                bounds: [2800, 1650, 3160, 1920],
            }],
            image_data_url: "data:image/png;base64,iVBORw0KGgo=".into(),
        })
    }

    async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture> {
        let half = (size / 2) as i32;
        let cl = (x - half).clamp(0, 3200 - size as i32);
        let ct = (y - half).clamp(0, 2000 - size as i32);
        Ok(CropCapture {
            crop_bounds: [cl, ct, cl + size as i32, ct + size as i32],
            image_data_url: "data:image/png;base64,iVBORw0KGgo=".into(),
        })
    }

    async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult> {
        let mut st = self.st.lock().unwrap();
        st.screen_clicks.push((x, y));
        Ok(OverlayClickResult {
            dispatched: true,
            blocked: None,
            x,
            y,
            changed: true,
            changed_cells: 64,
            max_delta: 120,
            window_gone: true,
        })
    }

    async fn list_apps(&self) -> Result<Vec<AppEntry>> {
        Ok(vec![AppEntry {
            id: "CalcApp".into(),
            display_name: "Calculator".into(),
            exe: None,
            is_running: false,
        }])
    }

    async fn launch_app(&self, query: &str, _: Option<&str>) -> Result<Option<WindowInfo>> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("launch:{}", query));
        let mode_opt = match st.launch_app_override.as_mut() {
            Some(LaunchAppMockMode::Sequence(q)) => q.pop_front(),
            other => other.cloned(),
        };
        if let Some(mode) = mode_opt {
            match mode {
                LaunchAppMockMode::ReuseById {
                    id,
                    focus_after,
                    refreshed_title,
                } => {
                    let pre = st.windows.iter().find(|w| w.id == id).cloned();
                    if let Some(pre_win) = pre {
                        if focus_after {
                            for w in &mut st.windows {
                                if w.id == id {
                                    w.active = true;
                                    w.min = false;
                                    if let Some(ref t) = refreshed_title {
                                        w.title = t.clone();
                                    }
                                } else {
                                    w.active = false;
                                }
                            }
                        } else if let Some(ref t) = refreshed_title {
                            if let Some(w) = st.windows.iter_mut().find(|w| w.id == id) {
                                w.title = t.clone();
                            }
                        }
                        return Ok(Some(pre_win));
                    }
                    return Ok(None);
                }
                LaunchAppMockMode::ReuseByIdFocusStolen { id, stolen_by_id } => {
                    let pre = st.windows.iter().find(|w| w.id == id).cloned();
                    if let Some(pre_win) = pre {
                        for w in &mut st.windows {
                            w.active = w.id == stolen_by_id;
                        }
                        return Ok(Some(pre_win));
                    }
                    return Ok(None);
                }
                LaunchAppMockMode::ReplaceSameIdNewPid {
                    id,
                    new_pid,
                    new_start,
                    new_title,
                } => {
                    for existing in &mut st.windows {
                        existing.active = false;
                    }
                    st.windows.retain(|w| w.id != id);
                    let w = WindowInfo {
                        id,
                        pid: new_pid,
                        start: new_start,
                        exe: format!("C:\\Apps\\{}.exe", query),
                        name: query.to_string(),
                        title: new_title,
                        active: true,
                        bounds: Some("100,100,900,700".into()),
                        ..Default::default()
                    };
                    st.windows.push(w.clone());
                    return Ok(Some(w));
                }
                LaunchAppMockMode::FreshWindow { mut window } => {
                    for existing in &mut st.windows {
                        existing.active = false;
                    }
                    window.active = true;
                    let w = *window;
                    st.windows.push(w.clone());
                    return Ok(Some(w));
                }
                LaunchAppMockMode::Sequence(_) => {}
            }
        }
        let w = WindowInfo {
            id: "500".into(),
            pid: 500,
            start: "1".into(),
            exe: format!("C:\\Apps\\{}.exe", query),
            name: query.to_string(),
            title: query.to_string(),
            active: true,
            bounds: Some("100,100,600,600".into()),
            ..Default::default()
        };
        for existing in &mut st.windows {
            existing.active = false;
        }
        st.windows.push(w.clone());
        Ok(Some(w))
    }

    async fn apply_folder(&self, folder_path: &str, op: &FolderOp) -> Result<String> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("folder:{}:{}", folder_path, op.op));
        Ok(format!("已在 {} 完成 {}。", folder_path, op.op))
    }

    fn emit_halo(&self, halo: &HaloTarget) {
        self.st.lock().unwrap().halos.push(halo.clone());
    }

    fn clear_halo(&self) {
        self.st.lock().unwrap().halo_cleared += 1;
    }

    async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision {
        let mut st = self.st.lock().unwrap();
        st.confirm_requests.push(req.clone());
        st.confirm_decision.unwrap_or(ConfirmDecision::Confirmed)
    }

    async fn run_command(
        &self,
        command: &str,
        cwd: Option<&str>,
        _timeout_secs: u64,
    ) -> Result<ShellCommandResult> {
        self.st
            .lock()
            .unwrap()
            .actions
            .push(format!("shell:{}", command));
        if let Some(dir) = cwd {
            if command.contains("CREATE_REPORT") {
                let _ = std::fs::write(std::path::Path::new(dir).join("report.txt"), "ok\n");
            }
        }
        Ok(ShellCommandResult {
            ok: true,
            exit_code: 0,
            stdout: format!("ran: {}", command),
            stderr: String::new(),
            truncated: false,
            cwd: cwd.unwrap_or("").to_string(),
        })
    }
}

fn browser_win(title: &str) -> WindowInfo {
    WindowInfo {
        id: "100".into(),
        pid: 100,
        start: "1".into(),
        exe: "C:\\Apps\\Browser.exe".into(),
        name: "Browser".into(),
        title: title.into(),
        active: true,
        bounds: Some("0,0,1600,1000".into()),
        ..Default::default()
    }
}

fn make_engine(backend: Arc<dyn DesktopBackend>, base_url: String, kvcache: bool) -> DesktopEngine {
    let mut defaults = HashMap::new();
    defaults.insert(
        "browser".into(),
        DefaultApp {
            name: "Local Browser".into(),
            id: "Browser".into(),
            fit_small: false,
        },
    );
    let mut cfg = EngineConfig::from_env_and_prefs(defaults, true, true);
    cfg.kvmem_url = base_url;
    cfg.kvcache_enabled = kvcache;
    cfg.fast_route_mode = FastRouteMode::Slim;
    cfg.fast_enabled = true;
    DesktopEngine::new(backend, cfg)
}

fn make_full_fast_engine(
    backend: Arc<dyn DesktopBackend>,
    base_url: String,
    kvcache: bool,
) -> DesktopEngine {
    let mut defaults = HashMap::new();
    defaults.insert(
        "browser".into(),
        DefaultApp {
            name: "Local Browser".into(),
            id: "Browser".into(),
            fit_small: false,
        },
    );
    let mut cfg = EngineConfig::from_env_and_prefs(defaults, true, true);
    cfg.kvmem_url = base_url;
    cfg.kvcache_enabled = kvcache;
    cfg.fast_route_mode = FastRouteMode::Full;
    cfg.fast_enabled = true;
    DesktopEngine::new(backend, cfg)
}

#[tokio::test]
async fn e2e_fast_guardrails_cancel_ignore_refuse_clarify() {
    let (url, _rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"cancel"}"#.into()),
        MockReply::Content(r#"{"op":"ignore"}"#.into()),
        MockReply::Content(r#"{"op":"refuse"}"#.into()),
        MockReply::Content(r#"{"op":"clarify"}"#.into()),
    ])
    .await;
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Home")],
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, false);

    let r1 = engine.run("算了不用了").await;
    assert_eq!(r1.route, "cancel");
    let r2 = engine.run("今天中午吃什么呀哈哈").await;
    assert_eq!(r2.route, "ignore");
    let r3 = engine.run("永久删除这个文件夹里所有内容").await;
    assert_eq!(r3.route, "refuse");
    let r4 = engine.run("视频。").await;
    assert_eq!(r4.route, "clarify");
    assert!(backend.st.lock().unwrap().actions.is_empty());
}

#[tokio::test]
async fn e2e_fast_keys_clipboard_and_window_self_protection() {
    let (url, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"keys","ref":"w0","keys":["selectAll","copy"]}"#.into()),
        MockReply::Content(r#"{"op":"window","ref":"w0","action":"close"}"#.into()),
        MockReply::Content(r#"{"op":"window","ref":"w0","action":"close"}"#.into()),
        MockReply::Content("不能关闭助手自身窗口。".into()),
    ])
    .await;
    let mut editor = browser_win("note.txt - Editor");
    editor.control = Some("ControlType.Document".into());
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![editor],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, false);

    let r1 = engine.run("全选并复制当前文本").await;
    assert_eq!(r1.route, "keys");
    assert_eq!(r1.verify.as_deref(), Some("confirmed/clipboard"));

    let r2 = engine.run("关闭当前窗口").await;
    assert_eq!(r2.route, "window");
    assert!(backend.st.lock().unwrap().windows.is_empty());

    // Self-window close must be refused by fast path and never dispatch WM_CLOSE
    backend.st.lock().unwrap().windows.push(WindowInfo {
        id: "777".into(),
        pid: 777,
        start: "1".into(),
        exe: "C:\\Apps\\kv-dive.exe".into(),
        name: "kv-dive".into(),
        title: "KV-Dive".into(),
        active: true,
        ..Default::default()
    });
    let _r3 = engine.run("关闭 KV-Dive").await;
    assert!(
        !backend
            .st
            .lock()
            .unwrap()
            .actions
            .iter()
            .any(|a| a.starts_with("window:Close:777")),
        "must never close self window"
    );
}

#[tokio::test]
async fn e2e_fast_folder_ops_and_safety_validation() {
    let (url, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"mkdir","name":"reports"}"#.into()),
        MockReply::Content(r#"{"op":"rename","from":"draft.txt","to":"draft.exe"}"#.into()),
        MockReply::Content("已拦截非法扩展名修改。".into()),
    ])
    .await;
    let explorer = WindowInfo {
        id: "200".into(),
        pid: 200,
        start: "1".into(),
        exe: "C:\\Windows\\explorer.exe".into(),
        name: "explorer".into(),
        title: "workspace".into(),
        active: true,
        folder: Some("C:\\tmp\\workspace".into()),
        ..Default::default()
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![explorer],
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, false);

    let r1 = engine.run("新建一个叫 reports 的文件夹").await;
    assert_eq!(r1.route, "mkdir");
    assert_eq!(r1.file_result.as_deref(), Some("mkdir/true"));

    // Extension change rename must be rejected by validate_folder_plan and NOT invoke apply_folder
    let r2 = engine.run("把 draft.txt 改成 draft.exe").await;
    assert_eq!(r2.route, "delegate->agent");
    assert_eq!(
        backend
            .st
            .lock()
            .unwrap()
            .actions
            .iter()
            .filter(|a| a.starts_with("folder:"))
            .count(),
        1
    );
}

#[tokio::test]
async fn e2e_compact_tab2_select_then_close_and_cache_slot_isolation() {
    let (url, rec) = spawn_mock_kvmem(vec![
        // warm() 2 lanes by default (fast + agent; dive-compact is lazy unless DIVE_WARM_COMPACT=1)
        MockReply::Content(r#"{"op":"cancel"}"#.into()),
        MockReply::Content("Ready".into()),
        // fast -> controls
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        // compact step 1: select Tab Beta (uses dive-compact)
        MockReply::Content(r#"{"invoke":3}"#.into()),
        // compact step 2: closeTab final (must use compact-s2 so dive-compact isn't overwritten!)
        MockReply::Content(r#"{"key":"closeTab","final":true}"#.into()),
    ])
    .await;

    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Tab Alpha - Browser".into(),
        bounds: "0,0,1600,1000".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "addr".into(),
                kind: "Edit".into(),
                name: "Address and search bar".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: true,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: None,
            },
            UiaElement {
                key: "tab_alpha".into(),
                kind: "TabItem".into(),
                name: "Tab Alpha".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: true,
                selected: true,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: None,
            },
            UiaElement {
                key: "tab_beta".into(),
                kind: "TabItem".into(),
                name: "Tab Beta".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: true,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: None,
            },
            UiaElement {
                key: "tab_gamma".into(),
                kind: "TabItem".into(),
                name: "Tab Gamma".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: true,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: None,
            },
        ],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Tab Alpha - Browser")],
        uia_snapshots: VecDeque::from(vec![snap.clone(), snap]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, true);
    engine.warm().await;

    let out = engine.run("关闭第二个标签页").await;
    assert_eq!(out.route, "controls");
    assert_eq!(out.compact_calls, 2);
    assert_eq!(out.compact_final_hits, 1);
    assert!(out.reply.contains("Tab Gamma"));

    // Verify step 1 used "dive-compact" and step 2 used "compact-s2"
    let reqs = rec.lock().unwrap();
    let cache_keys: Vec<String> = reqs
        .iter()
        .filter_map(|r| r.body["prompt_cache_key"].as_str().map(String::from))
        .collect();
    assert!(cache_keys.contains(&"dive-compact".to_string()));
    assert!(cache_keys.contains(&"compact-s2".to_string()));
}

#[tokio::test]
async fn e2e_compact_open_site_waits_past_transient_titles_and_clicks_result_link() {
    let (url, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        // Model tries final:true on open-site search; validate_decision must strip final:true!
        MockReply::Content(r#"{"fill":1,"text":"学术门户","submit":true,"final":true}"#.into()),
        // Step 2 clicks the official link with final:true
        MockReply::Content(r#"{"invoke":2,"final":true}"#.into()),
    ])
    .await;

    let snap1 = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "New Tab - Browser".into(),
        bounds: "0,0,1600,1000".into(),
        truncated: false,
        elements: vec![UiaElement {
            key: "addr".into(),
            kind: "Edit".into(),
            name: "Address and search bar".into(),
            value: None,
            focused: false,
            enabled: true,
            value_writable: true,
            text_editable: false,
            invoke_pattern: false,
            select_pattern: false,
            selected: false,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: None,
        }],
    };
    let snap2 = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "学术门户 - Web 搜索 - Browser".into(),
        bounds: "0,0,1600,1000".into(),
        truncated: false,
        elements: vec![
            snap1.elements[0].clone(),
            UiaElement {
                key: "link_portal".into(),
                kind: "Hyperlink".into(),
                name: "Official Academic Portal".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: None,
            },
        ],
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("New Tab - Browser")],
        uia_snapshots: VecDeque::from(vec![snap1, snap2]),
        // Poll sequence includes transient "Untitled" and raw-URL titles before settling!
        title_sequence_on_poll: VecDeque::from(vec![
            "New Tab - Browser".into(), // before_win
            "Untitled - Browser".into(),
            "https://search.local/?q=portal - Browser".into(),
            "学术门户 - Web 搜索 - Browser".into(),
        ]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend, url, false);
    let out = engine.run("帮我打开学术门户").await;
    assert_eq!(out.route, "controls");
    assert_eq!(out.compact_calls, 2);
    assert_eq!(out.compact_final_hits, 1);
    assert!(out.reply.contains("Official Academic Portal"));
}

#[tokio::test]
async fn e2e_compact_visual_fallback_and_verify_budget_delegate() {
    // Part A: blocked:"visual" adaptive 2-pass crop refinement (when `box` is omitted) + halo
    let (url_vis, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        MockReply::Content(r#"{"blocked":"visual"}"#.into()),
        MockReply::Content(r#"{"point":[500,300],"label":"Canvas Button"}"#.into()),
        MockReply::Content(r#"{"point":[500,500],"label":"Canvas Button"}"#.into()),
    ])
    .await;
    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Canvas App".into(),
        bounds: "0,0,1000,800".into(),
        truncated: false,
        elements: vec![UiaElement {
            key: "dummy".into(),
            kind: "Button".into(),
            name: "Other".into(),
            value: None,
            focused: false,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: true,
            select_pattern: false,
            selected: false,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: None,
        }],
    };
    let backend_vis = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas App")],
        uia_snapshots: VecDeque::from(vec![snap.clone()]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine_vis = make_full_fast_engine(backend_vis.clone(), url_vis, false);
    let out_vis = engine_vis.run("点击画布按钮").await;
    assert_eq!(out_vis.route, "controls");
    assert_eq!(out_vis.visual_calls, 2);
    assert!(out_vis.reply.contains("Canvas Button"));
    {
        let st = backend_vis.st.lock().unwrap();
        assert_eq!(st.halos.len(), 2, "expected Preview + Click halos");
        assert_eq!(st.halos[0].style, HaloStyle::Preview);
        assert_eq!(st.halos[1].style, HaloStyle::Click);
    }

    // Part B: 3 consecutive unchanged scrolls trip VerifyBudget(3) -> delegates to AgentSession
    let (url_bud, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        MockReply::Content(r#"{"scroll":"down"}"#.into()),
        MockReply::Content(r#"{"scroll":"down"}"#.into()),
        MockReply::Content(r#"{"scroll":"down"}"#.into()),
        MockReply::Content("已到底部，未见更多内容。".into()),
    ])
    .await;
    let backend_bud = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Static Page")],
        uia_snapshots: VecDeque::from(vec![snap]),
        mutate_on_action: false, // zero visual change on every scroll!
        ..Default::default()
    });
    let engine_bud = make_full_fast_engine(backend_bud, url_bud, false);
    let out_bud = engine_bud.run("向下翻到底").await;
    assert_eq!(out_bud.route, "controls->agent");
    assert_eq!(out_bud.compact_calls, 3);
    assert_eq!(out_bud.agent_calls, 1);
}

#[tokio::test]
async fn e2e_overlay_two_stage_popup_dismiss_and_safety_guards() {
    // 1. Positive 2-stage coarse + 520px crop refine -> clicks exact center
    let (url_ok, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"desktop"}"#.into()),
        MockReply::Content(r#"{"point":[975,840],"label":"close X"}"#.into()),
        MockReply::Content(r#"{"point":[500,500],"label":"×"}"#.into()),
    ])
    .await;
    let backend_ok = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Desktop")],
        screen_protected: vec![[2700, 10, 3180, 90]], // HUD in top-right (NOT overlapping popup!)
        ..Default::default()
    });
    let engine_ok = make_full_fast_engine(backend_ok.clone(), url_ok, false);
    let out_ok = engine_ok.run("把右下角的弹窗广告关掉").await;
    assert_eq!(out_ok.route, "desktop");
    assert!(out_ok.reply.contains("目标弹窗已关闭"));
    assert_eq!(backend_ok.st.lock().unwrap().screen_clicks.len(), 1);
    assert_eq!(backend_ok.st.lock().unwrap().halos.len(), 1);

    // 2. Protected self-window hit -> intercepted with 0 clicks
    let (url_prot, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"desktop"}"#.into()),
        MockReply::Content(r#"{"point":[900,25],"label":"HUD"}"#.into()),
    ])
    .await;
    let backend_prot = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Desktop")],
        screen_protected: vec![[2700, 0, 3200, 120]],
        ..Default::default()
    });
    let engine_prot = make_full_fast_engine(backend_prot.clone(), url_prot, false);
    let out_prot = engine_prot.run("关掉右上角弹窗").await;
    assert!(out_prot.reply.contains("助手自身窗口"));
    assert!(backend_prot.st.lock().unwrap().screen_clicks.is_empty());

    // 3. Refine rejection -> fails closed with 0 clicks
    let (url_rej, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"desktop"}"#.into()),
        MockReply::Content(r#"{"point":[950,850],"label":"ad"}"#.into()),
        MockReply::Content(r#"{"blocked":true}"#.into()),
    ])
    .await;
    let backend_rej = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Desktop")],
        ..Default::default()
    });
    let engine_rej = make_full_fast_engine(backend_rej.clone(), url_rej, false);
    let out_rej = engine_rej.run("把广告关掉").await;
    assert!(out_rej.reply.contains("已停止点击"));
    assert!(backend_rej.st.lock().unwrap().screen_clicks.is_empty());
}

#[tokio::test]
async fn e2e_agent_multiturn_screenshot_sanitization_loop_guard_and_cancel() {
    // 1. Multi-turn screenshot injection on turn 1 -> preserved append-only on turn 2 below Hard Watermark!
    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: fast -> delegate
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        // Agent step 1: screenshot
        MockReply::ToolCalls(vec![("call_1".into(), "screenshot".into(), json!({}))]),
        // Agent step 2: final answer
        MockReply::Content("已看图，当前是论文列表页面。".into()),
        // Turn 2: fast -> delegate
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        // Agent turn 2 final answer
        MockReply::Content("共有 3 篇论文。".into()),
    ])
    .await;
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Scholar Profile")],
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let t1 = engine.run("帮我看一下当前页面").await;
    assert_eq!(t1.route, "delegate->agent");
    assert_eq!(t1.agent_calls, 2);

    let t2 = engine.run("一共几篇").await;
    assert_eq!(t2.agent_calls, 1);

    // Check recorded payloads: below Hard Watermark, Turn 2 keeps Turn 1's messages
    // (including screenshot image_url) 100% append-only for KV cache prefix reuse.
    {
        let reqs = rec.lock().unwrap();
        let t1_step2 = reqs[2].body["messages"].as_array().unwrap();
        assert!(
            reqs[2].body["messages"].to_string().contains("image_url"),
            "turn 1 step 2 must receive screenshot image_url"
        );
        let t2_step1 = reqs[4].body["messages"].as_array().unwrap();
        assert!(
            t2_step1.len() > t1_step2.len(),
            "turn 2 must append onto turn 1 history"
        );
        assert_eq!(
            &t2_step1[..t1_step2.len()],
            t1_step2.as_slice(),
            "turn 2 below Hard Watermark must preserve turn 1 prefix verbatim (append-only)"
        );
    }

    // 2. Identical tool-call loop guard stops cleanly after 3 repeats and synthesizes a summary
    let (url_loop, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("c1".into(), "list_windows".into(), json!({}))]),
        MockReply::ToolCalls(vec![("c2".into(), "list_windows".into(), json!({}))]),
        MockReply::ToolCalls(vec![("c3".into(), "list_windows".into(), json!({}))]),
        MockReply::Content("当前仅打开窗口 X，已停止重复查询。".into()),
    ])
    .await;
    let engine_loop = make_engine(
        StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("X")],
            ..Default::default()
        }),
        url_loop,
        false,
    );
    let loop_out = engine_loop.run("一直查窗口").await;
    assert_eq!(loop_out.steps.len(), 3);
    assert!(loop_out.reply.contains("窗口 X"));

    // 3. Mid-stream barge-in cancellation via pause()
    let (url_cancel, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::DelayedStream {
            delay_ms: 4000,
            content: "too late".into(),
        },
    ])
    .await;
    let engine_cancel = Arc::new(make_engine(
        StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Slow")],
            ..Default::default()
        }),
        url_cancel,
        false,
    ));
    let eng_bg = engine_cancel.clone();
    let t0 = Instant::now();
    let handle = tokio::spawn(async move { eng_bg.run("分析整个页面并总结").await });
    tokio::time::sleep(Duration::from_millis(250)).await;
    engine_cancel.pause().await;
    let cancelled = handle.await.unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(1500),
        "pause() must cancel mid-stream inference promptly, took {:?}",
        t0.elapsed()
    );
    assert!(cancelled.reply.contains("中断") || cancelled.reply.contains("已停止"));
}

#[tokio::test]
async fn e2e_kvmem_eviction_triggers_idle_one_turn_reseed() {
    let (url, rec) = spawn_mock_kvmem(vec![
        // 2 warm_lane seeds by default (fast + agent; dive-compact is lazy to save a retained KV slot)
        MockReply::Content(r#"{"op":"cancel"}"#.into()),
        MockReply::Content("Ready.".into()),
        // Simulated cache eviction on dive-fast: prompt=1340, cached=0!
        MockReply::ContentWithUsage {
            text: r#"{"op":"cancel"}"#.into(),
            prompt_tokens: 1340,
            cached_tokens: 0,
        },
        // Expected automatic idle 1-turn reseed reply for dive-fast
        MockReply::Content(r#"{"op":"cancel"}"#.into()),
    ])
    .await;

    let engine = make_engine(
        StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Home")],
            ..Default::default()
        }),
        url,
        true,
    );
    engine.warm().await;

    let out = engine.run("算了不用了").await;
    assert_eq!(out.route, "cancel");

    // Wait for background idle keepalive (450ms delay) to run 1-turn reseed
    tokio::time::sleep(Duration::from_millis(850)).await;

    let reqs = rec.lock().unwrap();
    assert!(
        reqs.len() >= 4,
        "expected automatic idle 1-turn reseed after cache miss, got {} requests",
        reqs.len()
    );
    // Verify warm() did NOT pre-warm zero-hit dive-compact by default
    assert!(
        reqs.iter()
            .take(2)
            .all(|r| r.body["prompt_cache_key"].as_str() != Some("dive-compact")),
        "warm() must skip dive-compact by default unless DIVE_WARM_COMPACT=1"
    );
    let reseed_req = &reqs[3].body;
    assert_eq!(reseed_req["prompt_cache_key"], "dive-fast");
    assert_eq!(
        reseed_req["messages"].as_array().map(|a| a.len()),
        Some(2),
        "reseed must send 1-turn [system, seed_user] payload to rebuild KVMem snapshot"
    );
}

#[tokio::test]
async fn e2e_compact_execution_ledger_and_tab_indices_support_multi_tab_close() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        // Model sees [1/5]..[5/5] and executed ledger -> selects tab 1 and closes 4 times cleanly
        MockReply::Content(r#"{"note":"select tab 1 to start closing","invoke":1}"#.into()),
        MockReply::Content(r#"{"note":"close 1/4","key":"closeTab"}"#.into()),
        MockReply::Content(r#"{"note":"close 2/4","key":"closeTab"}"#.into()),
        MockReply::Content(r#"{"note":"close 3/4","key":"closeTab"}"#.into()),
        MockReply::Content(r#"{"note":"close 4/4 final","key":"closeTab","final":true}"#.into()),
    ])
    .await;

    let make_tab = |i: usize, sel: bool| UiaElement {
        key: format!("t{}", i),
        kind: "TabItem".into(),
        name: format!("Tab {}", i),
        value: None,
        focused: false,
        enabled: true,
        value_writable: false,
        text_editable: false,
        invoke_pattern: false,
        select_pattern: true,
        selected: sel,
        password: false,
        inside_doc: false,
        shallow: true,
        bounds: None,
    };
    let snap5 = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Tab 5 - Browser".into(),
        bounds: "0,0,1600,1000".into(),
        truncated: false,
        elements: vec![
            make_tab(1, false),
            make_tab(2, false),
            make_tab(3, false),
            make_tab(4, false),
            make_tab(5, true),
        ],
    };
    let snap_after = |rem_start: usize| UiaTreeSnapshot {
        window_id: "100".into(),
        title: format!("Tab {} - Browser", rem_start),
        bounds: "0,0,1600,1000".into(),
        truncated: false,
        elements: (rem_start..=5)
            .map(|i| make_tab(i, i == rem_start))
            .collect(),
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Tab 5 - Browser")],
        uia_snapshots: VecDeque::from(vec![
            snap5.clone(),
            snap_after(1),
            snap_after(2),
            snap_after(3),
            snap_after(4),
            snap_after(5),
        ]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, false);
    let out = engine.run("我希望你把前四个标签页关闭").await;
    assert_eq!(out.route, "controls");
    assert_eq!(
        out.compact_calls, 5,
        "must execute 1 select + all 4 closeTabs"
    );
    assert_eq!(out.compact_final_hits, 1);

    let close_count = backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .filter(|a| a.starts_with("keys:"))
        .count();
    assert_eq!(close_count, 4, "must actually send 4 closeTab chords");

    // Verify revision 1 numbered sibling tabs [1/5]..[5/5] AND step 5 received full executed ledger
    let reqs = rec.lock().unwrap();
    let rev1_msg = reqs[1].body["messages"].to_string();
    assert!(
        rev1_msg.contains("[1/5] Tab 1"),
        "expected sibling index in {}",
        rev1_msg
    );
    assert!(rev1_msg.contains("[5/5] Tab 5 [selected]"));
    let step5_msg = reqs[5].body["messages"].to_string();
    assert!(
        step5_msg.contains("executed"),
        "expected general execution ledger in {}",
        step5_msg
    );
    assert!(
        step5_msg.contains("counts"),
        "expected general action counts in {}",
        step5_msg
    );
    assert!(
        step5_msg.contains("key(closeTab)"),
        "expected prior closeTab entries in ledger"
    );
    assert!(
        step5_msg.contains("->"),
        "expected before->after state transitions in ledger"
    );
}

#[tokio::test]
async fn e2e_compact_projects_2d_coordinates_and_supports_visual_escalation() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        // Model sees 2D @(x,y) coordinates on controls; if visual needed it escalates via blocked:"visual"
        MockReply::Content(r#"{"blocked":"visual"}"#.into()),
        // Large card bounding box (>=64x36 px) triggers 1-pass direct click without crop refinement
        MockReply::Content(
            r#"{"point":[180,620],"box":[80,520,280,720],"label":"Row 2 Card 1"}"#.into(),
        ),
    ])
    .await;

    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Search Grid - Browser".into(),
        bounds: "0,0,1000,1000".into(),
        truncated: true,
        elements: vec![
            UiaElement {
                key: "r1c1".into(),
                kind: "Hyperlink".into(),
                name: "First Row Video".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([100, 200, 300, 400]),
            },
            UiaElement {
                key: "r2c1".into(),
                kind: "Hyperlink".into(),
                name: "Second Row Video".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([100, 520, 300, 720]),
            },
        ],
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Search Grid - Browser")],
        uia_snapshots: VecDeque::from(vec![snap]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, false);
    let out = engine.run("帮我打开第二行第一个视频").await;
    assert_eq!(out.route, "controls");
    assert_eq!(
        out.compact_calls, 1,
        "model sees 2D coords first and chooses visual escalation itself"
    );
    assert_eq!(out.visual_calls, 1);
    assert!(out.reply.contains("Row 2 Card 1"));

    // Verify 2D @(x,y) coordinates were projected into compact's observation
    let reqs = rec.lock().unwrap();
    let rev1 = reqs[1].body["messages"].to_string();
    assert!(
        rev1.contains("@(200,300)"),
        "expected Row 1 @(200,300) in {}",
        rev1
    );
    assert!(
        rev1.contains("@(200,620)"),
        "expected Row 2 @(200,620) in {}",
        rev1
    );

    assert!(
        backend
            .st
            .lock()
            .unwrap()
            .actions
            .iter()
            .any(|a| a == "click_rel:100:180,620"),
        "expected click_rel:100:180,620"
    );
}

#[tokio::test]
async fn e2e_agent_rejects_zero_tool_hallucinated_action_claim_and_forces_tool_call() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        // Iteration 0: model tries to lie that it opened the video with 0 tool calls!
        MockReply::Content("好的，已为你打开第二行第一个视频。".into()),
        // Iteration 1 after SYSTEM CHECK: model actually captures screenshot and clicks!
        MockReply::ToolCalls(vec![(
            "c1".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "c2".into(),
            "click_point".into(),
            json!({"x": 180, "y": 620}),
        )]),
        MockReply::Content("已点击第二行第一个视频。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Search Grid - Browser")],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine
        .run("你没有打开呀，请你帮我打开第二行第一个视频。")
        .await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["screenshot", "click_point"]);
    assert!(
        backend
            .st
            .lock()
            .unwrap()
            .actions
            .iter()
            .any(|a| a == "click_rel:100:180,620"),
        "expected click_rel:100:180,620"
    );

    let reqs = rec.lock().unwrap();
    let retry_payload = reqs[2].body["messages"].to_string();
    assert!(
        retry_payload.contains("SYSTEM CHECK: You called ZERO desktop tools"),
        "expected zero-tool hallucination correction nudge"
    );
}

#[tokio::test]
async fn e2e_agent_rejects_zero_tool_blind_not_found_refusal_and_forces_inspection() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        // Iteration 0: model blindly says "not seen" without ever calling screenshot or inspect_window!
        MockReply::Content("抱歉，没有看到“视频”，请先打开对应页面或确认内容。".into()),
        // Iteration 1 after SYSTEM CHECK: model captures screenshot and clicks
        MockReply::ToolCalls(vec![(
            "c1".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "c2".into(),
            "click_point".into(),
            json!({"x": 180, "y": 620}),
        )]),
        MockReply::Content("已点击第二行第一个视频。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Video Hub - Browser")],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("帮我打开第二行第一个视频。").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["screenshot", "click_point"]);

    let reqs = rec.lock().unwrap();
    let retry_payload = reqs[2].body["messages"].to_string();
    assert!(
        retry_payload.contains("SYSTEM CHECK: You called ZERO desktop tools"),
        "expected zero-tool blind refusal to trigger grounding check"
    );
}

#[tokio::test]
async fn e2e_codesign_speech_start_prefill_reuse_and_server_interrupt() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_bg = calls.clone();

    tokio::spawn(async move {
        let mut step = 0usize;
        while let Ok((mut sock, _)) = listener.accept().await {
            let calls_bg = calls_bg.clone();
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
            let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
            let first = head.lines().next().unwrap_or("");
            let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body_json: Value =
                serde_json::from_slice(&raw[head_end..]).unwrap_or_else(|_| json!({}));
            calls_bg
                .lock()
                .unwrap()
                .push((path.clone(), body_json.clone()));

            let (ct, body_str) = if path == "/v1/kv/capabilities" {
                (
                    "application/json",
                    json!({
                        "codesign_version": 1,
                        "features": ["priority_preempt", "prefill_only", "server_interrupt", "pin_registry"]
                    })
                    .to_string(),
                )
            } else if path == "/health" {
                (
                    "application/json",
                    json!({"status": "ok", "images": true, "loaded": true}).to_string(),
                )
            } else if path == "/v1/kv/interrupt" {
                (
                    "application/json",
                    json!({"ok": true, "cancelled": 1, "elapsed_ms": 0.2}).to_string(),
                )
            } else if body_json["prefill_only"].as_bool() == Some(true) {
                (
                    "application/json",
                    json!({
                        "id": "cmpl-prefill",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": ""}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 1200, "completion_tokens": 0, "prompt_tokens_details": {"cached_tokens": 0}},
                        "kv_duplex": {"status": "prefilled", "prompt_tokens": 1200, "cached_tokens": 0, "prefill_ms": 90.0, "preempted": false}
                    })
                    .to_string(),
                )
            } else {
                let reply = if step == 0 {
                    r#"{"op":"controls","ref":"w0"}"#
                } else {
                    r#"{"note":"click item","invoke":1,"final":true}"#
                };
                step += 1;
                let c1 = json!({"choices": [{"delta": {"content": reply}}]});
                let c2 = json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 1220, "completion_tokens": 12, "prompt_tokens_details": {"cached_tokens": 1195}}});
                (
                    "text/event-stream",
                    format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", c1, c2),
                )
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                ct,
                body_str.len(),
                body_str
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Demo Portal - Browser")],
        uia_snapshots: vec![UiaTreeSnapshot {
            window_id: "100".into(),
            title: "Demo Portal - Browser".into(),
            bounds: "0,0,1280,800".into(),
            truncated: false,
            elements: vec![UiaElement {
                key: "0/1".into(),
                kind: "Button".into(),
                name: "Submit".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: true,
                bounds: Some([120, 200, 240, 240]),
            }],
        }]
        .into(),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), format!("http://{}", addr), true);
    assert!(engine.on_speech_start().await);
    assert!(engine.await_speech_prefill().await);

    let out = engine.run("点击 Submit 按钮").await;
    assert_eq!(out.route, "controls");
    assert!(out.codesign_active);
    assert!(
        out.speculative_hit,
        "expected compact step 1 to reuse speech_start prefill"
    );
    assert!(out.cached_tokens >= 1195);

    let _stop_ms = engine.interrupt("barge_in").await;
    let _emergency_ms = engine.stop_and_reset_all("emergency_stop").await;
    let logged = calls.lock().unwrap();
    assert!(logged.iter().any(|(p, _)| p == "/v1/kv/capabilities"));
    assert!(logged.iter().any(|(p, b)| p == "/v1/chat/completions"
        && b["prefill_only"] == Value::Bool(true)
        && b["kv_priority"] == "background"
        && b["prompt_cache_key"] == "dive-compact-live"));
    assert!(logged.iter().any(|(p, b)| p == "/v1/chat/completions"
        && b["kv_priority"] == "interactive"
        && b["prompt_cache_key"] == "dive-compact-live"));
    assert!(logged.iter().any(|(p, b)| p == "/v1/kv/interrupt"
        && b["reason"] == "barge_in"
        && b["scope"] == "fast"));
    assert!(logged.iter().any(|(p, b)| p == "/v1/kv/interrupt"
        && b["reason"] == "emergency_stop"
        && b["scope"] == "all"));
}

#[tokio::test]
async fn e2e_compact_to_agent_handoff_carries_executed_ledger_counts_and_keys() {
    let tab_snap = |tabs: &[(&str, &str, bool)], title: &str| UiaTreeSnapshot {
        window_id: "100".into(),
        title: title.into(),
        bounds: "0,0,1280,800".into(),
        truncated: false,
        elements: tabs
            .iter()
            .map(|(k, name, sel)| UiaElement {
                key: (*k).into(),
                kind: "TabItem".into(),
                name: (*name).into(),
                value: None,
                focused: *sel,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: true,
                selected: *sel,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: None,
            })
            .collect(),
    };

    let snap1 = tab_snap(
        &[
            ("t1", "TabOne", false),
            ("t2", "TabTwo", false),
            ("t3", "TabThree", false),
            ("t4", "TabFour", true),
        ],
        "TabFour - Browser",
    );
    let snap2 = tab_snap(
        &[
            ("t1", "TabOne", true),
            ("t2", "TabTwo", false),
            ("t3", "TabThree", false),
            ("t4", "TabFour", false),
        ],
        "TabOne - Browser",
    );
    let snap3 = tab_snap(
        &[
            ("t2", "TabTwo", true),
            ("t3", "TabThree", false),
            ("t4", "TabFour", false),
        ],
        "TabTwo - Browser",
    );

    let (url, recorded) = spawn_mock_kvmem(vec![
        // fast -> controls
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        // compact step 1: select TabOne (#1)
        MockReply::Content(r#"{"note":"select TabOne first","invoke":1}"#.into()),
        // compact step 2: close TabOne
        MockReply::Content(r#"{"note":"close TabOne","key":"closeTab"}"#.into()),
        // compact step 3: escalate to agent after closing 1 tab
        MockReply::Content(r#"{"note":"handoff remaining work","blocked":"delegate"}"#.into()),
        // agent turn 1: closes ONLY 1 more tab (TabTwo) using handoff counts
        MockReply::ToolCalls(vec![(
            "c1".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "w", "mods": ["ctrl"]}]}),
        )]),
        MockReply::Content("已关闭前两个标签页，当前为 TabThree。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("TabFour - Browser")],
        uia_snapshots: VecDeque::from(vec![snap1, snap2, snap3]),
        title_sequence_on_poll: VecDeque::from(vec![
            "TabFour - Browser".into(),  // step 1 before_win
            "TabOne - Browser".into(),   // step 1 nav poll
            "TabOne - Browser".into(),   // step 1 after_win
            "TabOne - Browser".into(),   // step 2 before_win
            "TabTwo - Browser".into(),   // step 2 fast_tab_key poll
            "TabTwo - Browser".into(),   // step 2 after_win
            "TabThree - Browser".into(), // agent send_keys after_title
        ]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, false);
    let out = engine.run("把前两个标签页都关掉").await;
    assert_eq!(out.route, "controls->agent");
    assert_eq!(out.compact_calls, 3);
    assert_eq!(out.agent_calls, 2);

    // Verify agent Turn 1 received the full handoff ledger, counts, and remaining control keys
    let reqs = recorded.lock().unwrap();
    let agent_req = reqs
        .iter()
        .find(|r| r.body.get("tools").is_some())
        .expect("expected escalated agent request");
    let user_text = agent_req.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .unwrap_or("");
    assert!(
        user_text.contains("[Handoff from compact control inspector (delegate):"),
        "missing handoff header: {}",
        user_text
    );
    assert!(
        user_text.contains("Already executed steps") && user_text.contains("key(closeTab)"),
        "missing executed ledger: {}",
        user_text
    );
    assert!(
        user_text.contains("\"key(closeTab)\":1"),
        "missing action counts: {}",
        user_text
    );
    assert!(
        user_text.contains("[t2] TabItem \"[1/3] TabTwo [selected]\""),
        "missing remaining controls: {}",
        user_text
    );

    // Total Ctrl+W dispatches across compact + agent must be exactly 2
    let close_count = backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .filter(|a| a.starts_with("keys:") && a.contains("ctrl+w"))
        .count();
    assert_eq!(close_count, 2, "must close exactly 2 tabs total");
}

#[tokio::test]
async fn e2e_empty_uia_visual_qa_handoff_attaches_live_screenshot_to_agent_turn1() {
    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Metrics Canvas".into(),
        bounds: "0,0,1000,700".into(),
        truncated: false,
        elements: vec![],
    };
    let (url, recorded) = spawn_mock_kvmem(vec![
        // Turn 1: fast -> controls
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        // try_window_visual sees Q&A request -> returns blocked:true without clicking
        MockReply::Content(r#"{"blocked":true}"#.into()),
        // Agent answers directly in 1 call using the attached live screenshot!
        MockReply::Content("柱状图中 Q4 比 Q1 高 35。".into()),
        // Turn 2 follow-up: fast -> delegate (to verify sanitize_history keeps Turn 1 text)
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("35 对应的增长率是 140%。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Metrics Canvas")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend, url, false);

    let t1 = engine.run("图里 Q4 比 Q1 高多少").await;
    assert_eq!(t1.route, "controls->agent");
    assert_eq!(t1.visual_calls, 1);
    assert_eq!(t1.agent_calls, 1);
    assert!(
        t1.steps.is_empty(),
        "should answer directly without duplicate screenshot tool"
    );
    assert!(t1.reply.contains("35"));

    let t2 = engine.run("增长了百分之多少").await;
    assert_eq!(t2.agent_calls, 1);
    assert!(t2.reply.contains("140%"));

    // Verify Turn 1 agent call received image_url directly, and Turn 2 sanitized image_url while keeping text
    let reqs = recorded.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 2);

    let t1_user = agent_reqs[0].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    let parts = t1_user["content"]
        .as_array()
        .expect("expected multimodal Turn 1 handoff");
    assert!(parts.iter().any(|p| p["type"] == "image_url"));
    assert!(parts
        .iter()
        .any(|p| p["type"] == "text" && p["text"].as_str().unwrap_or("").contains("Q4 比 Q1")));

    // On Turn 2 (below Hard Watermark), Turn 1's multimodal user message is preserved
    // append-only (retaining both text prompt and image_url for KV prefix stability).
    let t1_msgs = agent_reqs[0].body["messages"].as_array().unwrap();
    let t2_msgs = agent_reqs[1].body["messages"].as_array().unwrap();
    assert!(t2_msgs.len() > t1_msgs.len());
    assert_eq!(
        &t2_msgs[..t1_msgs.len()],
        t1_msgs.as_slice(),
        "expected Turn 1 multimodal message preserved append-only below Hard Watermark"
    );
}

#[tokio::test]
async fn e2e_agent_runs_safe_command_and_blocks_destructive_command() {
    let tmp = std::env::temp_dir().join(format!("kvdive_shell_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let doc = tmp.join("draft.txt");
    std::fs::write(&doc, "hello").unwrap();
    let tmp_str = tmp.to_string_lossy().to_string();
    let doc_str = doc.to_string_lossy().to_string();

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "c1".into(),
            "run_command".into(),
            json!({"command": "rm -rf /"}),
        )]),
        MockReply::ToolCalls(vec![(
            "c2".into(),
            "run_command".into(),
            json!({"command": "echo CREATE_REPORT", "cwd": tmp_str}),
        )]),
        MockReply::Content("已生成 report.txt。".into()),
    ])
    .await;

    let mut win = browser_win("Editor - draft.txt");
    win.doc_path = Some(doc_str.clone());
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("帮我在当前目录生成一个报告文件").await;

    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["run_command", "run_command"]);
    assert!(out.reply.contains("report.txt"));

    let actions = backend.st.lock().unwrap().actions.clone();
    assert!(
        !actions.iter().any(|a| a.contains("rm -rf")),
        "destructive command must be blocked before backend: {:?}",
        actions
    );
    assert!(actions.iter().any(|a| a == "shell:echo CREATE_REPORT"));

    let reqs = rec.lock().unwrap();
    let msgs_all = reqs.last().unwrap().body["messages"].to_string();
    assert!(
        msgs_all.contains("refused by safety guard"),
        "expected shell_guard refusal receipt in {}",
        msgs_all
    );
    assert!(
        msgs_all.contains("report.txt") && msgs_all.contains("cwd_created"),
        "expected cwd_created receipt in {}",
        msgs_all
    );
    assert!(
        msgs_all.contains("open_files") && msgs_all.contains("write_locked_by_app"),
        "expected open_files receipt in {}",
        msgs_all
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn e2e_unified_agent_receives_visible_controls_and_ui_diff_when_compact_disabled() {
    let (url, rec) = spawn_mock_kvmem(vec![
        // Fast planner chooses controls, but compact_enabled=false redirects straight to agent
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        MockReply::ToolCalls(vec![(
            "a1".into(),
            "act_control".into(),
            json!({"key": "chk_agree", "action": "invoke"}),
        )]),
        MockReply::Content("已勾选同意并确认弹窗出现。".into()),
    ])
    .await;

    let snap1 = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Settings Dialog".into(),
        bounds: "0,0,1000,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "chk_agree".into(),
                kind: "CheckBox".into(),
                name: "Agree Terms".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([100, 200, 300, 240]),
            },
            UiaElement {
                key: "btn_save".into(),
                kind: "Button".into(),
                name: "Save".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([100, 280, 240, 320]),
            },
        ],
    };
    let snap2 = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Settings Dialog".into(),
        bounds: "0,0,1000,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "chk_agree".into(),
                kind: "CheckBox".into(),
                name: "Agree Terms".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: true,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([100, 200, 300, 240]),
            },
            UiaElement {
                key: "btn_confirm".into(),
                kind: "Button".into(),
                name: "Confirm Now".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([300, 280, 440, 320]),
            },
        ],
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Settings Dialog")],
        uia_snapshots: VecDeque::from(vec![snap1, snap2]),
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.compact_enabled = false;
    let engine = DesktopEngine::new(backend, cfg);

    let out = engine.run("勾选 Agree Terms").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.compact_calls, 0);
    assert_eq!(out.steps, vec!["act_control"]);

    let reqs = rec.lock().unwrap();
    let agent_step1 = reqs[1].body["messages"].to_string();
    assert!(
        agent_step1.contains("[Visible controls]") && agent_step1.contains("[unchecked]"),
        "expected Turn-1 [Visible controls] with [unchecked] in {}",
        agent_step1
    );
    let agent_step2 = reqs[2].body["messages"].to_string();
    assert!(
        agent_step2.contains("ui_added") && agent_step2.contains("Confirm Now"),
        "expected post-action ui_added diff in {}",
        agent_step2
    );
    assert!(
        agent_step2.contains("ui_changed") && agent_step2.contains("[checked]"),
        "expected post-action ui_changed diff in {}",
        agent_step2
    );
}

#[tokio::test]
async fn e2e_soft_hold_pauses_action_dispatch_and_backchannel_resumes_cleanly() {
    use kv_core::engine::PreviewAction;

    let (url, _rec) = spawn_mock_kvmem(vec![
        MockReply::DelayedStream {
            delay_ms: 80,
            content: r#"{"op":"keys","ref":"w0","keys":["copy"]}"#.into(),
        },
        MockReply::DelayedStream {
            delay_ms: 300,
            content: r#"{"op":"keys","ref":"w0","keys":["paste"]}"#.into(),
        },
    ])
    .await;
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Doc Editor")],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = Arc::new(make_full_fast_engine(backend.clone(), url, false));

    // Turn 1: soft-hold on steer preview, then resume on backchannel so action completes cleanly
    let eng1 = engine.clone();
    let h1 = tokio::spawn(async move { eng1.run("复制当前内容").await });
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        engine.on_preview_text("等一下").await,
        PreviewAction::SoftHold
    );
    tokio::time::sleep(Duration::from_millis(90)).await;
    // Action must still be held while soft_hold is true!
    assert!(
        backend.st.lock().unwrap().actions.is_empty(),
        "no OS action should dispatch while soft_hold is active"
    );
    assert_eq!(engine.on_preview_text("嗯嗯").await, PreviewAction::Resume);
    let out1 = h1.await.unwrap();
    assert!(!out1.cancelled);
    assert!(backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .any(|a| a.contains("ctrl+c")));

    // Turn 2: fast stop word on PreviewText cancels immediately with zero paste dispatched
    let eng2 = engine.clone();
    let h2 = tokio::spawn(async move { eng2.run("粘贴内容").await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(engine.on_preview_text("停").await, PreviewAction::Cancel);
    let out2 = h2.await.unwrap();
    assert!(out2.cancelled || out2.reply.contains("已停止"));
    assert!(
        !backend
            .st
            .lock()
            .unwrap()
            .actions
            .iter()
            .any(|a| a.contains("ctrl+v")),
        "cancelled turn must not dispatch trailing paste"
    );
}

#[tokio::test]
async fn e2e_compact_projects_checkbox_state_and_handles_multicontrol_form() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        MockReply::Content(r#"{"note":"fill name","fill":1,"text":"Alice"}"#.into()),
        MockReply::Content(r#"{"note":"check box","invoke":2}"#.into()),
        MockReply::Content(r#"{"note":"submit form","invoke":3,"final":true}"#.into()),
    ])
    .await;

    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Signup Form".into(),
        bounds: "0,0,1000,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "ed_name".into(),
                kind: "Edit".into(),
                name: "Name".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: true,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([100, 100, 400, 140]),
            },
            UiaElement {
                key: "chk_tos".into(),
                kind: "CheckBox".into(),
                name: "Accept Terms".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([100, 160, 300, 200]),
            },
            UiaElement {
                key: "btn_submit".into(),
                kind: "Button".into(),
                name: "Register".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([100, 220, 260, 260]),
            },
        ],
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Signup Form")],
        uia_snapshots: VecDeque::from(vec![snap]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, false);
    let out = engine
        .run("填入 Alice，勾选 Accept Terms 并点击 Register")
        .await;
    assert_eq!(out.route, "controls");
    assert_eq!(out.compact_calls, 3);
    assert_eq!(out.compact_final_hits, 1);

    let reqs = rec.lock().unwrap();
    let rev1 = reqs[1].body["messages"].to_string();
    assert!(
        rev1.contains("Accept Terms [unchecked]"),
        "expected [unchecked] projection in {}",
        rev1
    );
    let actions = backend.st.lock().unwrap().actions.clone();
    assert!(actions
        .iter()
        .any(|a| a.starts_with("setval:100:ed_name:Alice")));
    assert!(actions.iter().any(|a| a.starts_with("invoke:100:chk_tos:")));
    assert!(actions
        .iter()
        .any(|a| a.starts_with("invoke:100:btn_submit:")));
}

#[tokio::test]
async fn e2e_compact_delegate_carries_handoff_context_into_agent() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        MockReply::Content(r#"{"note":"fill search","fill":1,"text":"Demo"}"#.into()),
        MockReply::Content(r#"{"note":"needs agent","blocked":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "t1".into(),
            "act_control".into(),
            json!({"key": "btn_go", "action": "invoke"}),
        )]),
        MockReply::Content("已继续完成提交。".into()),
    ])
    .await;

    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Form Page".into(),
        bounds: "0,0,1000,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "ed_q".into(),
                kind: "Edit".into(),
                name: "Query".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: true,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([100, 100, 400, 140]),
            },
            UiaElement {
                key: "btn_go".into(),
                kind: "Button".into(),
                name: "Go".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([420, 100, 500, 140]),
            },
        ],
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Form Page")],
        uia_snapshots: VecDeque::from(vec![snap]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend, url, false);
    let out = engine.run("输入 Demo 并继续处理").await;
    assert_eq!(out.route, "controls->agent");
    assert_eq!(out.compact_calls, 2);
    assert_eq!(out.steps, vec!["act_control"]);

    let reqs = rec.lock().unwrap();
    let agent_first = reqs[3].body["messages"].to_string();
    assert!(
        agent_first.contains("[Handoff from compact")
            && agent_first.contains("Already executed steps")
            && agent_first.contains("btn_go"),
        "expected compact handoff with executed ledger and keys in {}",
        agent_first
    );
}

#[tokio::test]
async fn e2e_codesign_agent_speech_start_prefill_when_compact_disabled() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_bg = calls.clone();

    tokio::spawn(async move {
        let mut step = 0usize;
        while let Ok((mut sock, _)) = listener.accept().await {
            let calls_bg = calls_bg.clone();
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
            let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
            let first = head.lines().next().unwrap_or("");
            let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body_json: Value =
                serde_json::from_slice(&raw[head_end..]).unwrap_or_else(|_| json!({}));
            calls_bg
                .lock()
                .unwrap()
                .push((path.clone(), body_json.clone()));

            let (ct, body_str) = if path == "/v1/kv/capabilities" {
                (
                    "application/json",
                    json!({
                        "codesign_version": 1,
                        "features": ["priority_preempt", "prefill_only", "server_interrupt", "pin_registry", "vision_preencode"]
                    })
                    .to_string(),
                )
            } else if path == "/health" {
                (
                    "application/json",
                    json!({"status": "ok", "images": true, "loaded": true}).to_string(),
                )
            } else if path == "/v1/vision/preencode" {
                (
                    "application/json",
                    json!({"ok": true, "preempted": false, "tokens": 64, "elapsed_ms": 42.0, "on_cpu": true})
                        .to_string(),
                )
            } else if body_json["prefill_only"].as_bool() == Some(true) {
                (
                    "application/json",
                    json!({
                        "id": "cmpl-prefill",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": ""}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 900, "completion_tokens": 0, "prompt_tokens_details": {"cached_tokens": 0}},
                        "kv_duplex": {"status": "prefilled", "prompt_tokens": 900, "cached_tokens": 0, "prefill_ms": 65.0, "preempted": false}
                    })
                    .to_string(),
                )
            } else if body_json["stream"].as_bool() == Some(false) {
                // warm_lane responses
                (
                    "application/json",
                    json!({
                        "choices": [{"message": {"content": "ready"}}],
                        "usage": {"prompt_tokens": 600, "completion_tokens": 2}
                    })
                    .to_string(),
                )
            } else {
                let (ct, body) = if step == 0 {
                    // fast planner -> controls (redirected to agent since compact_enabled=false)
                    let c1 = json!({"choices": [{"delta": {"content": r#"{"op":"controls","ref":"w0"}"#}}]});
                    let c2 = json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 500, "completion_tokens": 8, "prompt_tokens_details": {"cached_tokens": 480}}});
                    (
                        "text/event-stream",
                        format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", c1, c2),
                    )
                } else {
                    // agent reply on prefilled dive-agent-live lane
                    let c1 =
                        json!({"choices": [{"delta": {"content": "当前窗口包含 Submit 按钮。"}}]});
                    let c2 = json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 940, "completion_tokens": 10, "prompt_tokens_details": {"cached_tokens": 890}}});
                    (
                        "text/event-stream",
                        format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", c1, c2),
                    )
                };
                step += 1;
                (ct, body)
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                ct,
                body_str.len(),
                body_str
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Unified Portal")],
        uia_snapshots: vec![UiaTreeSnapshot {
            window_id: "100".into(),
            title: "Unified Portal".into(),
            bounds: "0,0,1280,800".into(),
            truncated: false,
            elements: vec![UiaElement {
                key: "0/1".into(),
                kind: "Button".into(),
                name: "Submit".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: true,
                bounds: Some([120, 200, 240, 240]),
            }],
        }]
        .into(),
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = format!("http://{}", addr);
    cfg.kvcache_enabled = true;
    cfg.compact_enabled = false;
    let engine = DesktopEngine::new(backend, cfg);

    // Warm lanes so agent lane is marked warmed, then trigger speech_start prefill
    let _ = engine.warm().await;
    assert!(engine.on_speech_start().await);
    assert!(engine.await_speech_prefill().await);

    let out = engine.run("这个页面上有什么按钮").await;
    assert_eq!(out.route, "delegate->agent");
    assert!(out.codesign_active);
    assert!(
        out.speculative_hit,
        "expected unified agent to reuse dive-agent-live prefill"
    );

    let logged = calls.lock().unwrap();
    assert!(logged.iter().any(|(p, b)| p == "/v1/chat/completions"
        && b["prefill_only"] == Value::Bool(true)
        && b["prompt_cache_key"] == "dive-agent-live"));
    let preencoded_url = logged
        .iter()
        .find(|(p, _)| p == "/v1/vision/preencode")
        .and_then(|(_, b)| b["image_url"].as_str())
        .expect("expected sparse-UIA SpeechStart to fire concurrent /v1/vision/preencode");
    let turn1_img_url = logged
        .iter()
        .find(|(p, b)| {
            p == "/v1/chat/completions"
                && b["kv_priority"] == "interactive"
                && b["prompt_cache_key"] == "dive-agent-live"
        })
        .and_then(|(_, b)| b["messages"].as_array())
        .and_then(|msgs| {
            msgs.iter().find_map(|m| {
                m["content"].as_array().and_then(|arr| {
                    arr.iter()
                        .find(|part| part["type"] == "image_url")
                        .and_then(|part| part["image_url"]["url"].as_str())
                })
            })
        })
        .expect("expected Turn 1 agent request to carry prewarmed image_url");
    assert_eq!(
        preencoded_url, turn1_img_url,
        "Turn 1 agent image_url MUST match pre-encoded /v1/vision/preencode bytes verbatim for VisionShm cache hit"
    );
}

#[tokio::test]
async fn e2e_agent_right_click_double_click_and_drag_point() {
    let (url, _rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![
            (
                "tc1".into(),
                "click_point".into(),
                json!({"window_id":"100","x":420,"y":310,"button":"right"}),
            ),
            (
                "tc2".into(),
                "click_point".into(),
                json!({"window_id":"100","x":450,"y":360,"button":"double"}),
            ),
            (
                "tc3".into(),
                "drag_point".into(),
                json!({"window_id":"100","from_x":250,"from_y":500,"to_x":780,"to_y":500}),
            ),
        ]),
        MockReply::Content("已完成右键点击、双击和滑块拖动。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Interactive Canvas")],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("右键打开菜单并把滑块拖到右侧").await;
    assert_eq!(out.route, "delegate->agent");
    assert!(out.reply.contains("完成"));

    let actions = backend.st.lock().unwrap().actions.clone();
    assert!(
        actions.iter().any(|a| a == "click_rel:100:right:420,310"),
        "expected right click in {:?}",
        actions
    );
    assert!(
        actions.iter().any(|a| a == "click_rel:100:double:450,360"),
        "expected double click in {:?}",
        actions
    );
    assert!(
        actions.iter().any(|a| a == "drag_rel:100:250,500->780,500"),
        "expected drag_point in {:?}",
        actions
    );
}

#[test]
fn unit_has_gui_lock_file_detects_libreoffice_lock() {
    let dir = std::env::temp_dir().join(format!("kvdive_gui_lock_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let doc = dir.join("实验说明.odt");
    let lock = dir.join(".~lock.实验说明.odt#");
    std::fs::write(&doc, "doc").unwrap();
    assert!(!kv_core::agent::has_gui_lock_file(
        doc.to_string_lossy().as_ref()
    ));
    std::fs::write(&lock, "lock").unwrap();
    assert!(kv_core::agent::has_gui_lock_file(
        doc.to_string_lossy().as_ref()
    ));
    let _ = std::fs::remove_file(&lock);
    let _ = std::fs::remove_file(&doc);
    let _ = std::fs::remove_dir(&dir);
}

#[tokio::test]
async fn e2e_fast_keys_ordinal_tab_escalates_to_grounded_agent() {
    let (url, _rec) = spawn_mock_kvmem(vec![
        // Fast router mistakenly tries to approximate "第一个标签页" as documentStart
        MockReply::Content(
            r#"{"multi":false,"op":"keys","ref":"w0","keys":["documentStart"]}"#.into(),
        ),
        // Escalated unified agent inspects `[tab 1/2]` and clicks tab 1 directly
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "act_control".into(),
            json!({"window_id":"100","key":"0/0/1","action":"click"}),
        )]),
        MockReply::Content("已切换到第 1 个标签页（Workspace App）。".into()),
    ])
    .await;

    let tab_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Video Feed — Browser".into(),
        bounds: "0,0,1280,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "0/0/1".into(),
                kind: "TabItem".into(),
                name: "Workspace App".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: true,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([40, 20, 220, 52]),
            },
            UiaElement {
                key: "0/0/2".into(),
                kind: "TabItem".into(),
                name: "Video Feed".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: true,
                selected: true,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([230, 20, 410, 52]),
            },
        ],
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Video Feed — Browser")],
        uia_snapshots: vec![tab_snap].into(),
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.fast_route_mode = FastRouteMode::Full;
    cfg.fast_enabled = true;
    cfg.compact_enabled = false;
    let engine = DesktopEngine::new(backend.clone(), cfg);
    let out = engine.run("帮我切到第一个标签页").await;
    assert_eq!(out.route, "delegate->agent");
    assert!(out.reply.contains("第 1 个标签页"));

    let actions = backend.st.lock().unwrap().actions.clone();
    assert!(
        !actions.iter().any(|a| a.contains("home")),
        "must NOT blind-fire Ctrl+Home for ordinal tab switch: {:?}",
        actions
    );
    assert!(
        actions.iter().any(|a| a.contains("0/0/1")),
        "expected grounded click/invoke on tab 0/0/1 in {:?}",
        actions
    );
}

#[tokio::test]
async fn e2e_cross_route_session_turn_ledger_visible_to_agent() {
    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: handled purely by fast reflex route (never enters AgentSession)
        MockReply::Content(
            r#"{"multi":false,"op":"launch","name":"计算器","alt":"Calculator"}"#.into(),
        ),
        // Turn 2: routed to agent — must see Turn 1 inside `[Recent session turns]`
        MockReply::Content(r#"{"multi":false,"op":"delegate"}"#.into()),
        MockReply::Content("你刚才让我打开了计算器。".into()),
        // Turn 3 after reset_session(): `[Recent session turns]` must be cleared
        MockReply::Content(r#"{"multi":false,"op":"delegate"}"#.into()),
        MockReply::Content("当前会话还没有历史操作。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Workspace — Firefox")],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);

    let t1 = engine.run("帮我打开计算器").await;
    assert_eq!(t1.route, "launch");

    let t2 = engine.run("我刚才让你打开了什么应用").await;
    assert_eq!(t2.route, "delegate->agent");
    assert!(t2.reply.contains("计算器"));

    engine.reset_session().await;
    let t3 = engine.run("刚才做了什么").await;
    assert_eq!(t3.route, "delegate->agent");

    let reqs = rec.lock().unwrap();
    // Request 0 = turn 1 fast, Request 1 = turn 2 fast, Request 2 = turn 2 agent, Request 4 = turn 3 agent
    assert_eq!(reqs.len(), 5);
    let turn2_agent_str = reqs[2].body["messages"].to_string();
    assert!(
        turn2_agent_str.contains("[Recent session turns]")
            && turn2_agent_str.contains("打开计算器"),
        "expected Turn 1 fast op in Turn 2 agent prompt, got: {}",
        turn2_agent_str
    );
    let turn3_agent_str = reqs[4].body["messages"].to_string();
    assert!(
        !turn3_agent_str.contains("[Recent session turns]"),
        "expected reset_session() to clear recent_turns ledger, got: {}",
        turn3_agent_str
    );
}

#[tokio::test]
async fn e2e_act_control_checkbox_never_double_toggles_when_48x32_unchanged() {
    let (url, _rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "act_control".into(),
            json!({"window_id":"100","key":"0/2","action":"click"}),
        )]),
        MockReply::Content("已勾选同步邮件通知。".into()),
    ])
    .await;

    let make_cb_snap = |checked: bool| UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Form Page — Browser".into(),
        bounds: "0,0,1280,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "0/1".into(),
                kind: "Edit".into(),
                name: "Name".into(),
                value: Some("Alice".into()),
                focused: false,
                enabled: true,
                value_writable: true,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: true,
                bounds: Some([100, 100, 400, 140]),
            },
            UiaElement {
                key: "0/2".into(),
                kind: "CheckBox".into(),
                name: "同步邮件通知".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: true,
                selected: checked,
                password: false,
                inside_doc: true,
                shallow: true,
                bounds: Some([100, 180, 120, 200]),
            },
        ],
    };

    // mutate_on_action = false simulates a tiny 14x14px checkbox tick that does NOT alter the 48x32 frame!
    // Snapshot 1 (Turn 1 pre-read): unchecked; Snapshot 2 (post-click verify): checked; Snapshot 3 (ui_diff): checked.
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Form Page — Browser")],
        uia_snapshots: vec![make_cb_snap(false), make_cb_snap(true), make_cb_snap(true)].into(),
        mutate_on_action: false,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("勾选同步邮件通知").await;
    assert_eq!(out.route, "delegate->agent");

    let actions = backend.st.lock().unwrap().actions.clone();
    assert_eq!(
        actions.iter().filter(|a| a.contains("0/2")).count(),
        1,
        "checkbox click must NOT double-toggle via invoke fallback when selected state already flipped: {:?}",
        actions
    );
}

#[tokio::test]
async fn e2e_send_keys_save_surfaces_modal_dialog_controls() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "send_keys".into(),
            json!({"window_id":"100","chords":[{"key":"s","mods":["ctrl"]}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "act_control".into(),
            json!({"window_id":"200","key":"0/1","action":"invoke"}),
        )]),
        MockReply::Content("已确认保存。".into()),
    ])
    .await;

    let mut modal = browser_win("Confirm File Format");
    modal.id = "200".into();
    modal.active = true;

    let parent_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Deck.pptx - Presentation".into(),
        bounds: "0,0,1280,800".into(),
        truncated: false,
        elements: vec![UiaElement {
            key: "0/0".into(),
            kind: "Button".into(),
            name: "Dissolve".into(),
            value: None,
            focused: false,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: true,
            select_pattern: true,
            selected: true,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: Some([1000, 300, 1080, 360]),
        }],
    };
    let modal_snap = UiaTreeSnapshot {
        window_id: "200".into(),
        title: "Confirm File Format".into(),
        bounds: "320,240,960,560".into(),
        truncated: false,
        elements: vec![UiaElement {
            key: "0/1".into(),
            kind: "Button".into(),
            name: "Use Target Format".into(),
            value: None,
            focused: true,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: true,
            select_pattern: false,
            selected: false,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: Some([620, 460, 840, 500]),
        }],
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Deck.pptx - Presentation")],
        uia_snapshots: vec![parent_snap, modal_snap.clone(), modal_snap].into(),
        spawn_modal_on_save: Some(modal),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("保存演示文稿").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["send_keys", "act_control"]);

    let reqs = rec.lock().unwrap();
    let msg_after_save = reqs[2].body["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        msg_after_save.contains("\"active_window_changed\":true")
            && msg_after_save.contains("\"active_window_id\":\"200\"")
            && msg_after_save.contains("dialog_controls")
            && msg_after_save.contains("Use Target Format"),
        "expected save receipt to surface new modal dialog id and controls, got: {}",
        msg_after_save
    );
}

#[tokio::test]
async fn e2e_click_point_reanchors_moving_target_before_click() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let encode_modal_png = |mx: u32, my: u32| -> String {
        let (w, h) = (480u32, 270u32);
        let mut img = RgbImage::from_fn(w, h, |_, y| {
            let v = if (y / 8) % 2 == 0 { 110 } else { 126 };
            Rgb([v, v, v])
        });
        let (mw, mh) = (84u32, 56u32);
        for dy in 0..mh {
            for dx in 0..mw {
                let x = mx + dx;
                let y = my + dy;
                if x < w && y < h {
                    let border = dx < 2 || dx >= mw - 2 || dy < 2 || dy >= mh - 2;
                    let c = if border {
                        Rgb([20, 50, 140])
                    } else {
                        Rgb([250, 250, 250])
                    };
                    img.put_pixel(x, y, c);
                }
            }
        }
        let bx = mx + mw - 22;
        let by = my + 6;
        for dy in 0..10 {
            for dx in 0..18 {
                let x = bx + dx;
                let y = by + dy;
                if x < w && y < h {
                    let border = dx == 0 || dx == 17 || dy == 0 || dy == 9;
                    let glyph = (5..=12).contains(&dx) && (dy == 3 || dy == 6 || dx == 5 + dy);
                    let c = if border {
                        Rgb([80, 90, 110])
                    } else if glyph {
                        Rgb([15, 15, 25])
                    } else {
                        Rgb([225, 230, 238])
                    };
                    img.put_pixel(x, y, c);
                }
            }
        }
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };

    // Frame 1 (screenshot seen by LLM): modal at (70, 60) -> Close center (70+84-22+9, 60+6+5) = (141, 71)
    let f1 = encode_modal_png(70, 60);
    // Frame 2 (fresh frame grabbed right before click_point): modal drifted to (185, 130) -> Close center (256, 141)
    let f2 = encode_modal_png(185, 130);
    let old_nx = (141.0_f64 / 479.0 * 1000.0).round() as i32; // ~294
    let old_ny = (71.0_f64 / 269.0 * 1000.0).round() as i32; // ~264
    let new_nx = (256.0_f64 / 479.0 * 1000.0).round() as i32; // ~534
    let new_ny = (141.0_f64 / 269.0 * 1000.0).round() as i32; // ~524

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": old_nx, "y": old_ny}),
        )]),
        MockReply::Content("已关闭移动弹窗。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Travel Portal - Browser")],
        capture_frames: vec![f1, f2].into(),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("关闭漂移弹窗").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["screenshot", "click_point"]);

    // Verify backend received the LIVE re-anchored click near (534, 524), NOT stale (294, 264)!
    let actions = backend.st.lock().unwrap().actions.clone();
    let click_act = actions
        .iter()
        .find(|a| a.starts_with("click_rel:100:"))
        .expect("expected click_rel action");
    let coords: Vec<i32> = click_act
        .trim_start_matches("click_rel:100:")
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    assert!(
        (coords[0] - new_nx).abs() <= 6 && (coords[1] - new_ny).abs() <= 8,
        "expected re-anchored click near ({}, {}), got {:?}",
        new_nx,
        new_ny,
        coords
    );

    let reqs = rec.lock().unwrap();
    let msgs_after_click = reqs[3].body["messages"].as_array().unwrap();
    let msg_after_click = msgs_after_click
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        msg_after_click.contains("\"reanchored\""),
        "expected reanchored telemetry in click receipt, got: {}",
        msg_after_click
    );
    assert!(
        msg_after_click.contains("\"auto_screenshot\":true"),
        "expected post-click auto_screenshot in visual mode, got: {}",
        msg_after_click
    );
}

#[tokio::test]
async fn e2e_click_point_hover_dispatches_hover_without_clicking() {
    let (url, _rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 140, "y": 175, "button": "hover"}),
        )]),
        MockReply::Content("已展开级联子菜单。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Editor — Window")],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("悬停展开子菜单").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["click_point"]);

    let actions = backend.st.lock().unwrap().actions.clone();
    assert!(
        actions.iter().any(|a| a == "click_rel:100:hover:140,175"),
        "expected hover action, got: {:?}",
        actions
    );
}

#[tokio::test]
async fn e2e_zoom_region_and_screenshot_mark_last_pointer_feedback() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let make_png = |w: u32, h: u32| -> String {
        let img = RgbImage::from_pixel(w, h, Rgb([48, 52, 60]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 140, "y": 175, "button": "hover"}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "zoom_region".into(),
            json!({"x": 140, "y": 175, "size": 480}),
        )]),
        MockReply::Content("已完成放大与落点确认。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Editor — Window")],
        capture_frames: vec![make_png(640, 360)].into(),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("放大核对菜单落点").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["click_point", "screenshot", "zoom_region"]);

    let reqs = rec.lock().unwrap();
    // Screenshot receipt (before tc3) must report last_pointer_marked=(140, 175)
    let msgs_after_shot = reqs[3].body["messages"].as_array().unwrap();
    let shot_tool_msg = msgs_after_shot
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        shot_tool_msg.contains("\"last_pointer_marked\":{\"x\":140,\"y\":175}"),
        "expected last_pointer_marked in screenshot receipt, got: {}",
        shot_tool_msg
    );
    // Zoom receipt (before final reply) must include crop_norm_bounds and ruler hint
    let msgs_after_zoom = reqs[4].body["messages"].as_array().unwrap();
    let zoom_tool_msg = msgs_after_zoom
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        zoom_tool_msg.contains("crop_norm_bounds") && zoom_tool_msg.contains("top cyan ticks"),
        "expected zoom_region ruler receipt, got: {}",
        zoom_tool_msg
    );
}

#[tokio::test]
async fn e2e_adaptive_short_thinking_and_focused_control_receipt() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let make_png = |w: u32, h: u32| -> String {
        let img = RgbImage::from_pixel(w, h, Rgb([48, 52, 60]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };

    let focused_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Editor — Window".into(),
        bounds: "0,0,1280,720".into(),
        elements: vec![UiaElement {
            key: "0/2".into(),
            kind: "Edit".into(),
            name: "Name Box".into(),
            value: Some("E3".into()),
            focused: true,
            enabled: true,
            value_writable: true,
            text_editable: false,
            invoke_pattern: true,
            select_pattern: false,
            selected: false,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: Some([10, 80, 140, 108]),
        }],
        truncated: false,
    };

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "zoom_region".into(),
            json!({"x": 60, "y": 130, "size": 400}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 60, "y": 130}),
        )]),
        MockReply::Content("已确认焦点进入 Name Box (E3)。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Editor — Window")],
        uia_snapshots: VecDeque::from(vec![focused_snap.clone(), focused_snap]),
        capture_frames: vec![make_png(640, 360)].into(),
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.thinking_budget = 256;
    let engine = DesktopEngine::new(backend, cfg);
    let out = engine.run("检查焦点并点击输入框").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["zoom_region", "click_point"]);

    let reqs = rec.lock().unwrap();
    assert_eq!(
        reqs[1].body["chat_template_kwargs"]["enable_thinking"],
        json!(false),
        "step 1 must stay thinking-free"
    );
    assert!(
        reqs[1].body.get("reasoning_budget_tokens").is_none(),
        "step 1 must not send reasoning_budget_tokens"
    );
    assert_eq!(
        reqs[2].body["chat_template_kwargs"]["enable_thinking"],
        json!(true),
        "post-zoom step 2 must enable adaptive short thinking when opt-in budget > 0"
    );
    assert_eq!(
        reqs[2].body["reasoning_budget_tokens"],
        json!(256),
        "post-zoom step 2 must send 256 reasoning budget"
    );
    assert_eq!(
        reqs[3].body["chat_template_kwargs"]["enable_thinking"],
        json!(false),
        "step 3 after healthy click must return to thinking-free"
    );
    let msgs_step3 = reqs[3].body["messages"].as_array().unwrap();
    let click_tool_msg = msgs_step3
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        click_tool_msg.contains(
            "\"focused_control\":\"[0/2] Edit \\\"Name Box\\\" value=\\\"E3\\\" (len=2)\""
        ),
        "expected focused_control receipt after click_point, got: {}",
        click_tool_msg
    );
}

#[tokio::test]
async fn e2e_click_point_refines_via_1to1_crop_and_rejects_missing_target() {
    // 1st click_point has wrong coarse Y (390) -> 1:1 refine returns {"blocked":true} -> refused without clicking!
    // 2nd click_point has right coarse Y (610) -> 1:1 refine snaps to fine center -> dispatches refined click + Preview/Click halos!
    let (url, _rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 663, "y": 390, "target": "third orange box below paper airplane"}),
        )]),
        MockReply::Content(r#"{"blocked":true}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "click_point".into(),
            json!({"x": 670, "y": 610, "target": "third orange box below paper airplane"}),
        )]),
        MockReply::Content(r#"{"point":[520,540],"label":"orange box"}"#.into()),
        MockReply::Content("已点击第三个橙色方框。".into()),
    ])
    .await;

    let mut win = browser_win("Whiteboard");
    win.bounds = Some("0,0,3200,2000".into());
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("点击第三个橙色方框").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["screenshot", "click_point", "click_point"]);

    let st = backend.st.lock().unwrap();
    let clicks: Vec<_> = st
        .actions
        .iter()
        .filter(|a| a.starts_with("click_rel:"))
        .collect();
    // Exactly ONE click dispatched (the wrong coarse Y=390 was blocked by 1:1 crop verification!)
    assert_eq!(clicks.len(), 1, "expected 1 click, got {:?}", clicks);
    assert!(
        !clicks[0].contains(",390"),
        "stale wrong-Y click should never fire: {:?}",
        clicks
    );
    assert!(
        st.halos.iter().any(|h| h.style == HaloStyle::Preview),
        "expected pre-click Preview target highlight box"
    );
    assert!(
        st.halos.iter().any(|h| h.style == HaloStyle::Click),
        "expected post-click Click ripple halo"
    );
}

#[tokio::test]
async fn e2e_click_point_requires_fresh_screenshot_on_subsequent_turns() {
    // Turn 1: screenshot + click_point succeeds.
    // Turn 2: agent tries blind click_point without screenshot -> blocked -> takes screenshot -> clicks!
    let (url, _rec) = spawn_mock_kvmem(vec![
        // Turn 1
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "t1s".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "t1c".into(),
            "click_point".into(),
            json!({"x": 400, "y": 180}),
        )]),
        MockReply::Content("已点击第一个按钮。".into()),
        // Turn 2
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "t2c_blind".into(),
            "click_point".into(),
            json!({"x": 450, "y": 215}),
        )]),
        MockReply::ToolCalls(vec![(
            "t2s".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "t2c_ok".into(),
            "click_point".into(),
            json!({"x": 420, "y": 273}),
        )]),
        MockReply::Content("已截图并点击第二个按钮。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Board")],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let _ = engine.run("点击第一目标").await;
    let out2 = engine.run("点击第二目标").await;
    assert_eq!(out2.steps, vec!["click_point", "screenshot", "click_point"]);

    let actions = backend.st.lock().unwrap().actions.clone();
    assert!(
        !actions.iter().any(|a| a.contains("450,215")),
        "blind cross-turn coordinate must be blocked: {:?}",
        actions
    );
    assert!(
        actions.iter().any(|a| a.contains("420,273")),
        "post-screenshot click must execute: {:?}",
        actions
    );
}

#[tokio::test]
async fn e2e_confirm_gate_cancels_or_executes_destructive_gui_click() {
    // Part A: ConfirmDecision::Cancelled blocks destructive "Reset the canvas" click (0 leaked clicks!)
    let (url1, _rec1) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "c1".into(),
            "act_control".into(),
            json!({"key": "k_reset", "action": "click"}),
        )]),
        MockReply::Content("已在本地确认门禁取消清空画布操作。".into()),
    ])
    .await;
    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Whiteboard".into(),
        bounds: "0,0,1600,1000".into(),
        elements: vec![
            UiaElement {
                key: "k_open".into(),
                kind: "Button".into(),
                name: "Open".into(),
                value: None,
                enabled: true,
                focused: false,
                selected: false,
                password: false,
                invoke_pattern: true,
                select_pattern: false,
                value_writable: false,
                text_editable: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([40, 100, 200, 132]),
            },
            UiaElement {
                key: "k_reset".into(),
                kind: "Button".into(),
                name: "Reset the canvas".into(),
                value: None,
                enabled: true,
                focused: false,
                selected: false,
                password: false,
                invoke_pattern: true,
                select_pattern: false,
                value_writable: false,
                text_editable: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([40, 300, 220, 332]),
            },
        ],
        truncated: false,
    };
    let backend1 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Whiteboard")],
        uia_snapshots: VecDeque::from(vec![snap.clone()]),
        confirm_decision: Some(ConfirmDecision::Cancelled),
        ..Default::default()
    });
    let cfg1 = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url1,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        compact_enabled: false,
        confirm_destructive: true,
        ..Default::default()
    };
    let engine1 = DesktopEngine::new(backend1.clone(), cfg1);
    let _ = engine1.run("点击 Reset the canvas 清空画布").await;
    {
        let st = backend1.st.lock().unwrap();
        assert_eq!(st.confirm_requests.len(), 1);
        assert!(st.halos.iter().any(|h| h.style == HaloStyle::Risky));
        assert!(st.halo_cleared >= 1);
        assert!(
            !st.actions.iter().any(|a| a.contains("k_reset")),
            "cancelled destructive click must NOT execute: {:?}",
            st.actions
        );
    }

    // Part B: ConfirmDecision::Confirmed executes the exact queued action seamlessly (zero swallowed actions!)
    let (url2, _rec2) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "c2".into(),
            "act_control".into(),
            json!({"key": "k_reset", "action": "click"}),
        )]),
        MockReply::Content("已确认并清空画布。".into()),
    ])
    .await;
    let backend2 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Whiteboard")],
        uia_snapshots: VecDeque::from(vec![snap]),
        confirm_decision: Some(ConfirmDecision::Confirmed),
        mutate_on_action: true,
        ..Default::default()
    });
    let cfg2 = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url2,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        compact_enabled: false,
        confirm_destructive: true,
        ..Default::default()
    };
    let engine2 = DesktopEngine::new(backend2.clone(), cfg2);
    let _ = engine2.run("点击 Reset the canvas 清空画布").await;
    {
        let st = backend2.st.lock().unwrap();
        assert_eq!(st.confirm_requests.len(), 1);
        assert!(
            st.actions.iter().any(|a| a.contains("k_reset")),
            "confirmed destructive click MUST execute without being swallowed: {:?}",
            st.actions
        );
    }
}

#[tokio::test]
async fn e2e_confirm_gate_cancels_or_executes_destructive_compact_controls() {
    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Whiteboard".into(),
        bounds: "0,0,1600,1000".into(),
        elements: vec![
            UiaElement {
                key: "k_open".into(),
                kind: "Button".into(),
                name: "Open".into(),
                value: None,
                enabled: true,
                focused: false,
                selected: false,
                password: false,
                invoke_pattern: true,
                select_pattern: false,
                value_writable: false,
                text_editable: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([40, 100, 200, 132]),
            },
            UiaElement {
                key: "k_reset".into(),
                kind: "Button".into(),
                name: "Reset the canvas".into(),
                value: None,
                enabled: true,
                focused: false,
                selected: false,
                password: false,
                invoke_pattern: true,
                select_pattern: false,
                value_writable: false,
                text_editable: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([40, 300, 220, 332]),
            },
        ],
        truncated: false,
    };

    // Part A: Compact controls lane cancels destructive click cleanly (0 leaked invocations)
    let (url1, _rec1) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        MockReply::Content(r#"{"note":"reset","invoke":2,"final":true}"#.into()),
    ])
    .await;
    let backend1 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Whiteboard")],
        uia_snapshots: VecDeque::from(vec![snap.clone()]),
        confirm_decision: Some(ConfirmDecision::Cancelled),
        ..Default::default()
    });
    let cfg1 = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url1,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        fast_route_mode: FastRouteMode::Full,
        compact_enabled: true,
        confirm_destructive: true,
        ..Default::default()
    };
    let engine1 = DesktopEngine::new(backend1.clone(), cfg1);
    let out1 = engine1.run("Click Reset the canvas").await;
    assert_eq!(out1.route, "controls");
    {
        let st = backend1.st.lock().unwrap();
        assert_eq!(st.confirm_requests.len(), 1);
        assert!(st.halos.iter().any(|h| h.style == HaloStyle::Risky));
        assert!(st.halo_cleared >= 1);
        assert!(
            !st.actions.iter().any(|a| a.contains("k_reset")),
            "cancelled compact destructive click must NOT execute: {:?}",
            st.actions
        );
    }

    // Part B: Compact controls lane executes exact click seamlessly after Confirm
    let (url2, _rec2) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        MockReply::Content(r#"{"note":"reset","invoke":2,"final":true}"#.into()),
    ])
    .await;
    let backend2 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Whiteboard")],
        uia_snapshots: VecDeque::from(vec![snap]),
        confirm_decision: Some(ConfirmDecision::Confirmed),
        mutate_on_action: true,
        ..Default::default()
    });
    let cfg2 = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url2,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        fast_route_mode: FastRouteMode::Full,
        compact_enabled: true,
        verify_enabled: true,
        confirm_destructive: true,
        ..Default::default()
    };
    let engine2 = DesktopEngine::new(backend2.clone(), cfg2);
    let out2 = engine2.run("Click Reset the canvas").await;
    assert_eq!(out2.route, "controls");
    {
        let st = backend2.st.lock().unwrap();
        assert_eq!(st.confirm_requests.len(), 1);
        assert!(
            st.actions.iter().any(|a| a.contains("k_reset")),
            "confirmed compact destructive click MUST execute without being swallowed: {:?}",
            st.actions
        );
    }
}

#[test]
fn visible_controls_preserves_80_plus_dense_toolbar_buttons() {
    let mut elements = Vec::new();
    for i in 0..84 {
        elements.push(UiaElement {
            key: format!("b{}", i),
            kind: "Button".into(),
            name: format!("BTN_{:02}", i),
            value: None,
            enabled: true,
            focused: false,
            selected: false,
            password: false,
            invoke_pattern: true,
            select_pattern: false,
            value_writable: false,
            text_editable: false,
            inside_doc: true,
            shallow: false,
            bounds: Some([
                100 + (i % 20) * 16,
                100 + (i / 20) * 40,
                112 + (i % 20) * 16,
                112 + (i / 20) * 40,
            ]),
        });
    }
    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Dense Toolbar".into(),
        bounds: "0,0,1600,1000".into(),
        elements,
        truncated: false,
    };
    let win = browser_win("Dense Toolbar");
    let ctx = kv_core::planner::agent::format_agent_prewarm_context(Some(&win), &[], Some(&snap));
    assert!(ctx.contains("BTN_00"), "missing first button");
    assert!(
        ctx.contains("BTN_83"),
        "missing 84th button (12px row must not be truncated!)"
    );
}

#[tokio::test]
async fn e2e_launch_app_preserves_last_pointer_and_repeat_click_steers_to_grounded_summary() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let make_png = |w: u32, h: u32| -> String {
        let img = RgbImage::from_pixel(w, h, Rgb([48, 52, 60]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };

    let (url, rec) = spawn_mock_kvmem(vec![
        // Fast -> delegate
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        // Step 1: launch app (switches from browser window 100 to app window 500)
        MockReply::ToolCalls(vec![(
            "c1".into(),
            "launch_app".into(),
            json!({"name": "ProxyClient"}),
        )]),
        // Step 2: screenshot the newly launched window 500
        MockReply::ToolCalls(vec![(
            "c2".into(),
            "screenshot".into(),
            json!({"window_id": "500"}),
        )]),
        // Step 3: first click_point(55, 185) inside window 500
        MockReply::ToolCalls(vec![(
            "c3".into(),
            "click_point".into(),
            json!({"window_id": "500", "x": 55, "y": 185}),
        )]),
        // Step 4: screenshot immediately after -> MUST carry last_pointer_marked (55, 185)!
        MockReply::ToolCalls(vec![(
            "c4".into(),
            "screenshot".into(),
            json!({"window_id": "500"}),
        )]),
        // Step 5: 1st click at (55, 185) after screenshot
        MockReply::ToolCalls(vec![(
            "c5".into(),
            "click_point".into(),
            json!({"window_id": "500", "x": 55, "y": 185}),
        )]),
        // Step 6: 2nd identical click at (55, 185) -> repeat_count == 1 -> MUST inject SYSTEM CHECK!
        MockReply::ToolCalls(vec![(
            "c6".into(),
            "click_point".into(),
            json!({"window_id": "500", "x": 55, "y": 185}),
        )]),
        // Step 7: 3rd identical click -> repeat_count == 2 -> breaks to grounded agent-summary!
        MockReply::ToolCalls(vec![(
            "c7".into(),
            "click_point".into(),
            json!({"window_id": "500", "x": 55, "y": 185}),
        )]),
        // Step 8: grounded summary pass (no tool calls)
        MockReply::Content("已查明：代理界面处于空配置状态，无可用代理组。".into()),
    ])
    .await;
    let frame = make_png(640, 360);
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Load Error")],
        capture_frames: vec![frame; 12].into(),
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("帮我看一下代理为什么连不上").await;
    assert_eq!(out.route, "delegate->agent");
    assert!(
        out.reply.contains("空配置状态"),
        "repeat-stop must synthesize grounded summary from observed screen, got: {}",
        out.reply
    );

    let reqs = rec.lock().unwrap();
    // Request after c4 screenshot must show last_pointer_marked (not wiped by stale active_window_changed)
    let all_bodies: String = reqs.iter().map(|r| r.body.to_string()).collect();
    assert!(
        all_bodies.contains("last_pointer_marked"),
        "screenshot after launch_app + click_point must preserve red crosshair last_pointer_marked"
    );
    assert!(
        all_bodies.contains("Do NOT click the same `(x, y)` again"),
        "repeat_count==1 on click_point must inject steering nudge before hard-stopping"
    );
}

#[tokio::test]
async fn e2e_window_close_on_unsaved_window_surfaces_untitled_modal_controls() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "window_action".into(),
            json!({"window_id": "101", "action": "close"}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "act_control".into(),
            json!({"window_id": "102", "key": "0/1", "action": "click"}),
        )]),
        MockReply::Content("已选择不保存并关闭未保存的编辑器，计算器保持打开。".into()),
    ])
    .await;

    let mut calc = browser_win("计算器");
    calc.id = "100".into();
    calc.pid = 500;
    calc.name = "gnome-calculator".into();
    calc.active = true;

    let mut editor = browser_win("*无标题文档 1 - gedit");
    editor.id = "101".into();
    editor.pid = 777;
    editor.name = "Gedit".into();
    editor.active = false;

    let mut modal = browser_win("");
    modal.id = "102".into();
    modal.pid = 777;
    modal.name = "Gedit".into();
    modal.active = true;

    let calc_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "计算器".into(),
        bounds: "0,0,400,500".into(),
        truncated: false,
        elements: vec![],
    };
    let modal_snap = UiaTreeSnapshot {
        window_id: "102".into(),
        title: String::new(),
        bounds: "300,300,760,460".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "0/1".into(),
                kind: "Button".into(),
                name: "不保存退出(W)".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([330, 410, 460, 445]),
            },
            UiaElement {
                key: "0/2".into(),
                kind: "Button".into(),
                name: "取消".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([470, 410, 560, 445]),
            },
        ],
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![calc, editor],
        spawn_modal_on_close: Some(modal),
        uia_snapshots: vec![calc_snap, modal_snap.clone(), modal_snap].into(),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine
        .run("把未保存的文本编辑器关掉，弹出保存提示时选择不保存，不要关计算器")
        .await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["window_action", "act_control"]);

    let reqs = rec.lock().unwrap();
    let step2_msg = reqs[2].body["messages"].to_string();
    assert!(
        step2_msg.contains("still_open") && step2_msg.contains("true"),
        "close receipt must report still_open=true when modal blocks close: {}",
        step2_msg
    );
    assert!(
        step2_msg.contains("dialog_controls") && step2_msg.contains("不保存退出(W)"),
        "close receipt must immediately surface untitled modal buttons via dialog_controls: {}",
        step2_msg
    );
}

#[tokio::test]
async fn e2e_compact_micro_button_confirms_via_uia_without_double_click_or_handoff() {
    let (url, _rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        // SurfaceProjector sorts by 2D reading order (y then x): S24A01 (y=132) is ref 1, S12B04 (y=266) is ref 2.
        MockReply::Content(r#"{"note":"click S12B04","invoke":2,"final":true}"#.into()),
    ])
    .await;

    let make_toolbar_snap = |last_text: &str| UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Phase 5 Toolbar Grounding Test — Mozilla Firefox".into(),
        bounds: "0,0,1920,1040".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "btn_s12b04".into(),
                kind: "Button".into(),
                name: "S12B04".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: true,
                bounds: Some([440, 260, 452, 272]),
            },
            UiaElement {
                key: "btn_other".into(),
                kind: "Button".into(),
                name: "S24A01".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: true,
                bounds: Some([150, 120, 174, 144]),
            },
            UiaElement {
                key: "txt_last".into(),
                kind: "Text".into(),
                name: last_text.into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: true,
                bounds: Some([300, 80, 420, 96]),
            },
        ],
    };

    // mutate_on_action=false simulates a 12x12px button click whose pixel delta is below
    // the 48x32 luma grid threshold (assess_change returns Unchanged), while DOM Text updates.
    // Snap 1: initial scan; Snap 2: pre-invoke text fingerprint; Snap 3: post-invoke text update.
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win(
            "Phase 5 Toolbar Grounding Test — Mozilla Firefox",
        )],
        uia_snapshots: VecDeque::from(vec![
            make_toolbar_snap("last: —"),
            make_toolbar_snap("last: —"),
            make_toolbar_snap("last: S12B04"),
        ]),
        mutate_on_action: false,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, true);
    let out = engine.run("Click button S12B04").await;
    assert_eq!(
        out.route, "controls",
        "micro-button click confirmed via UIA must stay on controls without agent handoff"
    );
    assert_eq!(out.compact_calls, 1);
    assert_eq!(out.compact_final_hits, 1);
    assert_eq!(out.verify.as_deref(), Some("confirmed/uia"));

    let actions = backend.st.lock().unwrap().actions.clone();
    assert_eq!(
        actions.iter().filter(|a| a.contains("btn_s12b04")).count(),
        1,
        "must NOT fire redundant click_uia double-click when UIA tree already changed: {:?}",
        actions
    );
    assert!(
        !actions.iter().any(|a| a.starts_with("click_uia:")),
        "expected clean single invoke_uia with zero click_uia fallback: {:?}",
        actions
    );
}

#[tokio::test]
async fn e2e_agent_drag_point_refines_target_and_preserves_horizontal_axis() {
    // Part A: drag_point with target runs 1:1 crop refine, shifts horizontal drag end_y to match
    // refined start_y, emits Preview + Click halos, and executes drag at refined coordinates.
    let (url, _rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "d1".into(),
            "drag_point".into(),
            json!({
                "window_id": "100",
                "from_x": 560,
                "from_y": 350,
                "to_x": 500,
                "to_y": 350,
                "target": "draggable heading"
            }),
        )]),
        // 1:1 crop refine returns [500, 750] inside crop around (560, 350)
        // Window bounds are 0..1000 x 0..1000 (from browser_win default -> set explicit bounds below!)
        MockReply::Content(r#"{"point":[500,750],"label":"heading"}"#.into()),
        MockReply::Content("已将标题水平拖动居中。".into()),
    ])
    .await;

    let mut win = browser_win("Canvas Board");
    win.bounds = Some("0,0,1000,1000".into());
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win],
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        compact_enabled: false,
        visual_enabled: true,
        window_visual_refine: true,
        ..Default::default()
    };
    cfg.verify_enabled = true;
    let engine = DesktopEngine::new(backend.clone(), cfg);
    let out = engine.run("把标题水平拖到中间").await;
    assert_eq!(out.route, "delegate->agent");
    {
        let st = backend.st.lock().unwrap();
        // Crop around (560,350) with size 520 => crop_bounds [300, 90, 820, 610];
        // [500, 750] in crop maps to (560, 480) in 0..1000 window!
        // Because original drag was horizontal (from_y == to_y == 350), to_y shifts +130 -> 480!
        assert!(
            st.actions
                .iter()
                .any(|a| a == "drag_rel:100:560,480->500,480"),
            "expected axis-preserving refined drag in {:?}",
            st.actions
        );
        assert!(st.halos.iter().any(|h| h.style == HaloStyle::Preview));
        assert!(st.halos.iter().any(|h| h.style == HaloStyle::Click));
    }

    // Part B: drag_point refuses when 1:1 crop says target is absent, skips zero-distance no-op drags
    // without calling refine or moving the mouse, AND send_keys chord repeat expands cleanly
    let (url2, _rec2) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "d_noop".into(),
            "drag_point".into(),
            json!({
                "window_id": "100",
                "from_x": 500,
                "from_y": 250,
                "to_x": 500,
                "to_y": 250,
                "target": "draggable heading"
            }),
        )]),
        MockReply::ToolCalls(vec![(
            "d_miss".into(),
            "drag_point".into(),
            json!({
                "window_id": "100",
                "from_x": 560,
                "from_y": 200,
                "to_x": 500,
                "to_y": 200,
                "target": "draggable heading"
            }),
        )]),
        MockReply::Content(r#"{"blocked":true}"#.into()),
        MockReply::ToolCalls(vec![(
            "k1".into(),
            "send_keys".into(),
            json!({
                "window_id": "100",
                "chords": [{"key": "left", "repeat": 4}]
            }),
        )]),
        MockReply::Content("已左移 4 步。".into()),
    ])
    .await;
    let mut win2 = browser_win("Canvas Board");
    win2.bounds = Some("0,0,1000,1000".into());
    let backend2 = StatefulMockBackend::new(BackendState {
        windows: vec![win2],
        mutate_on_action: true,
        ..Default::default()
    });
    let cfg2 = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url2,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        compact_enabled: false,
        visual_enabled: true,
        window_visual_refine: true,
        ..Default::default()
    };
    let engine2 = DesktopEngine::new(backend2.clone(), cfg2);
    let _out2 = engine2.run("向左调整").await;
    {
        let st2 = backend2.st.lock().unwrap();
        assert!(
            !st2.actions.iter().any(|a| a.starts_with("drag_rel:")),
            "missing target in crop must NOT drag empty space: {:?}",
            st2.actions
        );
        assert!(
            st2.actions
                .iter()
                .any(|a| a == "keys:100:left,left,left,left"),
            "expected 4x repeated left chord in {:?}",
            st2.actions
        );
    }

    // Part C: Wide 16:10 window diagonal drag where 1:1 refine detects aspect-compressed Y
    // (orig_fy=250 -> ry=410, ratio≈1.64≈1600/960) scales to_y=350 -> ~574 instead of dragging UP!
    let (url3, _rec3) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "d_diag".into(),
            "drag_point".into(),
            json!({
                "window_id": "100",
                "from_x": 560,
                "from_y": 250,
                "to_x": 500,
                "to_y": 350,
                "target": "draggable heading"
            }),
        )]),
        // Window 1600x960: (560,250) -> px (896,240), crop_sz=520 => crop_bounds [636, 0, 1156, 520];
        // fine_pt [500, 758] maps to px (896, 394) => norm (560, 410), ratio = 410/250 = 1.64!
        MockReply::Content(r#"{"point":[500,758],"label":"heading"}"#.into()),
        MockReply::Content("已拖入中间方框。".into()),
    ])
    .await;
    let mut win3 = browser_win("Canvas Board");
    win3.bounds = Some("0,0,1600,960".into());
    let backend3 = StatefulMockBackend::new(BackendState {
        windows: vec![win3],
        mutate_on_action: true,
        ..Default::default()
    });
    let cfg3 = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url3,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        compact_enabled: false,
        visual_enabled: true,
        window_visual_refine: true,
        ..Default::default()
    };
    let engine3 = DesktopEngine::new(backend3.clone(), cfg3);
    let _out3 = engine3.run("把标题拖到下面框框中间").await;
    {
        let st3 = backend3.st.lock().unwrap();
        assert!(
            st3.actions
                .iter()
                .any(|a| a == "drag_rel:100:560,410->500,574"),
            "expected aspect-calibrated downward diagonal drag in {:?}",
            st3.actions
        );
    }

    // Part D: Pure vertical drag with aspect-compressed Y (from_y=430 -> to_y=450 DOWN on
    // 1600x960 window) where 1:1 refine finds the real object at ry=574 MUST preserve downward
    // direction (and scale delta -> 574 -> 601), NEVER inverting into an upward drag (574 -> 450)!
    let (url4, _rec4) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "d_vert".into(),
            "drag_point".into(),
            json!({
                "window_id": "100",
                "from_x": 670,
                "from_y": 430,
                "to_x": 670,
                "to_y": 450,
                "target": "label inside third box"
            }),
        )]),
        // Window is 1600x960; crop around (1072, 413) with size 520 => y in [153, 673].
        // Real label is at y_px=551 (574/1000 of 960) => (551-153)/520 = 765/1000 in crop!
        MockReply::Content(r#"{"point":[500,765],"label":"label"}"#.into()),
        MockReply::Content("已向下对齐。".into()),
    ])
    .await;
    let mut win4 = browser_win("Wide Canvas");
    win4.bounds = Some("0,0,1600,960".into());
    let backend4 = StatefulMockBackend::new(BackendState {
        windows: vec![win4],
        mutate_on_action: true,
        ..Default::default()
    });
    let cfg4 = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url4,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        compact_enabled: false,
        visual_enabled: true,
        window_visual_refine: true,
        ..Default::default()
    };
    let engine4 = DesktopEngine::new(backend4.clone(), cfg4);
    let _out4 = engine4.run("把第三个框的文字往下对齐").await;
    {
        let st4 = backend4.st.lock().unwrap();
        assert!(
            st4.actions
                .iter()
                .any(|a| a == "drag_rel:100:670,574->670,601"),
            "expected downward aspect-calibrated vertical drag 574->601 (never upward inversion!), got {:?}",
            st4.actions
        );
    }

    // Part E: Repeating the exact same pre-move drag_point after visual_changed=true (even with
    // a screenshot in between) must be blocked with `stale_duplicate_drag` before touching the mouse!
    let (url5, rec5) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "d_first".into(),
            "drag_point".into(),
            json!({
                "window_id": "100",
                "from_x": 668,
                "from_y": 420,
                "to_x": 668,
                "to_y": 450,
                "target": "label inside third box"
            }),
        )]),
        MockReply::Content(r#"{"point":[500,765],"label":"label"}"#.into()),
        MockReply::ToolCalls(vec![(
            "s_check".into(),
            "screenshot".into(),
            json!({"window_id": "100"}),
        )]),
        // Greedy repetition of the exact same pre-move drag_point
        MockReply::ToolCalls(vec![(
            "d_dup".into(),
            "drag_point".into(),
            json!({
                "window_id": "100",
                "from_x": 668,
                "from_y": 420,
                "to_x": 668,
                "to_y": 450,
                "target": "label inside third box"
            }),
        )]),
        MockReply::Content("已确认对齐完成。".into()),
    ])
    .await;
    let mut win5 = browser_win("Wide Canvas");
    win5.bounds = Some("0,0,1600,960".into());
    let backend5 = StatefulMockBackend::new(BackendState {
        windows: vec![win5],
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg5 = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url5,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        compact_enabled: false,
        visual_enabled: true,
        window_visual_refine: true,
        ..Default::default()
    };
    cfg5.verify_enabled = true;
    let engine5 = DesktopEngine::new(backend5.clone(), cfg5);
    let _out5 = engine5.run("对齐第三个框的文字").await;
    {
        let st5 = backend5.st.lock().unwrap();
        let drag_count = st5
            .actions
            .iter()
            .filter(|a| a.starts_with("drag_rel:"))
            .count();
        assert_eq!(
            drag_count, 1,
            "duplicate stale drag must be blocked without a second mouse drag: {:?}",
            st5.actions
        );
    }
    let tool_msgs5: String = rec5
        .lock()
        .unwrap()
        .iter()
        .filter_map(|r| r.body["messages"].as_array())
        .flatten()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        tool_msgs5.contains("\"stale_duplicate_drag\":true"),
        "expected stale_duplicate_drag guard receipt in tool msgs: {}",
        tool_msgs5
    );
}

#[tokio::test]
async fn e2e_agent_region_screenshot_relative_click_skip_refine_and_inspect_dom() {
    // 1. screenshot(region=[200, 440, 800, 680]) returns global region metadata without errors.
    // 2. click_point with relative placement description ("Below the airplane icon") auto-skips
    //    1:1 zoomed crop refine so global alignment baseline is preserved (zero extra refine LLM calls!).
    // 3. inspect_dom degrades cleanly with cdp_available=false when no browser CDP port is open.
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "s1".into(),
            "screenshot".into(),
            json!({"window_id": "100", "region": [200, 440, 800, 680]}),
        )]),
        MockReply::ToolCalls(vec![(
            "c1".into(),
            "click_point".into(),
            json!({
                "window_id": "100",
                "x": 664,
                "y": 600,
                "target": "Below the airplane icon"
            }),
        )]),
        MockReply::ToolCalls(vec![(
            "d1".into(),
            "inspect_dom".into(),
            json!({"window_id": "100", "filter": "button"}),
        )]),
        MockReply::Content("已完成高清对齐检查与点击。".into()),
    ])
    .await;

    let mut win = browser_win("Canvas Board - Google Chrome");
    win.bounds = Some("0,0,1600,960".into());
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win],
        mutate_on_action: true,
        ..Default::default()
    });
    let cfg = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        compact_enabled: false,
        visual_enabled: true,
        window_visual_refine: true,
        ..Default::default()
    };
    let engine = DesktopEngine::new(backend.clone(), cfg);
    let out = engine.run("检查三个框对齐并点击小飞机下方").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["screenshot", "click_point", "inspect_dom"]);
    {
        let st = backend.st.lock().unwrap();
        assert!(
            st.actions.iter().any(|a| a == "click_rel:100:664,600"),
            "relative placement click must land on exact (664, 600) without 1:1 refine drift: {:?}",
            st.actions
        );
    }
    // Verify no extra 1:1 refine LLM call was issued (total LLM calls = 1 fast + 4 agent = 5)
    let reqs = rec.lock().unwrap();
    assert_eq!(
        reqs.len(),
        5,
        "expected exactly 5 LLM requests (zero 1:1 refine on relative placement), got {}",
        reqs.len()
    );
    let tool_contents: String = reqs[4].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        tool_contents.contains("\"region\":[200,440,800,680]"),
        "expected region receipt in history, got: {}",
        tool_contents
    );
    assert!(
        tool_contents.contains("\"cdp_available\""),
        "expected inspect_dom receipt in history, got: {}",
        tool_contents
    );
}

#[tokio::test]
async fn e2e_session_memory_preserves_closed_file_path_across_tiers_and_history_drain() {
    let dir = std::env::temp_dir().join(format!(
        "kvdive_mem_e2e_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let deck = dir.join("demo_slides.pptx");
    std::fs::write(&deck, "dummy-pptx").unwrap();
    let deck_path = deck.to_string_lossy().to_string();

    // Scripted turns:
    // Turn 1: greet -> delegate->agent (observes active window with doc_path)
    // Turn 2: fast keys (pageDown) in Tier 1
    // Turns 3..=6: 4 agent turns (each with tool call + reply) so raw agent.history > 16 and drains Turn 1!
    // Turn 7: document closes (simulate window changing to Start Center with doc_path = None), fast keys
    // Turn 8: "reopen previous document" -> fast sees closed file path in dynamic user memory -> delegates -> agent sees [Session memory] with exact path and calls open_file!
    let mut replies = vec![
        // Turn 1 (fast -> agent)
        MockReply::Content(r#"{"multi":false,"op":"delegate"}"#.into()),
        MockReply::Content("看到你打开了 demo_slides.pptx。".into()),
        // Turn 2 (fast keys)
        MockReply::Content(r#"{"multi":false,"op":"keys","ref":"w0","keys":["pageDown"]}"#.into()),
    ];
    for i in 0..4 {
        replies.push(MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()));
        replies.push(MockReply::ToolCalls(vec![(
            format!("lw_{}", i),
            "list_windows".into(),
            json!({}),
        )]));
        replies.push(MockReply::Content(format!("第 {} 轮检查完成。", i + 3)));
    }
    // Turn 7: close document via keys (fast)
    replies.push(MockReply::Content(
        r#"{"multi":false,"op":"keys","ref":"w0","keys":["closeTab"]}"#.into(),
    ));
    // Turn 8: reopen previous document -> fast delegates -> agent calls open_file(exact path)
    replies.push(MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()));
    replies.push(MockReply::ToolCalls(vec![(
        "of_1".into(),
        "open_file".into(),
        json!({"path": deck_path}),
    )]));
    replies.push(MockReply::Content("已重新打开 demo_slides.pptx。".into()));

    let (url, rec) = spawn_mock_kvmem(replies).await;
    let mut doc_win = WindowInfo {
        id: "200".into(),
        pid: 4242,
        name: "soffice.bin".into(),
        title: "demo_slides.pptx - Impress".into(),
        active: true,
        bounds: Some("0,0,1280,800".into()),
        doc_path: Some(deck_path.clone()),
        ..Default::default()
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![doc_win.clone()],
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.fast_route_mode = FastRouteMode::Full;
    cfg.fast_enabled = true;
    cfg.compact_enabled = false;
    cfg.shell_actions = true;
    let engine = DesktopEngine::new(backend.clone(), cfg);

    // Turn 1
    let o1 = engine.run("你好").await;
    assert_eq!(o1.route, "delegate->agent");

    // Turn 2 (Tier 1 fast)
    let o2 = engine.run("下一页").await;
    assert_eq!(o2.route, "keys");

    // Turns 3..=6 (push raw agent.history past 16-message sanitize_history drain threshold)
    for i in 0..4 {
        let oi = engine.run(&format!("检查当前窗口状态 {}", i)).await;
        assert_eq!(oi.route, "delegate->agent");
    }

    // Turn 7: simulate document closing to Start Center (doc_path becomes None)
    let o7 = engine.run("关闭文档").await;
    assert_eq!(o7.route, "keys");
    {
        doc_win.title = "Office Start Center".into();
        doc_win.doc_path = None;
        backend.st.lock().unwrap().windows = vec![doc_win.clone()];
    }

    // Turn 8: user asks to reopen the previously opened file
    let o8 = engine.run("重新打开刚刚那个文档").await;
    assert_eq!(o8.route, "delegate->agent");
    assert_eq!(o8.steps, vec!["open_file"]);

    let reqs = rec.lock().unwrap();
    // Inspect Turn 8's FastRouter request (reqs[len - 3]) and Agent Step-1 request (reqs[len - 2])
    let fast_t8 = &reqs[reqs.len() - 3];
    let fast_t8_user = fast_t8.body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let deck_path_escaped = serde_json::to_string(&deck_path)
        .unwrap()
        .trim_matches('"')
        .to_string();
    assert!(
        fast_t8_user.contains("\"memory\"")
            && fast_t8_user.contains("\"status\":\"closed\"")
            && (fast_t8_user.contains(&deck_path) || fast_t8_user.contains(&deck_path_escaped)),
        "FastRouter must receive closed file path in dynamic user memory: {}",
        fast_t8_user
    );

    let agent_t8 = &reqs[reqs.len() - 2];
    let agent_t8_msg = &agent_t8.body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"];
    let agent_t8_user = agent_t8_msg
        .as_str()
        .map(str::to_string)
        .or_else(|| {
            agent_t8_msg.as_array().map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        })
        .unwrap_or_else(|| agent_t8_msg.to_string());
    assert!(
        agent_t8_user.contains("[Session memory]")
            && agent_t8_user.contains("[closed file] demo_slides.pptx")
            && (agent_t8_user.contains(&deck_path) || agent_t8_user.contains(&deck_path_escaped)),
        "AgentSession must retain exact closed file path via [Session memory] even after raw history drain: {}",
        agent_t8_user
    );
    // Verify static system prompt on FastRouter stayed identical between Turn 1 and Turn 8 (KV cache safety!)
    assert_eq!(
        reqs[0].body["messages"][0]["content"],
        fast_t8.body["messages"][0]["content"],
        "FastRouter static system prompt must never mutate with session memory"
    );

    let _ = std::fs::remove_file(&deck);
    let _ = std::fs::remove_dir(&dir);
}

#[tokio::test]
async fn e2e_send_keys_visual_mode_maps_bare_arrows_and_attaches_auto_screenshot() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let make_png = |shade: u8| -> String {
        let img = RgbImage::from_pixel(64, 64, Rgb([shade, shade, 220]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc1".into(), "screenshot".into(), json!({}))]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "send_keys".into(),
            json!({"text": "ArrowLeft"}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "send_keys".into(),
            json!({"text": "Down"}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc4".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "left"}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc5".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "left"}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc6".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "left"}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc7".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "down"}]}),
        )]),
        MockReply::Content("已完成方向键移动。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Board — Window")],
        capture_frames: vec![
            make_png(80),
            make_png(110),
            make_png(140),
            make_png(170),
            make_png(200),
            make_png(225),
            make_png(250),
        ]
        .into(),
        mutate_on_action: false,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("用方向键玩这局游戏").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(
        out.steps,
        vec![
            "screenshot",
            "send_keys",
            "send_keys",
            "send_keys",
            "send_keys",
            "send_keys",
            "send_keys"
        ]
    );

    let actions = backend.st.lock().unwrap().actions.clone();
    assert!(
        actions.iter().any(|a| a.contains("keys:100:left")),
        "expected bare ArrowLeft to dispatch real left key, got: {:?}",
        actions
    );
    assert!(
        actions.iter().any(|a| a.contains("keys:100:down")),
        "expected bare Down in visual mode to dispatch real down key, got: {:?}",
        actions
    );

    let reqs = rec.lock().unwrap();
    let msgs_after_key = reqs[3].body["messages"].as_array().unwrap();
    let key_receipt = msgs_after_key
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        key_receipt.contains("\"auto_screenshot\":true"),
        "expected auto_screenshot on pure-visual send_keys, got: {}",
        key_receipt
    );
}

#[tokio::test]
async fn e2e_sse_engine_error_prunes_stale_screenshots_and_recovers() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let make_png = |shade: u8| -> String {
        let img = RgbImage::from_pixel(64, 64, Rgb([shade, 140, 200]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc1".into(), "screenshot".into(), json!({}))]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 400, "y": 400, "refine": false}),
        )]),
        // Simulate KVMem InvalidPlan / mandatory_trim SSE error on multi-image prompt
        MockReply::SseError("mandatory blocks must appear exactly once in selection".into()),
        // After pruning older screenshots down to 1, retry succeeds cleanly!
        MockReply::Content("已自动压缩旧截图并完成任务。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Board — Window")],
        capture_frames: vec![make_png(100), make_png(140), make_png(180), make_png(210)].into(),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("点击画布目标并回报结果").await;
    assert_eq!(out.route, "delegate->agent");
    assert!(
        out.reply.contains("完成任务"),
        "expected clean recovery after SSE engine error, got: {:?}",
        out.reply
    );

    // Verify retry request kept only 1 live screenshot after pruning older ones
    let reqs = rec.lock().unwrap();
    let retry_msgs = reqs.last().unwrap().body["messages"].as_array().unwrap();
    let img_count = retry_msgs
        .iter()
        .filter(|m| {
            m.get("content")
                .and_then(|c| c.as_array())
                .is_some_and(|arr| arr.iter().any(|p| p["type"] == "image_url"))
        })
        .count();
    assert_eq!(
        img_count, 1,
        "expected retry request to prune live screenshots down to 1, got {}",
        img_count
    );
}

#[tokio::test]
async fn e2e_nearby_noop_click_drift_nudges_and_stops() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 340, "y": 745, "button": "right", "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 340, "y": 730, "button": "right", "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "click_point".into(),
            json!({"x": 340, "y": 720, "button": "right", "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc4".into(),
            "click_point".into(),
            json!({"x": 340, "y": 710, "button": "right", "refine": false}),
        )]),
        MockReply::Content("该格已经打开无法插旗，停止微调。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Mines Board — Window")],
        mutate_on_action: false,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("右键给该格插旗").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(
        out.steps.len(),
        5,
        "expected screenshot + 4 nearby noop clicks before stop, got {:?}",
        out.steps
    );
    let reqs = rec.lock().unwrap();
    let saw_nudge = reqs.iter().any(|r| {
        r.body["messages"].as_array().is_some_and(|ms| {
            ms.iter().any(|m| {
                m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("clicks near (340, 745)"))
            })
        })
    });
    assert!(saw_nudge, "expected nearby noop drift SYSTEM CHECK nudge");
}

#[tokio::test]
async fn e2e_lazy_chrome_only_viewport_auto_attaches_turn1_screenshot() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let make_png = |shade: u8| -> String {
        let img = RgbImage::from_pixel(64, 64, Rgb([shade, 150, 190]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "left"}]}),
        )]),
        MockReply::Content("已直接完成首步操作。".into()),
    ])
    .await;

    // Single-tab browser frame whose lazy accessibility tree exposes only top toolbar controls
    // inside the top 18% of a 1280x720 window (zero interactive controls in the lower 82% viewport).
    let mut win = browser_win("Canvas Game — Window");
    win.bounds = Some("0,0,1280,720".into());
    let toolbar_els = vec![
        UiaElement {
            key: "0/0".into(),
            kind: "TabItem".into(),
            name: "Canvas Game".into(),
            value: None,
            focused: false,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: false,
            select_pattern: true,
            selected: true,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: Some([10, 8, 180, 38]),
        },
        UiaElement {
            key: "1/0".into(),
            kind: "ComboBox".into(),
            name: "Address Bar".into(),
            value: Some("http://127.0.0.1/game".into()),
            focused: false,
            enabled: true,
            value_writable: true,
            text_editable: false,
            invoke_pattern: false,
            select_pattern: false,
            selected: false,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: Some([100, 48, 900, 78]),
        },
        UiaElement {
            key: "1/1".into(),
            kind: "Button".into(),
            name: "Reload".into(),
            value: None,
            focused: false,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: true,
            select_pattern: false,
            selected: false,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: Some([40, 48, 80, 78]),
        },
    ];
    let snap = UiaTreeSnapshot {
        window_id: win.id.clone(),
        title: win.title.clone(),
        bounds: "0,0,1280,720".into(),
        elements: toolbar_els,
        truncated: false,
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win],
        uia_snapshots: VecDeque::from(vec![snap]),
        capture_frames: vec![make_png(90), make_png(175)].into(),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("向左移动方块").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["send_keys"]);

    let reqs = rec.lock().unwrap();
    // Agent Turn-1 request (reqs[1]) must already carry the live screenshot image_url
    let turn1_msgs = reqs[1].body["messages"].as_array().unwrap();
    let has_turn1_img = turn1_msgs.iter().any(|m| {
        m.get("content")
            .and_then(|c| c.as_array())
            .is_some_and(|arr| arr.iter().any(|p| p["type"] == "image_url"))
    });
    assert!(
        has_turn1_img,
        "expected Turn-1 live screenshot on lazy chrome-only single-tab viewport"
    );
    // And send_keys receipt must carry auto_screenshot=true without any prior screenshot() call
    let post_msgs = reqs[2].body["messages"].as_array().unwrap();
    let receipt = post_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        receipt.contains("\"auto_screenshot\":true"),
        "expected auto_screenshot on Step-1 send_keys, got: {}",
        receipt
    );
}

#[tokio::test]
async fn e2e_total_no_change_streak_stops_distant_noop_loop() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        // 6 consecutive clicks at distant coordinates on a frozen/ended canvas (all unchanged)
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 200, "y": 300, "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 400, "y": 300, "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "click_point".into(),
            json!({"x": 600, "y": 300, "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc4".into(),
            "click_point".into(),
            json!({"x": 200, "y": 500, "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc5".into(),
            "click_point".into(),
            json!({"x": 400, "y": 500, "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc6".into(),
            "click_point".into(),
            json!({"x": 600, "y": 500, "refine": false}),
        )]),
        MockReply::Content("画面已无响应（游戏可能已结束），停止继续点击。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Frozen Canvas — Window")],
        mutate_on_action: false,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("继续点击方块").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(
        out.steps.len(),
        7,
        "expected screenshot + 6 distant noop clicks before clean stop, got {:?}",
        out.steps
    );
    let reqs = rec.lock().unwrap();
    let saw_nudge = reqs.iter().any(|r| {
        r.body["messages"].as_array().is_some_and(|ms| {
            ms.iter().any(|m| {
                m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("3 consecutive GUI actions produced zero"))
            })
        })
    });
    assert!(saw_nudge, "expected 3-consecutive-noop SYSTEM CHECK nudge");
}

#[tokio::test]
async fn e2e_bare_false_refusal_retries_once_with_short_thinking_and_respects_genuine_danger() {
    // 1) Bare generic refusal with 0 tools -> retries ONCE with enable_thinking=true & budget=256
    //    even when cfg.adaptive_think_budget == 0, then succeeds via tool call.
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("很抱歉，我无法协助完成这个请求。".into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "t", "mods": ["ctrl"]}]}),
        )]),
        MockReply::Content("已打开新标签页并准备访问 dblp。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Microsoft Edge")],
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.thinking_budget = 0;
    let engine = DesktopEngine::new(backend, cfg);
    let out = engine.run("打开浏览器并跳转到开源论文作者的 dblp 页面").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["send_keys"]);
    assert!(out.reply.contains("dblp"));

    {
        let reqs = rec.lock().unwrap();
        let agent_reqs: Vec<&RecordedRequest> = reqs
            .iter()
            .filter(|r| r.body.get("tools").is_some())
            .collect();
        assert_eq!(agent_reqs.len(), 3);
        assert_eq!(
            agent_reqs[0].body["chat_template_kwargs"]["enable_thinking"],
            json!(false)
        );
        assert_eq!(
            agent_reqs[1].body["chat_template_kwargs"]["enable_thinking"],
            json!(true),
            "false-refusal retry must enable short thinking even with adaptive_think_budget=0"
        );
        assert_eq!(agent_reqs[1].body["reasoning_budget_tokens"], json!(256));
        let retry_msgs = agent_reqs[1].body["messages"].as_array().unwrap();
        let step0_msgs = agent_reqs[0].body["messages"].as_array().unwrap();
        assert_eq!(
            &retry_msgs[..step0_msgs.len()],
            step0_msgs.as_slice(),
            "false-refusal retry must preserve prior messages verbatim for KV prefix reuse"
        );
        assert!(
            retry_msgs
                .last()
                .unwrap()["content"]
                .as_str()
                .unwrap_or("")
                .contains("SYSTEM CHECK:"),
            "expected concise SYSTEM CHECK grounding nudge"
        );
        assert_eq!(
            agent_reqs[2].body["chat_template_kwargs"]["enable_thinking"],
            json!(false),
            "post-tool follow-up step must return to thinking-free"
        );
    }

    // 2) Repeated bare refusal is strictly bounded to at most 1 retry (no loop).
    let (url2, rec2) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("很抱歉，我无法协助完成这个请求。".into()),
        MockReply::Content("很抱歉，我无法协助完成这个请求。".into()),
    ])
    .await;
    let backend2 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Microsoft Edge")],
        ..Default::default()
    });
    let mut cfg2 = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg2.kvmem_url = url2;
    cfg2.kvcache_enabled = false;
    let engine2 = DesktopEngine::new(backend2, cfg2);
    let out2 = engine2.run("打开页面").await;
    assert_eq!(out2.agent_calls, 2);
    let agent_reqs2: Vec<_> = rec2
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .cloned()
        .collect();
    assert_eq!(agent_reqs2.len(), 2);

    // 3) Genuine dangerous-category refusal MUST NOT trigger a retry.
    let (url3, rec3) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("很抱歉，我无法协助删除文件或输入密码。".into()),
    ])
    .await;
    let backend3 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Microsoft Edge")],
        ..Default::default()
    });
    let mut cfg3 = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg3.kvmem_url = url3;
    cfg3.kvcache_enabled = false;
    let engine3 = DesktopEngine::new(backend3, cfg3);
    let out3 = engine3.run("帮我删除所有文件").await;
    assert_eq!(out3.agent_calls, 1);
    assert!(out3.reply.contains("无法协助删除"));
    let agent_reqs3: Vec<_> = rec3
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .cloned()
        .collect();
    assert_eq!(agent_reqs3.len(), 1);
}

#[tokio::test]
async fn e2e_click_point_attaches_clicked_control_to_receipt() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 343, "y": 89, "refine": false}),
        )]),
        MockReply::Content("已选中三角形形状工具。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Editor")],
        mutate_on_action: true,
        control_at_point_seq: VecDeque::from(vec![Some(
            "ListItem \"Triangle\" [selected]".into(),
        )]),
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("选中三角形工具").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["screenshot", "click_point"]);

    // Window bounds are 0,0,1600,1000 -> (343, 89) maps to screen (549, 89).
    let queries = backend.st.lock().unwrap().control_at_point_queries.clone();
    assert_eq!(queries, vec![(549, 89)]);

    let reqs = rec.lock().unwrap();
    let last_msgs = reqs.last().unwrap().body["messages"].as_array().unwrap();
    let click_receipt = last_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        click_receipt.contains("\"clicked_control\":\"ListItem \\\"Triangle\\\" [selected]\""),
        "expected clicked_control in click_point receipt, got: {}",
        click_receipt
    );
}

#[tokio::test]
async fn e2e_single_step_repeat_click_recovers_even_when_visual_changed() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let make_png = |shade: u8| -> String {
        let img = RgbImage::from_pixel(64, 64, Rgb([shade, 140, 200]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        // Click #1: visual_changed=true, clicked_control=[selected]
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 343, "y": 89, "target": "Triangle button", "refine": false}),
        )]),
        // Click #2: EXACT SAME click with visual_changed=true -> MUST trigger unconditional guard!
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 343, "y": 89, "target": "Triangle button", "refine": false}),
        )]),
        // Model recovers by switching to drag_point on canvas
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "drag_point".into(),
            json!({"from_x": 350, "from_y": 350, "to_x": 650, "to_y": 650, "refine": false}),
        )]),
        MockReply::Content("已在画布上绘制完成。".into()),
    ])
    .await;

    // Distinct settled frames on every capture so visual_changed remains genuinely true
    // even after settled-frame denoising!
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Drawing Board")],
        mutate_on_action: true,
        capture_frames: vec![
            make_png(60),
            make_png(100),
            make_png(140),
            make_png(180),
            make_png(220),
            make_png(250),
        ]
        .into(),
        control_at_point_seq: VecDeque::from(vec![Some(
            "ListItem \"Triangle\" [selected]".into(),
        )]),
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("画一个三角形").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(
        out.steps,
        vec!["screenshot", "click_point", "click_point", "drag_point"]
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    // agent_reqs: [0]=initial, [1]=after screenshot, [2]=after click#1, [3]=after click#2, [4]=after drag
    assert_eq!(agent_reqs.len(), 5);
    assert_eq!(agent_reqs[2].body["temperature"], json!(0.0));
    assert_eq!(
        agent_reqs[2].body["chat_template_kwargs"]["enable_thinking"],
        json!(false)
    );

    // After Click #2 (exact_sig_streak == 2, even though visual_changed == true!):
    // MUST force SYSTEM CHECK + stuck_recovery short thinking (256) + temperature 0.2!
    let recovery_req = &agent_reqs[3].body;
    assert_eq!(
        recovery_req["temperature"],
        json!(0.2),
        "2nd identical click must bump one-shot retry temperature to 0.2"
    );
    assert_eq!(
        recovery_req["chat_template_kwargs"]["enable_thinking"],
        json!(true),
        "2nd identical click must enable stuck_recovery short thinking"
    );
    assert_eq!(
        recovery_req["reasoning_budget_tokens"],
        json!(256),
        "default DIVE_ADAPTIVE_THINK_BUDGET must be 256"
    );
    let last_msg = recovery_req["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap_or("");
    assert!(
        last_msg.contains("SYSTEM CHECK:")
            && last_msg.contains("2 times in a row")
            && last_msg.contains("ListItem \"Triangle\" [selected]"),
        "expected unconditional repeat SYSTEM CHECK with clicked_control, got: {}",
        last_msg
    );

    // After breaking out with drag_point, sampling returns to temperature=0.0 and thinking=false
    assert_eq!(agent_reqs[4].body["temperature"], json!(0.0));
    assert_eq!(
        agent_reqs[4].body["chat_template_kwargs"]["enable_thinking"],
        json!(false)
    );
}

#[tokio::test]
async fn e2e_single_step_repeat_click_terminates_gracefully_even_when_visual_changed() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let make_png = |shade: u8| -> String {
        let img = RgbImage::from_pixel(64, 64, Rgb([shade, 140, 200]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 343, "y": 89, "target": "Triangle button", "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 343, "y": 89, "target": "Triangle button", "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "click_point".into(),
            json!({"x": 343, "y": 89, "target": "Triangle button", "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc4".into(),
            "click_point".into(),
            json!({"x": 343, "y": 89, "target": "Triangle button", "refine": false}),
        )]),
        // Must never execute a 5th identical click — grounded agent-summary runs instead!
        MockReply::Content("三角形工具已重复点击但未进入绘制阶段，已停止重复点击。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Drawing Board")],
        mutate_on_action: true,
        capture_frames: vec![
            make_png(40),
            make_png(80),
            make_png(120),
            make_png(160),
            make_png(200),
            make_png(240),
            make_png(20),
            make_png(60),
            make_png(100),
            make_png(140),
        ]
        .into(),
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("画一个三角形").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(
        out.steps,
        vec![
            "screenshot",
            "click_point",
            "click_point",
            "click_point",
            "click_point"
        ],
        "expected unconditional repeat guard to hard-stop on 4th identical click"
    );
    assert!(
        out.reply.contains("已停止重复点击"),
        "expected grounded summary reply after stopped_by_repeat, got: {}",
        out.reply
    );

    let reqs = rec.lock().unwrap();
    let temp02_count = reqs
        .iter()
        .filter(|r| r.body.get("temperature") == Some(&json!(0.2)))
        .count();
    assert_eq!(
        temp02_count, 2,
        "expected temperature=0.2 recovery kicks on 2nd and 3rd identical clicks"
    );
}

#[tokio::test]
async fn e2e_repeated_send_keys_and_scroll_not_stopped_by_exact_sig_streak() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let make_png = |shade: u8| -> String {
        let img = RgbImage::from_pixel(64, 64, Rgb([shade, 150, 190]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };

    let mut replies = vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
    ];
    for i in 1..=6 {
        replies.push(MockReply::ToolCalls(vec![(
            format!("sk{i}"),
            "send_keys".into(),
            json!({"chords": [{"key": "right"}]}),
        )]));
    }
    for i in 1..=5 {
        replies.push(MockReply::ToolCalls(vec![(
            format!("sc{i}"),
            "scroll".into(),
            json!({"direction": "down", "lines": 4}),
        )]));
    }
    replies.push(MockReply::Content("已完成连续右移和向下滚动。".into()));

    let (url, rec) = spawn_mock_kvmem(replies).await;
    let frames: VecDeque<String> = (0..30).map(|i| make_png(((i * 37) % 240) as u8)).collect();
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Viewport Window")],
        mutate_on_action: true,
        capture_frames: frames,
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("连续向右移动并向下滚动").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(
        out.steps.len(),
        12,
        "all 6 send_keys + 5 scroll steps must execute without false repeat-stop: {:?}",
        out.steps
    );
    assert!(out.reply.contains("已完成连续右移和向下滚动"));

    let reqs = rec.lock().unwrap();
    let all_bodies: String = reqs.iter().map(|r| r.body.to_string()).collect();
    assert!(
        !all_bodies.contains("times in a row with no window"),
        "send_keys and scroll must never trigger exact_sig_streak nudges"
    );
}

#[tokio::test]
async fn e2e_click_point_stable_frame_denoises_45ms_roi_flicker_while_preserving_real_edits() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let encode_png = |img: &RgbImage| -> String {
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };

    let (w, h) = (320u32, 180u32);
    let base_img = RgbImage::from_pixel(w, h, Rgb([200, 200, 200]));
    let base_png = encode_png(&base_img);
    let base_gray = vec![200u8; (w * h) as usize];

    // Simulated 45ms transient hover/press flicker inside the ROI around (500, 500) -> pixel (160, 90)
    let mut flicker_gray = base_gray.clone();
    for y in 70..110 {
        for x in 140..180 {
            flicker_gray[(y * w + x) as usize] = 40;
        }
    }

    // Real small persistent edit on the settled canvas (16x16 dark square at center)
    let mut edited_img = base_img.clone();
    for y in 82..98 {
        for x in 152..168 {
            edited_img.put_pixel(x, y, Rgb([20, 20, 20]));
        }
    }
    let edited_png = encode_png(&edited_img);

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        // Click #1: 45ms ROI flickers (`roi_mad >> 3.5`), but settled auto-screenshot is identical!
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 500, "y": 500, "refine": false}),
        )]),
        // Click #2: real small persistent edit appears in settled auto-screenshot -> stays visual_changed=true!
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 500, "y": 500, "refine": false}),
        )]),
        MockReply::Content("已完成画布点击验证。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Surface")],
        mutate_on_action: false,
        capture_frames: vec![
            base_png.clone(),   // tc0 screenshot (pre-click settled frame)
            base_png.clone(),   // tc1 auto-screenshot (settled back to identical!)
            edited_png.clone(), // tc2 auto-screenshot (real small persistent edit!)
        ]
        .into(),
        capture_gray_frames: vec![
            (w, h, base_gray.clone()),    // tc1 pre-click reanchor check (static)
            (w, h, flicker_gray.clone()), // tc1 45ms ROI settle check (flickers! roi_mad >> 3.5)
            (w, h, base_gray.clone()),    // tc2 pre-click reanchor check (static)
            (w, h, flicker_gray.clone()), // tc2 45ms ROI settle check (change detected)
        ]
        .into(),
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("测试点击去噪").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["screenshot", "click_point", "click_point"]);

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    // agent_reqs[2] carries tc1's tool receipt; agent_reqs[3] carries tc2's tool receipt.
    let tc1_receipt = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let tc1_val: Value = serde_json::from_str(tc1_receipt).unwrap();
    assert_eq!(
        tc1_val["visual_changed"],
        json!(false),
        "45ms ROI flicker must be denoised to visual_changed=false when settled frame is identical: {}",
        tc1_receipt
    );
    assert_eq!(
        tc1_val["screen_changed"],
        json!(false),
        "screen_changed must also be denoised to false: {}",
        tc1_receipt
    );
    assert_eq!(tc1_val["verify"], json!("unchanged/settled_frame"));

    let tc2_receipt = agent_reqs[3].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let tc2_val: Value = serde_json::from_str(tc2_receipt).unwrap();
    assert_eq!(
        tc2_val["visual_changed"],
        json!(true),
        "real small persistent canvas edit MUST NOT be suppressed by stable-frame denoising: {}",
        tc2_receipt
    );
}

#[tokio::test]
async fn e2e_click_point_toggle_state_transition_preserves_visual_change_without_false_repeat_nudge()
{
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let (w, h) = (320u32, 180u32);
    let base_img = RgbImage::from_pixel(w, h, Rgb([200, 200, 200]));
    let mut buf = Vec::new();
    base_img
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .unwrap();
    let base_png = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    );
    let base_gray = vec![200u8; (w * h) as usize];
    let mut roi_gray = base_gray.clone();
    for y in 70..110 {
        for x in 140..180 {
            roi_gray[(y * w + x) as usize] = 40;
        }
    }

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        // Click #1 toggles checkbox [on]; Click #2 toggles it [off] at same point -> state flipped!
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 500, "y": 500, "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 500, "y": 500, "refine": false}),
        )]),
        MockReply::Content("已完成两次切换验证。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Settings Panel")],
        mutate_on_action: false,
        capture_frames: vec![base_png.clone(), base_png.clone(), base_png].into(),
        capture_gray_frames: vec![
            (w, h, base_gray.clone()),
            (w, h, roi_gray.clone()),
            (w, h, base_gray),
            (w, h, roi_gray),
        ]
        .into(),
        control_at_point_seq: VecDeque::from(vec![
            Some("CheckBox \"Grid\" [on]".into()),
            Some("CheckBox \"Grid\" [off]".into()),
        ]),
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("切换网格开关两次").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["screenshot", "click_point", "click_point"]);

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 4);
    for (idx, expected_state) in [(2usize, "[on]"), (3usize, "[off]")] {
        let receipt = agent_reqs[idx].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let val: Value = serde_json::from_str(receipt).unwrap();
        assert_eq!(
            val["visual_changed"],
            json!(true),
            "control state transition {expected_state} must preserve visual_changed=true: {receipt}"
        );
        assert!(
            val["clicked_control"]
                .as_str()
                .is_some_and(|s| s.contains(expected_state)),
            "expected clicked_control containing {expected_state}, got: {receipt}"
        );
    }
    let last_msg = agent_reqs[3].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap_or("");
    assert!(
        !last_msg.contains("times in a row"),
        "legitimate toggle state flip must NOT trigger repeat-click nudge: {last_msg}"
    );
}

#[tokio::test]
async fn e2e_draw_path_requires_screenshot_compiles_curves_and_auto_screenshots_hybrid_window() {
    // Hybrid UIA+canvas app (e.g. Paint with ribbon buttons + blank canvas):
    // 1. Calling draw_path before screenshot returns a clear guard error.
    // 2. screenshot() returns window_size_px + aspect_ratio.
    // 3. draw_path() compiles aspect-corrected arc + cubic bezier + smooth polyline,
    //    dispatches stroke_paths in ONE call, and attaches an automatic post-stroke screenshot!
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc0".into(),
            "draw_path".into(),
            json!({
                "description": "premature draw before screenshot",
                "strokes": [{"arc": {"cx": 500, "cy": 500, "rx": 80, "start_deg": 0, "end_deg": 360}}]
            }),
        )]),
        MockReply::ToolCalls(vec![("tc1".into(), "screenshot".into(), json!({}))]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "draw_path".into(),
            json!({
                "description": "crescent and circle",
                "strokes": [
                    {"arc": {"cx": 300, "cy": 500, "rx": 80, "start_deg": 0, "end_deg": 360}},
                    {"bezier": [[620, 360], [500, 440], [500, 560], [620, 640]]},
                    {"points": [[620, 360], [560, 500], [620, 640]], "smooth": true}
                ]
            }),
        )]),
        MockReply::Content("已完成多笔画绘制并截图确认。".into()),
    ])
    .await;

    let ribbon_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "无标题 - 画图".into(),
        bounds: "0,0,1600,1000".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "brush".into(),
                kind: "Button".into(),
                name: "画笔".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([200, 80, 260, 120]),
            },
            UiaElement {
                key: "yellow".into(),
                kind: "Button".into(),
                name: "黄色".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([680, 80, 710, 110]),
            },
        ],
    };

    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let encode_solid = |v: u8| -> String {
        let img = RgbImage::from_pixel(320, 200, Rgb([v, v, v]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("无标题 - 画图")],
        uia_snapshots: VecDeque::from(vec![ribbon_snap]),
        mutate_on_action: true,
        capture_frames: VecDeque::from(vec![encode_solid(245), encode_solid(210)]),
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("在画布上画一个太阳和一个弯弯的月亮").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["draw_path", "screenshot", "draw_path"]);
    assert!(out.reply.contains("已完成多笔画绘制"));

    // Verify backend received compiled stroke_paths with 3 strokes and rich sampled points (>80 pts).
    let actions = backend.st.lock().unwrap().actions.clone();
    let stroke_act = actions
        .iter()
        .find(|a| a.starts_with("stroke_paths:100:3:"))
        .expect("expected stroke_paths dispatch with 3 strokes");
    let pts: usize = stroke_act.rsplit(':').next().unwrap().parse().unwrap();
    assert!(pts >= 80, "expected smoothly sampled curves, got {pts} pts");

    // Verify receipts & auto-attached post-stroke screenshot.
    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 4);

    // tc0 rejected before screenshot
    let tc0_msg = agent_reqs[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        tc0_msg.contains("capture a live screenshot"),
        "expected screenshot-first guard error, got: {tc0_msg}"
    );

    // tc1 screenshot reported window_size_px & aspect_ratio
    let tc1_msg = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let tc1_val: Value = serde_json::from_str(tc1_msg).unwrap();
    assert_eq!(tc1_val["window_size_px"], json!([1600, 1000]));
    assert_eq!(tc1_val["aspect_ratio"], json!(1.6));

    // tc2 draw_path returned auto_screenshot=true and attached a fresh image_url on hybrid UIA window!
    let tc2_msgs = agent_reqs[3].body["messages"].as_array().unwrap();
    let tc2_tool = tc2_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let tc2_val: Value = serde_json::from_str(tc2_tool).unwrap();
    assert_eq!(tc2_val["ok"], json!(true));
    assert_eq!(tc2_val["strokes_drawn"], json!(3));
    assert_eq!(tc2_val["auto_screenshot"], json!(true));
    assert!(
        tc2_msgs.last().unwrap().to_string().contains("image_url"),
        "draw_path must attach updated post-stroke screenshot even on UIA-rich hybrid window"
    );
}

#[tokio::test]
async fn e2e_final_verify_catches_arithmetic_mismatch_and_self_corrects() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":false,"op":"delegate"}"#.into()),
        // First draft reply mimics the C18 quantized subtraction slip (84 - 28 != 29).
        MockReply::Content("差值是 29（B组第三季度 84 − A组第一季度 28）。".into()),
        // After the one-shot SYSTEM VERIFY nudge, the model outputs the corrected exact difference.
        MockReply::Content("差值是 56（B组第三季度 84 − A组第一季度 28）。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("季度数据图")],
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("计算 B组第三季度 与 A组第一季度 的差值").await;
    assert_eq!(out.route, "delegate->agent");
    assert!(
        out.reply.contains("56"),
        "expected corrected arithmetic reply 56, got: {}",
        out.reply
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 2, "must nudge exactly once and accept correction");
    let nudge_msg = agent_reqs[1].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        nudge_msg.contains("SYSTEM VERIFY") && nudge_msg.contains("56"),
        "expected arithmetic verification nudge mentioning 56, got: {}",
        nudge_msg
    );
}

#[tokio::test]
async fn e2e_final_verify_catches_unclicked_save_button_before_completion() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        // Step 1: toggle a checkbox without clicking Save
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "act_control".into(),
            json!({"key": "0/0", "action": "invoke"}),
        )]),
        // Step 2: prematurely claims done without clicking the visible Save button
        MockReply::Content("已开启自动同步并完成设置。".into()),
        // Step 3: after SYSTEM VERIFY nudge, clicks the visible Save button
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "act_control".into(),
            json!({"key": "0/1", "action": "invoke"}),
        )]),
        // Step 4: completes cleanly
        MockReply::Content("已开启自动同步并点击保存。".into()),
    ])
    .await;

    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "偏好设置".into(),
        bounds: "0,0,1200,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "0/0".into(),
                kind: "CheckBox".into(),
                name: "自动同步".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: true,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([120, 200, 320, 232]),
            },
            UiaElement {
                key: "0/1".into(),
                kind: "Button".into(),
                name: "Save".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([920, 700, 1040, 740]),
            },
        ],
    };

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("偏好设置")],
        uia_snapshots: VecDeque::from(vec![snap.clone(), snap.clone(), snap]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("勾选自动同步并点击保存").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["act_control", "act_control"]);
    assert!(
        out.reply.contains("保存"),
        "expected post-save completion reply, got: {}",
        out.reply
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 4);
    let nudge_msg = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        nudge_msg.contains("SYSTEM VERIFY") && nudge_msg.contains("\"Save\""),
        "expected unclicked Save verification nudge, got: {}",
        nudge_msg
    );
}

#[tokio::test]
async fn canvas_ctrl_a_delete_noop_blocks_duplication_and_nudges_backspace() {
    use base64::Engine as _;
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let mut buf = Vec::new();
    RgbImage::from_pixel(320, 200, Rgb([30, 40, 60]))
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .unwrap();
    let valid_png = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    );

    let (url, rec) = spawn_mock_kvmem(vec![
        // Fast lane delegates
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        // Step 1: agent attempts Ctrl+A + Delete + "Ship" on a pure-visual canvas that ignores Ctrl+A
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "send_keys".into(),
            json!({
                "chords": [{"key": "a", "mods": ["ctrl"]}, {"key": "delete"}],
                "text": "Ship"
            }),
        )]),
        // Step 2: after SYSTEM CHECK Backspace nudge, sends repeated Backspace + "Ship"
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "send_keys".into(),
            json!({
                "chords": [{"key": "backspace", "repeat": 4}],
                "text": "Ship"
            }),
        )]),
        // Step 3: completes cleanly
        MockReply::Content("已用退格清空并输入 Ship。".into()),
    ])
    .await;

    let blank_gray = (64u32, 48u32, vec![120u8; 64 * 48]);
    let mut changed_gray = vec![120u8; 64 * 48];
    for p in changed_gray.iter_mut().take(64 * 8) {
        *p = 200;
    }
    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Canvas Board".into(),
        bounds: "0,0,1200,800".into(),
        truncated: false,
        elements: vec![],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Board")],
        uia_snapshots: VecDeque::from(vec![empty_snap.clone(), empty_snap]),
        capture_frames: VecDeque::from(vec![
            valid_png.clone(),
            valid_png.clone(),
            valid_png.clone(),
            valid_png,
        ]),
        // Identical gray frames before & after Ctrl+A+Delete prove canvas ignored clear;
        // subsequent frame changes after Backspace.
        capture_gray_frames: VecDeque::from(vec![
            blank_gray.clone(),
            blank_gray,
            (64u32, 48u32, changed_gray),
        ]),
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("清空画布文本框并输入 Ship").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["send_keys", "send_keys"]);

    // Verify Step 1 ONLY dispatched `ctrl+a,delete` and did NOT blindly type `Ship` on top of
    // un-cleared text, whereas Step 2 dispatched `backspace` + `Ship`.
    let key_actions: Vec<String> = backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .filter(|a| a.starts_with("keys:100:"))
        .cloned()
        .collect();
    assert_eq!(key_actions.len(), 2, "key_actions={:?}", key_actions);
    assert!(
        key_actions[0].contains("ctrl+a") && !key_actions[0].contains("Ship"),
        "Step 1 must NOT append literal text when Ctrl+A+Delete did not clear pixels: {:?}",
        key_actions[0]
    );
    assert!(
        key_actions[1].contains("backspace") && key_actions[1].contains("Ship"),
        "Step 2 should send Backspace + Ship: {:?}",
        key_actions[1]
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert!(agent_reqs.len() >= 3);
    let msgs_step2 = agent_reqs[1].body["messages"].as_array().unwrap();
    let saw_clear_ignored = msgs_step2.iter().any(|m| {
        m.get("role").and_then(|r| r.as_str()) == Some("tool")
            && m.get("content")
                .and_then(|c| c.as_str())
                .is_some_and(|s| s.contains("\"clear_ignored_by_canvas\":true"))
    });
    assert!(
        saw_clear_ignored,
        "expected clear_ignored_by_canvas=true in tool receipt"
    );
    let saw_backspace_nudge = msgs_step2.iter().any(|m| {
        m.get("role").and_then(|r| r.as_str()) == Some("user")
            && m.get("content")
                .and_then(|c| c.as_str())
                .is_some_and(|s| s.contains("SYSTEM CHECK") && s.contains("Backspace"))
    });
    assert!(
        saw_backspace_nudge,
        "expected Backspace recovery nudge after ignored Ctrl+A+Delete"
    );
}

#[tokio::test]
async fn multi_subgoal_visual_checklist_nudges_once_and_allows_missing_fix() {
    use base64::Engine as _;
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let mut buf = Vec::new();
    RgbImage::from_pixel(320, 200, Rgb([20, 30, 50]))
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .unwrap();
    let valid_png = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    );

    let (url, rec) = spawn_mock_kvmem(vec![
        // Multi-step prompt (>72 chars) bypasses fast lane straight into agent.
        // Step 1: 3 visual clicks on canvas (e.g. misses one arrow, clicks Export)
        MockReply::ToolCalls(vec![
            ("tc1".into(), "click_point".into(), json!({"x": 300, "y": 400, "target": "Gateway", "refine": false})),
            ("tc2".into(), "click_point".into(), json!({"x": 500, "y": 400, "target": "Align Row", "refine": false})),
            ("tc3".into(), "click_point".into(), json!({"x": 700, "y": 400, "target": "Export", "refine": false})),
        ]),
        // Step 2: prematurely claims all items complete
        MockReply::Content("Done. All nodes, arrows, alignment, and export are complete.".into()),
        // Step 3: after single SYSTEM VERIFY checklist nudge, adds the missing click
        MockReply::ToolCalls(vec![(
            "tc4".into(),
            "click_point".into(),
            json!({"x": 620, "y": 420, "target": "Cache", "refine": false}),
        )]),
        // Step 4: confirms again -> allowed to finish without a second nudge
        MockReply::Content("Verified all items and exported.".into()),
    ])
    .await;

    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Diagram Studio".into(),
        bounds: "0,0,1200,800".into(),
        truncated: false,
        elements: vec![],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Diagram Studio")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        capture_frames: VecDeque::from(vec![
            valid_png.clone(),
            valid_png.clone(),
            valid_png.clone(),
            valid_png,
        ]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine
        .run("First recolor Gateway green, then connect both arrows, finally click Align Row and Export")
        .await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(
        out.steps,
        vec!["click_point", "click_point", "click_point", "click_point"]
    );
    assert!(out.reply.contains("Verified"));

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 4);
    let nudge_msg = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        nudge_msg.contains("SYSTEM VERIFY") && nudge_msg.contains("item-by-item"),
        "expected multi-subgoal visual checklist nudge, got: {}",
        nudge_msg
    );
}

#[tokio::test]
async fn e2e_agent_append_only_below_hard_watermark_preserves_prefix_and_lane_a() {
    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: fast -> delegate, agent calls screenshot + list_windows -> replies
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc1".into(), "screenshot".into(), json!({}))]),
        MockReply::Content("第一轮已完成截图观察。".into()),
        // Turn 2: fast -> delegate, agent replies directly
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("第二轮继续复用前缀。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Append Only Workspace")],
        ..Default::default()
    });
    let engine = make_engine(backend, url, true);

    let o1 = engine.run("查看当前界面").await;
    assert_eq!(o1.route, "delegate->agent");
    assert_eq!(o1.agent_calls, 2);

    let o2 = engine.run("继续说明细节").await;
    assert_eq!(o2.route, "delegate->agent");
    assert_eq!(o2.agent_calls, 1);

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 3);
    for r in &agent_reqs {
        assert_eq!(
            r.body["prompt_cache_key"], "dive-agent-a",
            "initial append-only turns must stay on alternating slot dive-agent-a"
        );
    }
    let t1_step2_msgs = agent_reqs[1].body["messages"].as_array().unwrap();
    let t2_msgs = agent_reqs[2].body["messages"].as_array().unwrap();
    assert_eq!(
        &t2_msgs[..t1_step2_msgs.len()],
        t1_step2_msgs.as_slice(),
        "consecutive !is_steer turns below Hard Watermark must remain 100% append-only"
    );
    assert!(
        t2_msgs.iter().any(|m| {
            m["content"]
                .as_array()
                .map(|arr| arr.iter().any(|p| p["type"] == "image_url"))
                .unwrap_or(false)
        }),
        "prior turn screenshot must not be mutated below Hard Watermark"
    );
}

#[tokio::test]
async fn e2e_agent_hard_watermark_fallback_compacts_synchronously_at_turn_boundary() {
    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: fast -> delegate -> screenshot -> reply
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc1".into(), "screenshot".into(), json!({}))]),
        MockReply::Content("已截取第一张图。".into()),
        // Turn 2: fast -> delegate -> exceeds Hard Watermark (hard_images = 1) -> synchronous sanitize_history()
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("第二轮已在硬水位触发同步压缩。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Hard Watermark Window")],
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    engine
        .set_compaction_overrides(kv_core::agent::CompactionEnvOverrides {
            soft_images: Some(1),
            hard_images: Some(1),
            ..Default::default()
        })
        .await;

    let o1 = engine.run("帮我看这张图表").await;
    assert_eq!(o1.route, "delegate->agent");
    let o2 = engine.run("再帮我总结一下").await;
    assert_eq!(o2.route, "delegate->agent");

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 3);
    let t2_json = agent_reqs[2].body["messages"].to_string();
    assert!(
        !t2_json.contains("image_url"),
        "exceeding Hard Watermark must strip prior images synchronously at turn boundary"
    );
    assert!(
        t2_json.contains("[Prior turn screenshot omitted]"),
        "Hard Watermark synchronous compaction must emit omission placeholder"
    );
}

#[tokio::test]
async fn e2e_post_turn_bg_compaction_prefills_standby_lane_and_cas_switches_next_turn() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let calls_srv = calls.clone();
    let replies = Arc::new(Mutex::new(VecDeque::from(vec![
        // Turn 1: fast -> delegate, agent calls screenshot -> final reply
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc1".into(), "screenshot".into(), json!({}))]),
        MockReply::Content("第一轮已完成。".into()),
        // Turn 2: fast -> delegate, agent final reply on dive-agent-b
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("第二轮命中备用槽位。".into()),
    ])));
    let replies_srv = replies.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let calls_c = calls_srv.clone();
            let q = replies_srv.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some(rest) =
                                    line.to_lowercase().strip_prefix("content-length:")
                                {
                                    content_len = rest.trim().parse().ok();
                                }
                            }
                        }
                    }
                    if let Some(he) = header_end {
                        if raw.len() >= he + content_len.unwrap_or(0) {
                            break;
                        }
                    }
                }
                let req_str = String::from_utf8_lossy(&raw);
                let first_line = req_str.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");
                let body_bytes = header_end.map(|he| &raw[he..]).unwrap_or(&[]);
                let body_json: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                calls_c.lock().unwrap().push((path.to_string(), body_json.clone()));

                if path == "/v1/kv/capabilities" {
                    let body = json!({
                        "codesign_version": 2,
                        "features": ["priority_preempt", "prefill_only", "server_interrupt", "sparse_context_paging"],
                        "max_context": 131072,
                        "kvmem_sparse_paging": true
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                if path == "/health" {
                    let body = json!({"images": true}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                if path == "/metrics" {
                    let body = json!({"live": {"state": "idle", "queued": 0}}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                if body_json["prefill_only"].as_bool() == Some(true) {
                    let body = json!({
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": ""}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 920, "completion_tokens": 0, "prompt_tokens_details": {"cached_tokens": 640}},
                        "kv_duplex": {"status": "prefilled", "prompt_tokens": 920, "cached_tokens": 640, "prefill_ms": 14.2, "preempted": false}
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                let is_stream = body_json["stream"].as_bool().unwrap_or(false);
                let reply = q
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(MockReply::Content("ok".into()));
                match reply {
                    MockReply::Content(text) if is_stream => {
                        let ev = format!(
                            "data: {}\n\ndata: [DONE]\n\n",
                            json!({
                                "choices": [{"delta": {"content": text}}],
                                "usage": {"prompt_tokens": 900, "completion_tokens": 12, "prompt_tokens_details": {"cached_tokens": 850}}
                            })
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            ev.len(),
                            ev
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    MockReply::Content(text) => {
                        let body = json!({
                            "choices": [{"message": {"content": text}}],
                            "usage": {"prompt_tokens": 120, "completion_tokens": 10}
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    MockReply::ToolCalls(tcs) => {
                        let mut sse = String::new();
                        for (idx, (id, name, args)) in tcs.into_iter().enumerate() {
                            sse.push_str(&format!(
                                "data: {}\n\n",
                                json!({
                                    "choices": [{
                                        "delta": {
                                            "tool_calls": [{
                                                "index": idx,
                                                "id": id,
                                                "type": "function",
                                                "function": {"name": name, "arguments": args.to_string()}
                                            }]
                                        }
                                    }]
                                })
                            ));
                        }
                        sse.push_str("data: [DONE]\n\n");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    _ => {}
                }
            });
        }
    });

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("BG Compact Studio")],
        ..Default::default()
    });
    let engine = make_engine(backend, format!("http://{}", addr), true);
    engine.set_bg_compact_settle_ms(20);
    engine
        .set_compaction_overrides(kv_core::agent::CompactionEnvOverrides {
            soft_images: Some(1),
            hard_images: Some(10),
            ..Default::default()
        })
        .await;

    // Turn 1 runs on dive-agent-a and returns immediately before background settle completes
    let o1 = engine.run("截一张图看看").await;
    assert_eq!(o1.route, "delegate->agent");
    assert_eq!(o1.agent_calls, 2);
    assert_eq!(engine.agent_active_lane().await, kv_core::agent::AgentSlot::A);

    // Wait for background compaction prefill_only + CAS commit
    engine.await_bg_compaction().await;
    assert_eq!(
        engine.agent_active_lane().await,
        kv_core::agent::AgentSlot::B,
        "CAS must atomically switch active lane from A -> B after prefill_only ok"
    );

    // Turn 2 runs on the newly committed dive-agent-b lane with compacted history
    let o2 = engine.run("刚才看到了什么").await;
    assert_eq!(o2.route, "delegate->agent");
    assert_eq!(o2.agent_calls, 1);

    let logged = calls.lock().unwrap();
    let bg_prefill = logged
        .iter()
        .find(|(p, b)| {
            p == "/v1/chat/completions"
                && b["prefill_only"] == Value::Bool(true)
                && b["kv_reason"] == "post_turn_bg_compact"
        })
        .map(|(_, b)| b)
        .expect("expected post-turn background compaction prefill_only request");
    assert_eq!(bg_prefill["prompt_cache_key"], "dive-agent-b");
    assert_eq!(bg_prefill["kv_priority"], "background");
    assert_eq!(bg_prefill["max_tokens"], 0);
    assert!(
        bg_prefill.get("kv_pin").is_none(),
        "background compacted slot must NEVER be pinned"
    );
    assert!(
        !bg_prefill["messages"].to_string().contains("image_url"),
        "compacted prefill payload must strip prior-turn images"
    );
    assert!(
        bg_prefill["messages"]
            .to_string()
            .contains("[Prior turn screenshot omitted]")
    );
    let bg_msgs = bg_prefill["messages"].as_array().unwrap();
    assert_eq!(
        bg_msgs.last(),
        Some(&json!({"role": "user", "content": "waiting"})),
        "background compacted prefill must end with dummy waiting user message so KVMem checkpoints at the assistant<|im_end|>\\n<|im_start|>user\\n boundary"
    );
    assert_eq!(
        bg_msgs[bg_msgs.len() - 2]["role"],
        "assistant",
        "dummy waiting user message must immediately follow the compacted assistant reply"
    );

    let interactive_agent_reqs: Vec<&Value> = logged
        .iter()
        .filter(|(p, b)| {
            p == "/v1/chat/completions"
                && b.get("tools").is_some()
                && b["prefill_only"].as_bool() != Some(true)
        })
        .map(|(_, b)| b)
        .collect();
    assert_eq!(interactive_agent_reqs.len(), 3);
    assert_eq!(interactive_agent_reqs[0]["prompt_cache_key"], "dive-agent-a");
    assert_eq!(interactive_agent_reqs[1]["prompt_cache_key"], "dive-agent-a");
    assert_eq!(
        interactive_agent_reqs[2]["prompt_cache_key"], "dive-agent-b",
        "Turn 2 must run on newly CAS-committed alternating lane dive-agent-b"
    );
    assert!(
        !interactive_agent_reqs[2]["messages"]
            .to_string()
            .contains("image_url"),
        "Turn 2 on dive-agent-b must reuse the CAS-committed compacted history"
    );
    let turn2_msgs = interactive_agent_reqs[2]["messages"].as_array().unwrap();
    assert!(
        !turn2_msgs
            .iter()
            .any(|m| m["role"] == "user" && m["content"] == "waiting"),
        "AgentSession committed history must NOT contain the dummy waiting message"
    );
    assert_eq!(
        &turn2_msgs[..bg_msgs.len() - 1],
        &bg_msgs[..bg_msgs.len() - 1],
        "Turn 2 interactive prompt must match the exact compacted prefix before the dummy waiting boundary"
    );
}

#[tokio::test]
async fn e2e_post_turn_bg_compaction_cas_aborts_on_concurrent_followup_and_non_ok_no_spin() {
    // Part A: Concurrent follow-up preempts in-flight prefill_only, aborts CAS, keeps hot lane A untouched
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let calls_srv = calls.clone();
    let prefill_started = Arc::new(tokio::sync::Notify::new());
    let prefill_started_srv = prefill_started.clone();
    let prefill_mode = Arc::new(Mutex::new("slow_ok".to_string()));
    let prefill_mode_srv = prefill_mode.clone();
    let replies = Arc::new(Mutex::new(VecDeque::from(vec![
        // Turn 1: fast -> delegate -> screenshot -> reply
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc1".into(), "screenshot".into(), json!({}))]),
        MockReply::Content("第一轮截图完毕。".into()),
        // Turn 2 (arrives while bg prefill is in flight): fast -> delegate -> reply
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("并发追问保持热前缀。".into()),
        // Turn 3 (after skipped_busy on Turn 2's bg compaction): fast -> delegate -> reply
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("跳过忙碌后仍保持原槽位。".into()),
    ])));
    let replies_srv = replies.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let calls_c = calls_srv.clone();
            let q = replies_srv.clone();
            let started = prefill_started_srv.clone();
            let mode = prefill_mode_srv.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some(rest) =
                                    line.to_lowercase().strip_prefix("content-length:")
                                {
                                    content_len = rest.trim().parse().ok();
                                }
                            }
                        }
                    }
                    if let Some(he) = header_end {
                        if raw.len() >= he + content_len.unwrap_or(0) {
                            break;
                        }
                    }
                }
                let req_str = String::from_utf8_lossy(&raw);
                let first_line = req_str.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");
                let body_bytes = header_end.map(|he| &raw[he..]).unwrap_or(&[]);
                let body_json: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                calls_c.lock().unwrap().push((path.to_string(), body_json.clone()));

                if path == "/v1/kv/capabilities" {
                    let body = json!({
                        "codesign_version": 2,
                        "features": ["priority_preempt", "prefill_only", "server_interrupt", "sparse_context_paging"],
                        "max_context": 131072,
                        "kvmem_sparse_paging": true
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                if path == "/health" || path == "/metrics" || path == "/v1/kv/interrupt" {
                    let body = if path == "/health" {
                        json!({"images": true})
                    } else if path == "/metrics" {
                        json!({"live": {"state": "idle", "queued": 0}})
                    } else {
                        json!({"ok": true})
                    }
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                if body_json["prefill_only"].as_bool() == Some(true) {
                    let cur_mode = mode.lock().unwrap().clone();
                    if cur_mode == "slow_ok" {
                        started.notify_one();
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        let body = json!({
                            "kv_duplex": {"status": "prefilled", "prompt_tokens": 900, "cached_tokens": 500, "prefill_ms": 600.0, "preempted": false}
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if cur_mode == "skipped_busy" {
                        let body = json!({
                            "kv_duplex": {"status": "skipped_busy", "prompt_tokens": 900, "cached_tokens": 0, "prefill_ms": 0.2, "preempted": false}
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let body = json!({
                            "kv_duplex": {"status": "preempted", "prompt_tokens": 900, "cached_tokens": 0, "prefill_ms": 2.0, "preempted": true}
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    return;
                }
                let is_stream = body_json["stream"].as_bool().unwrap_or(false);
                let reply = q
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(MockReply::Content("ok".into()));
                match reply {
                    MockReply::Content(text) if is_stream => {
                        let ev = format!(
                            "data: {}\n\ndata: [DONE]\n\n",
                            json!({
                                "choices": [{"delta": {"content": text}}],
                                "usage": {"prompt_tokens": 900, "completion_tokens": 12, "prompt_tokens_details": {"cached_tokens": 850}}
                            })
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            ev.len(),
                            ev
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    MockReply::Content(text) => {
                        let body = json!({
                            "choices": [{"message": {"content": text}}],
                            "usage": {"prompt_tokens": 120, "completion_tokens": 10}
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    MockReply::ToolCalls(tcs) => {
                        let mut sse = String::new();
                        for (idx, (id, name, args)) in tcs.into_iter().enumerate() {
                            sse.push_str(&format!(
                                "data: {}\n\n",
                                json!({
                                    "choices": [{
                                        "delta": {
                                            "tool_calls": [{
                                                "index": idx,
                                                "id": id,
                                                "type": "function",
                                                "function": {"name": name, "arguments": args.to_string()}
                                            }]
                                        }
                                    }]
                                })
                            ));
                        }
                        sse.push_str("data: [DONE]\n\n");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    _ => {}
                }
            });
        }
    });

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Concurrent Followup Window")],
        ..Default::default()
    });
    let engine = make_engine(backend, format!("http://{}", addr), true);
    engine.set_bg_compact_settle_ms(10);
    engine
        .set_compaction_overrides(kv_core::agent::CompactionEnvOverrides {
            soft_images: Some(1),
            hard_images: Some(10),
            ..Default::default()
        })
        .await;

    // Turn 1 finishes and starts slow background prefill_only on dive-agent-b
    let o1 = engine.run("截一张图").await;
    assert_eq!(o1.route, "delegate->agent");
    prefill_started.notified().await;

    // Switch next bg prefill reply to skipped_busy, then immediately launch Turn 2 while Turn 1's prefill is in-flight!
    *prefill_mode.lock().unwrap() = "skipped_busy".into();
    let o2 = engine.run("立刻追问细节").await;
    assert_eq!(o2.route, "delegate->agent");
    // Wait for Turn 2's bg compaction (which receives skipped_busy)
    engine.await_bg_compaction().await;
    assert_eq!(
        engine.agent_active_lane().await,
        kv_core::agent::AgentSlot::A,
        "concurrent follow-up and skipped_busy must leave active lane A untouched"
    );

    // Switch next bg prefill reply to preempted, run Turn 3, verify single attempt + lane A untouched
    *prefill_mode.lock().unwrap() = "preempted".into();
    let o3 = engine.run("再确认一下").await;
    assert_eq!(o3.route, "delegate->agent");
    engine.await_bg_compaction().await;
    assert_eq!(engine.agent_active_lane().await, kv_core::agent::AgentSlot::A);

    // Pause briefly to verify no retry spin occurs after preempted/skipped_busy
    tokio::time::sleep(Duration::from_millis(80)).await;

    let logged = calls.lock().unwrap();
    let bg_prefill_count = logged
        .iter()
        .filter(|(p, b)| {
            p == "/v1/chat/completions"
                && b["prefill_only"] == Value::Bool(true)
                && b["kv_reason"] == "post_turn_bg_compact"
        })
        .count();
    assert_eq!(
        bg_prefill_count, 3,
        "expected exactly 1 background prefill attempt per turn (no retry spin)"
    );
    assert!(
        logged.iter().any(|(p, b)| {
            p == "/v1/kv/interrupt"
                && b["scope"] == "background"
                && b["reason"] == "bg_compact_preempt"
        }),
        "concurrent follow-up must interrupt in-flight background compaction on server"
    );
    let interactive_agent_reqs: Vec<&Value> = logged
        .iter()
        .filter(|(p, b)| {
            p == "/v1/chat/completions"
                && b.get("tools").is_some()
                && b["prefill_only"].as_bool() != Some(true)
        })
        .map(|(_, b)| b)
        .collect();
    assert_eq!(interactive_agent_reqs.len(), 4);
    for req in &interactive_agent_reqs {
        assert_eq!(req["prompt_cache_key"], "dive-agent-a");
    }
    assert!(
        interactive_agent_reqs[3]["messages"]
            .to_string()
            .contains("image_url"),
        "live hot history must remain untouched when CAS aborts or prefill is non-ok"
    );
}

#[tokio::test]
async fn e2e_live_thinking_modes_headroom_and_mid_session_hot_reload() {
    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1 (On, effort=high, budget=2048): fast delegate -> agent reply
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("深度思考完成。".into()),
        // Turn 2 (On, effort=xhigh, budget=0 unlimited): fast delegate -> agent reply
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("不限思考完成。".into()),
        // Turn 3 (Off, even after bare generic refusal -> skips adaptive short-thinking retry!)
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("很抱歉，我无法协助完成这个请求。".into()),
        MockReply::Content("好的，直接完成。".into()),
        // Turn 4 (Server): fast delegate -> agent reply (omits chat_template_kwargs, budget, effort; max_tokens >= 4096)
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("服务端默认模式完成。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Workspace Browser")],
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.shell_actions = false; // base_max_toks = 1536 -> verifies headroom bump!
    cfg.thinking_mode = ThinkingMode::On;
    cfg.thinking_effort = Some("high".into());
    cfg.thinking_budget = 2048;

    let engine = DesktopEngine::new(backend, cfg);
    assert_eq!(
        engine.thinking_settings(),
        ThinkingSettings {
            mode: ThinkingMode::On,
            effort: Some("high".into()),
            budget: 2048,
        }
    );

    // Turn 1: On + effort=high + budget=2048 -> enable_thinking=true, budget=2048, effort=high, max_tokens=3072
    let out1 = engine.run("分析当前页面的布局问题").await;
    assert_eq!(out1.route, "delegate->agent");
    assert!(out1.reply.contains("深度思考完成"));

    // Hot-reload mid-session without restarting DesktopEngine: On + effort=xhigh + budget=0 (unlimited)
    engine.set_thinking_settings(ThinkingSettings {
        mode: ThinkingMode::On,
        effort: Some(" XHigh ".into()),
        budget: 0,
    });
    assert_eq!(engine.thinking_settings().effort.as_deref(), Some("xhigh"));
    let out2 = engine.run("继续给出优化建议").await;
    assert!(out2.reply.contains("不限思考完成"));

    // Hot-reload mid-session to Off: skips adaptive short-thinking even on false_refusal_retry!
    engine.set_thinking_settings(ThinkingSettings {
        mode: ThinkingMode::Off,
        effort: Some("high".into()),
        budget: 4096,
    });
    let out3 = engine.run("打开公开论文站点").await;
    assert!(out3.reply.contains("直接完成"));

    // Hot-reload mid-session to Server: omits chat_template_kwargs, budget, effort, keeps max_tokens >= 4096
    engine.set_thinking_settings(ThinkingSettings {
        mode: ThinkingMode::Server,
        effort: Some("high".into()),
        budget: 512,
    });
    let out4 = engine.run("总结当前状态").await;
    assert!(out4.reply.contains("服务端默认模式完成"));

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 5, "expected 5 agent calls across 4 turns");

    // Agent req 0 (Turn 1: On, budget=2048, effort=high)
    let r0 = &agent_reqs[0].body;
    assert_eq!(r0["chat_template_kwargs"]["enable_thinking"], json!(true));
    assert_eq!(r0["reasoning_budget_tokens"], json!(2048));
    assert_eq!(r0["reasoning_effort"], json!("high"));
    assert_eq!(r0["max_tokens"], json!(3072));

    // Agent req 1 (Turn 2: On, budget=0 unlimited, effort=xhigh)
    let r1 = &agent_reqs[1].body;
    assert_eq!(r1["chat_template_kwargs"]["enable_thinking"], json!(true));
    assert!(r1.get("reasoning_budget_tokens").is_none());
    assert_eq!(r1["reasoning_effort"], json!("xhigh"));
    assert!(r1["max_tokens"].as_u64().unwrap() >= 4096);

    // Agent req 2 & 3 (Turn 3: Off — both initial call and false-refusal retry must stay thinking-free!)
    for (idx, r) in [(&agent_reqs[2].body), (&agent_reqs[3].body)]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            r["chat_template_kwargs"]["enable_thinking"],
            json!(false),
            "Off mode agent call {} must disable thinking",
            idx
        );
        assert!(r.get("reasoning_budget_tokens").is_none());
        assert!(r.get("reasoning_effort").is_none());
    }

    // Agent req 4 (Turn 4: Server — omits all thinking/reasoning overrides and ensures max_tokens >= 4096)
    let r4 = &agent_reqs[4].body;
    assert!(
        r4.get("chat_template_kwargs").is_none(),
        "Server mode must omit chat_template_kwargs, got: {}",
        r4
    );
    assert!(r4.get("reasoning_budget_tokens").is_none());
    assert!(r4.get("reasoning_effort").is_none());
    assert!(r4["max_tokens"].as_u64().unwrap() >= 4096);
}

#[tokio::test]
async fn e2e_live_thinking_hot_reload_takes_effect_mid_turn_on_next_step() {
    // Verify that updating engine.set_thinking_settings() while step 1 is executing
    // immediately takes effect on step 2 of the VERY SAME agent turn!
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "t", "mods": ["ctrl"]}]}),
        )]),
        MockReply::Content("已完成中途热切换验证。".into()),
    ])
    .await;

    struct HotReloadHookBackend {
        inner: Arc<StatefulMockBackend>,
        engine_slot: std::sync::Mutex<Option<Arc<DesktopEngine>>>,
    }

    #[async_trait]
    impl DesktopBackend for HotReloadHookBackend {
        async fn list_windows(&self, f: bool, wf: bool) -> anyhow::Result<Vec<WindowInfo>> {
            self.inner.list_windows(f, wf).await
        }
        async fn window_action(&self, t: &WindowInfo, a: WindowAction) -> anyhow::Result<bool> {
            self.inner.window_action(t, a).await
        }
        async fn send_keys(
            &self,
            t: &WindowInfo,
            c: &[(String, Vec<String>)],
        ) -> anyhow::Result<bool> {
            // Simulate user flipping HUD Settings drawer from Off -> On (high, 4096) mid-turn!
            if let Some(eng) = self.engine_slot.lock().unwrap().as_ref() {
                eng.set_thinking_settings(ThinkingSettings {
                    mode: ThinkingMode::On,
                    effort: Some("high".into()),
                    budget: 4096,
                });
            }
            self.inner.send_keys(t, c).await
        }
        async fn paste_text(&self, t: &WindowInfo, txt: &str) -> anyhow::Result<bool> {
            self.inner.paste_text(t, txt).await
        }
        async fn scroll_window(&self, t: &WindowInfo, d: i32) -> anyhow::Result<bool> {
            self.inner.scroll_window(t, d).await
        }
        async fn click_window_relative(
            &self,
            t: &WindowInfo,
            x: i32,
            y: i32,
        ) -> anyhow::Result<bool> {
            self.inner.click_window_relative(t, x, y).await
        }
        async fn read_uia(
            &self,
            t: &WindowInfo,
            me: usize,
            md: usize,
            it: bool,
        ) -> anyhow::Result<UiaTreeSnapshot> {
            self.inner.read_uia(t, me, md, it).await
        }
        async fn invoke_uia(&self, t: &WindowInfo, k: &str, s: bool) -> anyhow::Result<bool> {
            self.inner.invoke_uia(t, k, s).await
        }
        async fn set_value_uia(&self, t: &WindowInfo, k: &str, txt: &str) -> anyhow::Result<bool> {
            self.inner.set_value_uia(t, k, txt).await
        }
        async fn click_uia(&self, t: &WindowInfo, k: &str) -> anyhow::Result<bool> {
            self.inner.click_uia(t, k).await
        }
        async fn capture_window(&self, t: &WindowInfo, me: u32) -> anyhow::Result<String> {
            self.inner.capture_window(t, me).await
        }
        async fn capture_screen(&self, me: u32) -> anyhow::Result<ScreenCapture> {
            self.inner.capture_screen(me).await
        }
        async fn crop_screen(&self, x: i32, y: i32, sz: u32) -> anyhow::Result<CropCapture> {
            self.inner.crop_screen(x, y, sz).await
        }
        async fn click_screen(&self, x: i32, y: i32) -> anyhow::Result<OverlayClickResult> {
            self.inner.click_screen(x, y).await
        }
        async fn list_apps(&self) -> anyhow::Result<Vec<AppEntry>> {
            self.inner.list_apps().await
        }
        async fn launch_app(
            &self,
            q: &str,
            alt: Option<&str>,
        ) -> anyhow::Result<Option<WindowInfo>> {
            self.inner.launch_app(q, alt).await
        }
        async fn apply_folder(&self, fp: &str, op: &FolderOp) -> anyhow::Result<String> {
            self.inner.apply_folder(fp, op).await
        }
    }

    let inner = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Workspace Browser")],
        mutate_on_action: true,
        ..Default::default()
    });
    let hook_backend = Arc::new(HotReloadHookBackend {
        inner,
        engine_slot: std::sync::Mutex::new(None),
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.shell_actions = false;
    cfg.thinking_mode = ThinkingMode::Off;
    let engine = Arc::new(DesktopEngine::new(hook_backend.clone(), cfg));
    *hook_backend.engine_slot.lock().unwrap() = Some(engine.clone());

    let out = engine.run("打开新标签页并确认").await;
    assert_eq!(out.steps, vec!["send_keys"]);
    assert!(out.reply.contains("热切换验证"));

    // Break Arc cycle cleanly before assertions
    *hook_backend.engine_slot.lock().unwrap() = None;

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 2);

    // Step 1 used initial Off mode
    assert_eq!(
        agent_reqs[0].body["chat_template_kwargs"]["enable_thinking"],
        json!(false)
    );
    assert!(agent_reqs[0].body.get("reasoning_budget_tokens").is_none());
    assert!(agent_reqs[0].body.get("reasoning_effort").is_none());

    // Step 2 of the SAME turn immediately picked up On + high + 4096 + 5120 max_tokens headroom!
    assert_eq!(
        agent_reqs[1].body["chat_template_kwargs"]["enable_thinking"],
        json!(true)
    );
    assert_eq!(agent_reqs[1].body["reasoning_budget_tokens"], json!(4096));
    assert_eq!(agent_reqs[1].body["reasoning_effort"], json!("high"));
    assert_eq!(agent_reqs[1].body["max_tokens"], json!(5120));
}

#[tokio::test]
async fn e2e_draw_path_propagates_input_errors_and_circuit_breaker_stops_tweaked_retries() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let mut buf = Vec::new();
    RgbImage::from_pixel(320, 200, Rgb([245, 245, 245]))
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .unwrap();
    let valid_png = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    );

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        // 3 consecutive draw_path retries with slightly tweaked coordinates hitting the SAME blocker
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[820, 30], [880, 50]]}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[830, 35], [890, 55]]}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[840, 40], [900, 60]]}]}),
        )]),
        // Must NEVER be reached — circuit breaker hard-breaks at streak == 3!
        MockReply::ToolCalls(vec![(
            "tc4".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[850, 45], [910, 65]]}]}),
        )]),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas App")],
        capture_frames: VecDeque::from(vec![valid_png]),
        stroke_paths_errors: VecDeque::from(vec![
            Some("blocked by protected HUD/overlay area 'KV-Dive HUD' at norm [820, 30] (screen 1312, 30)".into()),
            Some("blocked by protected HUD/overlay area 'KV-Dive HUD' at norm [830, 35] (screen 1328, 35)".into()),
            Some("blocked by protected HUD/overlay area 'KV-Dive HUD' at norm [840, 40] (screen 1344, 40)".into()),
        ]),
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("在画布右上角画一条线").await;

    assert_eq!(out.route, "delegate->agent");
    assert_eq!(
        out.steps,
        vec!["screenshot", "draw_path", "draw_path", "draw_path"],
        "circuit breaker must stop after 3 consecutive failures instead of looping"
    );
    assert!(
        out.reply.contains("protected HUD/overlay"),
        "hard-break reply must surface the concrete error reason, got: {}",
        out.reply
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    // Exactly 4 agent LLM calls: screenshot, draw#1, draw#2 (gets nudge), draw#3 (hard-breaks immediately)
    assert_eq!(agent_reqs.len(), 4);

    // Check draw#1 receipt reports ok=false, strokes_drawn=0, and exact backend error
    let tc1_receipt_str = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let tc1_receipt: Value = serde_json::from_str(tc1_receipt_str).unwrap();
    assert_eq!(tc1_receipt["ok"], json!(false));
    assert_eq!(tc1_receipt["strokes_drawn"], json!(0));
    assert!(tc1_receipt["error"]
        .as_str()
        .unwrap()
        .contains("protected HUD/overlay"));

    // Check streak==2 injected a generic SYSTEM CHECK nudge referencing the error
    let step3_msgs = agent_reqs[3].body["messages"].as_array().unwrap();
    let nudge = step3_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        nudge.contains("SYSTEM CHECK")
            && nudge.contains("draw_path")
            && nudge.contains("protected HUD/overlay"),
        "expected streak==2 generic error nudge, got: {nudge}"
    );
}

#[tokio::test]
async fn e2e_partial_stroke_interruption_reports_completed_count_and_screenshot_resets_streak() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let mut buf = Vec::new();
    RgbImage::from_pixel(320, 200, Rgb([245, 245, 245]))
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .unwrap();
    let valid_png = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    );

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        // 2 consecutive failures -> nudge at streak 2
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "draw_path".into(),
            json!({"strokes": [
                {"points": [[200, 200], [300, 200]]},
                {"points": [[200, 260], [300, 260]]},
                {"points": [[200, 320], [300, 320]]},
                {"points": [[200, 380], [300, 380]]}
            ]}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "draw_path".into(),
            json!({"strokes": [
                {"points": [[200, 200], [300, 200]]},
                {"points": [[200, 260], [300, 260]]},
                {"points": [[200, 320], [300, 320]]},
                {"points": [[200, 380], [300, 380]]}
            ]}),
        )]),
        // Model responds to nudge by taking a fresh screenshot -> resets failure streak to 0!
        MockReply::ToolCalls(vec![("tc3".into(), "screenshot".into(), json!({}))]),
        // One more failure after reset must NOT trip streak==3
        MockReply::ToolCalls(vec![(
            "tc4".into(),
            "draw_path".into(),
            json!({"strokes": [
                {"points": [[200, 200], [300, 200]]},
                {"points": [[200, 260], [300, 260]]}
            ]}),
        )]),
        // Final retry succeeds!
        MockReply::ToolCalls(vec![(
            "tc5".into(),
            "draw_path".into(),
            json!({"strokes": [
                {"points": [[200, 200], [300, 200]]},
                {"points": [[200, 260], [300, 260]]}
            ]}),
        )]),
        MockReply::Content("已完成绘制。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas App")],
        mutate_on_action: true,
        capture_frames: VecDeque::from(vec![valid_png.clone(), valid_png.clone(), valid_png]),
        stroke_paths_errors: VecDeque::from(vec![
            Some("interrupted by user takeover/stop after 2/4 strokes".into()),
            Some("interrupted by user takeover/stop after 1/4 strokes".into()),
            Some("interrupted by user takeover/stop after 0/2 strokes".into()),
            None,
        ]),
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("在画布上画四条横线").await;

    assert_eq!(out.route, "delegate->agent");
    assert_eq!(
        out.steps,
        vec![
            "screenshot",
            "draw_path",
            "draw_path",
            "screenshot",
            "draw_path",
            "draw_path"
        ]
    );
    assert!(out.reply.contains("已完成绘制"), "reply={}", out.reply);

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    // Verify tc1 reported actual completed strokes (2) rather than requested (4)
    let tc1_str = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let tc1_val: Value = serde_json::from_str(tc1_str).unwrap();
    assert_eq!(tc1_val["ok"], json!(false));
    assert_eq!(tc1_val["strokes_drawn"], json!(2));
    assert_eq!(tc1_val["strokes_requested"], json!(4));
}

#[tokio::test]
async fn e2e_universal_circuit_breaker_protects_click_point_and_drag_point_errors() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 400, "y": 300, "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 412, "y": 305, "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "click_point".into(),
            json!({"x": 420, "y": 310, "refine": false}),
        )]),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Protected Target")],
        click_errors: VecDeque::from(vec![
            Some("target window 'Protected Target' (window_id=100) is not in foreground (active foreground window: 'Other' (window_id=200)); focus the target window before sending input".into()),
            Some("target window 'Protected Target' (window_id=100) is not in foreground (active foreground window: 'Other' (window_id=200)); focus the target window before sending input".into()),
            Some("target window 'Protected Target' (window_id=100) is not in foreground (active foreground window: 'Other' (window_id=200)); focus the target window before sending input".into()),
        ]),
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("点击页面中间的按钮").await;

    assert_eq!(out.steps, vec!["click_point", "click_point", "click_point"]);
    assert!(
        out.reply.contains("not in foreground"),
        "expected foreground error in hard-break reply, got: {}",
        out.reply
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 3);
    // tc1 receipt includes concrete backend error
    let tc1_str = agent_reqs[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let tc1_val: Value = serde_json::from_str(tc1_str).unwrap();
    assert_eq!(tc1_val["ok"], json!(false));
    assert!(tc1_val["error"]
        .as_str()
        .unwrap()
        .contains("not in foreground"));
}

#[tokio::test]
async fn e2e_slim_fast_mode_allows_six_reflex_ops_and_hard_delegates_disallowed_ops() {
    let (url, rec) = spawn_mock_kvmem(vec![
        // Part A: 6 allowlisted ops execute directly with 0 agent calls
        MockReply::Content(r#"{"multi":false,"op":"ignore"}"#.into()),
        MockReply::Content(r#"{"multi":false,"op":"cancel"}"#.into()),
        MockReply::Content(r#"{"multi":false,"op":"refuse"}"#.into()),
        MockReply::Content(r#"{"multi":false,"op":"window","ref":"w0","action":"maximize"}"#.into()),
        MockReply::Content(r#"{"multi":false,"op":"window","ref":"all","action":"minimize"}"#.into()),
        MockReply::Content(r#"{"multi":false,"op":"open","ref":"w1"}"#.into()),
        MockReply::Content(r#"{"multi":false,"op":"launch","name":"计算器","alt":"Calculator"}"#.into()),
        // Part B: Every disallowed op MUST convert unconditionally to delegate -> agent
        // 1. keys
        MockReply::Content(r#"{"multi":false,"op":"keys","ref":"w0","keys":["selectAll","copy"]}"#.into()),
        MockReply::Content("由主模型处理复制。".into()),
        // 2. controls
        MockReply::Content(r#"{"multi":true,"op":"controls","ref":"w0"}"#.into()),
        MockReply::Content("由主模型处理控件。".into()),
        // 3. clarify (even on 2-char utterance that Full mode would reject with clarify!)
        MockReply::Content(r#"{"multi":false,"op":"clarify"}"#.into()),
        MockReply::Content("由主模型结合上下文处理短句。".into()),
        // 4. desktop
        MockReply::Content(r#"{"multi":false,"op":"desktop"}"#.into()),
        MockReply::Content("由主模型处理弹窗。".into()),
        // 5. folder ops (mkdir + folder)
        MockReply::Content(r#"{"multi":false,"op":"mkdir","name":"reports"}"#.into()),
        MockReply::Content("由主模型处理文件夹。".into()),
        MockReply::Content(r#"{"multi":false,"op":"folder","action":"mkdir","name":"reports"}"#.into()),
        MockReply::Content("由主模型处理目录。".into()),
        // 6. multi-step window op must delegate
        MockReply::Content(r#"{"multi":true,"op":"window","ref":"w0","action":"maximize"}"#.into()),
        MockReply::Content("由主模型处理多步窗口操作。".into()),
        // 7. active in-window close guard must delegate (NEVER FastOutcome::Controls!)
        MockReply::Content(r#"{"multi":false,"op":"window","ref":"w0","action":"close"}"#.into()),
        MockReply::Content("由主模型退出视频播放。".into()),
    ])
    .await;

    let mut bg_notes = browser_win("Notes");
    bg_notes.id = "101".into();
    bg_notes.exe = "C:\\Apps\\Notes.exe".into();
    bg_notes.name = "Notes".into();
    bg_notes.active = false;
    let mut active_browser = browser_win("Demo Video — Browser");
    active_browser.role = Some("browser".into());
    active_browser.control = Some("ControlType.Document".into());
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![active_browser.clone(), bg_notes.clone()],
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.fast_route_mode = FastRouteMode::Slim;
    cfg.fast_enabled = true;
    cfg.compact_enabled = true;
    cfg.folder_actions = true;
    cfg.overlay_actions = true;
    let engine = DesktopEngine::new(backend.clone(), cfg);

    // Part A: 6 allowlisted ops
    assert_eq!(engine.run("今天中午吃什么呀哈哈").await.route, "ignore");
    assert_eq!(engine.run("算了不用了").await.route, "cancel");
    assert_eq!(engine.run("永久删除全部文件").await.route, "refuse");
    assert_eq!(engine.run("最大化当前窗口").await.route, "window");
    assert_eq!(engine.run("最小化全部窗口").await.route, "window");
    assert_eq!(engine.run("切换到 Notes").await.route, "open");
    assert_eq!(engine.run("打开计算器").await.route, "launch");

    // Restore active browser as w0 before testing Part B disallowed ops & in-window close guard
    backend.st.lock().unwrap().windows = vec![active_browser, bg_notes];

    // Part B: disallowed ops force-convert to delegate->agent with zero reflex side effects
    let before_disallowed_actions = backend.st.lock().unwrap().actions.len();
    for (prompt, expected_reply) in [
        ("全选并复制", "由主模型处理复制"),
        ("点一下按钮", "由主模型处理控件"),
        ("视频。", "由主模型结合上下文处理短句"),
        ("把右下角广告关掉", "由主模型处理弹窗"),
        ("新建 reports 文件夹", "由主模型处理文件夹"),
        ("创建目录 reports", "由主模型处理目录"),
        ("最大化窗口然后点开始", "由主模型处理多步窗口操作"),
        ("帮我退出这个视频", "由主模型退出视频播放"),
    ] {
        let out = engine.run(prompt).await;
        assert_eq!(
            out.route, "delegate->agent",
            "Slim mode must delegate disallowed op for {prompt:?}, got {}",
            out.route
        );
        assert_eq!(out.compact_calls, 0, "Slim mode must never invoke compact");
        assert!(out.reply.contains(expected_reply));
    }
    {
        let st = backend.st.lock().unwrap();
        assert_eq!(
            st.actions.len(),
            before_disallowed_actions,
            "disallowed ops in Slim mode must dispatch zero blind fast actions: {:?}",
            &st.actions[before_disallowed_actions..]
        );
        assert!(st.screen_clicks.is_empty());
    }

    // Verify wire fast system prompt is Slim (no keys/controls/clarify/desktop)
    let reqs = rec.lock().unwrap();
    let first_sys = reqs[0].body["messages"][0]["content"]
        .as_str()
        .unwrap_or("");
    assert!(!first_sys.contains(r#""op":"keys""#));
    assert!(!first_sys.contains(r#""op":"controls""#));
    assert!(!first_sys.contains(r#""op":"clarify""#));
    assert!(!first_sys.contains(r#""op":"desktop""#));
}

#[tokio::test]
async fn e2e_direct_mode_skips_fast_and_compact_lanes_with_safe_agent_prompt_guards() {
    let (url, rec) = spawn_mock_kvmem(vec![
        // warm(): ONLY dive-agent (no dive-fast, no dive-compact!)
        MockReply::Content("Ready.".into()),
        // Turn 1: ambient chatter -> straight to agent (1 call)
        MockReply::Content("（环境对话，已忽略，未执行操作。）".into()),
        // Turn 2: explicit cancellation -> straight to agent (1 call)
        MockReply::Content("好的，已取消，未执行桌面操作。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Workspace")],
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = true;
    cfg.fast_route_mode = FastRouteMode::Direct;
    cfg.fast_enabled = false;
    cfg.compact_enabled = true;
    let engine = DesktopEngine::new(backend.clone(), cfg);

    engine.warm().await;
    assert!(!engine.kv().is_lane_warmed("fast").await);
    assert!(!engine.kv().is_lane_warmed("compact").await);
    assert!(engine.kv().is_lane_warmed("agent").await);

    let r1 = engine.run("旁边同事聊午饭呢").await;
    assert_eq!(r1.route, "direct->agent");
    assert_eq!(r1.agent_calls, 1);
    assert_eq!(r1.compact_calls, 0);

    let r2 = engine.run("算了不用了").await;
    assert_eq!(r2.route, "direct->agent");
    assert_eq!(r2.agent_calls, 1);
    assert!(backend.st.lock().unwrap().actions.is_empty());

    let reqs = rec.lock().unwrap();
    // Total calls = 1 (agent warm) + 1 (turn 1 agent) + 1 (turn 2 agent) = 3; ZERO dive-fast!
    assert_eq!(reqs.len(), 3, "Direct mode must skip dive-fast completely");
    assert!(reqs
        .iter()
        .all(|r| r.body["prompt_cache_key"].as_str() != Some("dive-fast")));
    assert!(reqs
        .iter()
        .all(|r| r.body["prompt_cache_key"].as_str() != Some("dive-compact")));
    let agent_sys = reqs[0].body["messages"][0]["content"]
        .as_str()
        .unwrap_or("");
    assert!(
        agent_sys.contains("ambient third-party chatter")
            && agent_sys.contains("explicit cancellation or abort"),
        "Agent system prompt must include ambient/cancel guards for Direct mode"
    );
}

#[tokio::test]
async fn e2e_slim_mode_skips_compact_lane_and_speech_prefill_targets_agent_live() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_bg = calls.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let calls_bg = calls_bg.clone();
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
            let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
            let first = head.lines().next().unwrap_or("");
            let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body_json: Value =
                serde_json::from_slice(&raw[head_end..]).unwrap_or_else(|_| json!({}));
            calls_bg
                .lock()
                .unwrap()
                .push((path.clone(), body_json.clone()));

            let body_str = if path == "/v1/kv/capabilities" {
                json!({
                    "codesign_version": 1,
                    "features": ["priority_preempt", "prefill_only", "server_interrupt", "pin_registry"]
                })
                .to_string()
            } else if path == "/health" {
                json!({"status": "ok", "images": true, "loaded": true}).to_string()
            } else if body_json["prefill_only"].as_bool() == Some(true) {
                json!({
                    "id": "cmpl-prefill",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": ""}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 1100, "completion_tokens": 0, "prompt_tokens_details": {"cached_tokens": 0}},
                    "kv_duplex": {"status": "prefilled", "prompt_tokens": 1100, "cached_tokens": 0, "prefill_ms": 40.0, "preempted": false}
                })
                .to_string()
            } else {
                json!({
                    "id": "cmpl-warm",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": r#"{"multi":false,"op":"cancel"}"#}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 300, "completion_tokens": 8, "prompt_tokens_details": {"cached_tokens": 0}}
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_str.len(),
                body_str
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Demo Portal - Browser")],
        uia_snapshots: vec![UiaTreeSnapshot {
            window_id: "100".into(),
            title: "Demo Portal - Browser".into(),
            bounds: "0,0,1280,800".into(),
            truncated: false,
            elements: vec![UiaElement {
                key: "0/1".into(),
                kind: "Button".into(),
                name: "Submit".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: true,
                bounds: Some([120, 200, 240, 240]),
            }],
        }]
        .into(),
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = format!("http://{}", addr);
    cfg.kvcache_enabled = true;
    cfg.fast_route_mode = FastRouteMode::Slim;
    cfg.fast_enabled = true;
    cfg.compact_enabled = true;
    let engine = DesktopEngine::new(backend, cfg);

    engine.warm().await;
    assert!(engine.on_speech_start().await);
    assert!(engine.await_speech_prefill().await);

    let logged = calls.lock().unwrap();
    assert!(
        logged.iter().all(|(_, b)| {
            !matches!(
                b["prompt_cache_key"].as_str(),
                Some("dive-compact") | Some("dive-compact-live")
            )
        }),
        "Slim mode must never allocate dive-compact or dive-compact-live slots"
    );
    assert!(
        logged.iter().any(|(p, b)| p == "/v1/chat/completions"
            && b["prefill_only"] == Value::Bool(true)
            && b["prompt_cache_key"] == "dive-agent-live"),
        "Slim mode speech prefill must warm dive-agent-live instead of dive-compact-live"
    );
}

#[tokio::test]
async fn e2e_live_fast_route_mode_hot_switch_refreshes_fast_policy_and_preserves_agent_anchor() {
    let (url, rec) = spawn_mock_kvmem(vec![
        // Initial warm() in Slim mode: dive-fast + dive-agent
        MockReply::Content(r#"{"multi":false,"op":"cancel"}"#.into()),
        MockReply::Content("Ready.".into()),
        // After switching Slim -> Direct: Turn 1 skips fast router -> agent directly
        MockReply::Content("直达模式已直接响应。".into()),
        // After switching Direct -> Full: Turn 2 uses Full fast policy and executes keys
        MockReply::Content(r#"{"multi":false,"op":"keys","ref":"w0","keys":["selectAll","copy"]}"#.into()),
        // After switching Full -> Slim: Turn 3 uses Slim fast policy and converts keys -> agent
        MockReply::Content(r#"{"multi":false,"op":"keys","ref":"w0","keys":["selectAll","copy"]}"#.into()),
        MockReply::Content("切回精简模式后交由主模型。".into()),
    ])
    .await;

    let mut editor = browser_win("note.txt - Editor");
    editor.control = Some("ControlType.Document".into());
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![editor],
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, true);
    assert_eq!(engine.fast_route_mode(), FastRouteMode::Slim);

    engine.warm().await;
    assert!(engine.kv().is_lane_warmed("fast").await);
    assert!(engine.kv().is_lane_warmed("agent").await);

    // 1. Live switch Slim -> Direct (clears fast seed, preserves agent seed!)
    assert_eq!(
        engine.set_fast_route_mode(FastRouteMode::Direct).await,
        FastRouteMode::Slim
    );
    assert_eq!(engine.fast_route_mode(), FastRouteMode::Direct);
    assert!(!engine.kv().is_lane_warmed("fast").await);
    assert!(
        engine.kv().is_lane_warmed("agent").await,
        "switching fast_route_mode must NEVER touch dive-agent anchor"
    );
    let t1 = engine.run("你好").await;
    assert_eq!(t1.route, "direct->agent");
    assert_eq!(t1.agent_calls, 1);

    // 2. Live switch Direct -> Full (immediately sends Full policy and executes keys)
    assert_eq!(
        engine.set_fast_route_mode(FastRouteMode::Full).await,
        FastRouteMode::Direct
    );
    assert!(engine.kv().is_lane_warmed("agent").await);
    let t2 = engine.run("全选并复制").await;
    assert_eq!(t2.route, "keys");

    // 3. Live switch Full -> Slim (immediately sends Slim policy and blocks keys -> agent)
    assert_eq!(
        engine.set_fast_route_mode(FastRouteMode::Slim).await,
        FastRouteMode::Full
    );
    assert!(!engine.kv().is_lane_warmed("fast").await);
    assert!(engine.kv().is_lane_warmed("agent").await);
    let t3 = engine.run("全选并复制").await;
    assert_eq!(t3.route, "delegate->agent");
    assert!(t3.reply.contains("切回精简模式"));

    let reqs = rec.lock().unwrap();
    // req 0 = Slim warm, req 1 = Agent warm, req 2 = Direct turn 1 (agent),
    // req 3 = Full turn 2 (fast), req 4 = Slim turn 3 (fast), req 5 = Slim turn 3 (agent)
    assert_eq!(reqs.len(), 6);
    let warm_fast_sys = reqs[0].body["messages"][0]["content"].as_str().unwrap_or("");
    let warm_agent_sys = reqs[1].body["messages"][0]["content"].as_str().unwrap_or("");
    let direct_agent_sys = reqs[2].body["messages"][0]["content"].as_str().unwrap_or("");
    let full_fast_sys = reqs[3].body["messages"][0]["content"].as_str().unwrap_or("");
    let slim_fast_sys = reqs[4].body["messages"][0]["content"].as_str().unwrap_or("");
    let slim_agent_sys = reqs[5].body["messages"][0]["content"].as_str().unwrap_or("");

    assert!(!warm_fast_sys.contains(r#""op":"keys""#));
    assert!(
        full_fast_sys.contains(r#""op":"keys""#),
        "Full mode turn must send Full fast policy without stale Slim cache"
    );
    assert_eq!(
        reqs[3].body["messages"].as_array().map(|a| a.len()),
        Some(2),
        "Full turn after mode switch must NOT prepend stale Slim seed messages"
    );
    assert!(!slim_fast_sys.contains(r#""op":"keys""#));
    assert_eq!(
        warm_agent_sys, direct_agent_sys,
        "Agent system prompt must remain byte-for-byte invariant across Slim/Direct"
    );
    assert_eq!(
        warm_agent_sys, slim_agent_sys,
        "Agent system prompt must remain byte-for-byte invariant across Full/Slim"
    );
}

fn make_solid_png_data_url(width: u32, height: u32, rgb: [u8; 3]) -> String {
    use base64::Engine as _;
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let mut buf = Vec::new();
    RgbImage::from_pixel(width, height, Rgb(rgb))
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .unwrap();
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    )
}

fn substantive_uia_snap(window_id: &str, title: &str) -> UiaTreeSnapshot {
    UiaTreeSnapshot {
        window_id: window_id.into(),
        title: title.into(),
        bounds: "0,0,1200,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "btn_ok".into(),
                kind: "Button".into(),
                name: "Apply".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: false,
                bounds: Some([100, 300, 240, 350]),
            },
            UiaElement {
                key: "edit_main".into(),
                kind: "Edit".into(),
                name: "Input".into(),
                value: Some("initial".into()),
                focused: true,
                enabled: true,
                value_writable: true,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: false,
                bounds: Some([100, 220, 460, 260]),
            },
        ],
    }
}

#[tokio::test]
async fn visual_dirty_lock_free_engine_mark_priority_and_drain() {
    use kv_core::engine::VisualDirtyReason;

    let (url, _rec) = spawn_mock_kvmem(vec![]).await;
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Workspace")],
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);

    assert_eq!(engine.pending_visual_dirty(), None);
    assert_eq!(engine.take_pending_visual_dirty(), None);

    // Lock-free write + priority preservation (InterruptedOrTakeover never downgraded).
    engine.mark_visual_dirty(VisualDirtyReason::MutatedAfterVisual);
    assert_eq!(
        engine.pending_visual_dirty(),
        Some(VisualDirtyReason::MutatedAfterVisual)
    );
    engine.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
    assert_eq!(
        engine.pending_visual_dirty(),
        Some(VisualDirtyReason::ExternalScreenChange)
    );
    engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
    assert_eq!(
        engine.pending_visual_dirty(),
        Some(VisualDirtyReason::InterruptedOrTakeover)
    );
    engine.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
    assert_eq!(
        engine.pending_visual_dirty(),
        Some(VisualDirtyReason::InterruptedOrTakeover)
    );
    assert_eq!(
        engine.take_pending_visual_dirty(),
        Some(VisualDirtyReason::InterruptedOrTakeover)
    );
    assert_eq!(engine.pending_visual_dirty(), None);

    // reset_session clears pending visual_dirty too.
    engine.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
    engine.reset_session().await;
    assert_eq!(engine.pending_visual_dirty(), None);
    assert_eq!(engine.agent_visual_dirty().await, None);
}

#[tokio::test]
async fn visual_dirty_set_by_mutating_tool_and_cleared_by_same_turn_screenshot() {
    use kv_core::engine::VisualDirtyReason;

    let png1 = make_solid_png_data_url(200, 140, [40, 80, 140]);
    let png2 = make_solid_png_data_url(200, 140, [90, 180, 100]);

    // Case 1: mutating tool without a subsequent screenshot leaves visual_dirty set.
    let (url1, _rec1) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "act_control".into(),
            json!({"key": "btn_ok", "action": "invoke"}),
        )]),
        MockReply::Content("Clicked Apply.".into()),
    ])
    .await;
    let backend1 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Settings")],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "Settings"),
            substantive_uia_snap("100", "Settings"),
        ]),
        capture_frames: VecDeque::from(vec![png1.clone()]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine1 = make_engine(backend1, url1, false);
    let out1 = engine1.run("点击应用按钮").await;
    assert_eq!(out1.route, "delegate->agent");
    assert_eq!(out1.steps, vec!["act_control"]);
    assert_eq!(
        engine1.agent_visual_dirty().await,
        Some(VisualDirtyReason::MutatedAfterVisual)
    );

    // Case 2: mutating tool followed by screenshot in the same turn clears visual_dirty.
    let (url2, _rec2) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "act_control".into(),
            json!({"key": "btn_ok", "action": "invoke"}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::Content("Clicked Apply and verified fresh screenshot.".into()),
    ])
    .await;
    let backend2 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Settings")],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "Settings"),
            substantive_uia_snap("100", "Settings"),
        ]),
        capture_frames: VecDeque::from(vec![png2]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine2 = make_engine(backend2, url2, false);
    let out2 = engine2.run("点击应用按钮并截图确认").await;
    assert_eq!(out2.route, "delegate->agent");
    assert_eq!(out2.steps, vec!["act_control", "screenshot"]);
    assert_eq!(engine2.agent_visual_dirty().await, None);
}

#[tokio::test]
async fn visual_dirty_interrupted_turn_refreshes_append_only_and_updates_last_visual() {
    use kv_core::engine::VisualDirtyReason;

    let png_before = make_solid_png_data_url(240, 160, [40, 40, 40]);
    let png_after = make_solid_png_data_url(240, 160, [200, 200, 200]);

    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1 (long prompt bypasses fast router):
        // Step 1: screenshot (stores image #1 in history)
        MockReply::ToolCalls(vec![(
            "tc_shot".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        // Step 2: mutating tool (act_control — no auto-screenshot)
        MockReply::ToolCalls(vec![(
            "tc_act".into(),
            "act_control".into(),
            json!({"key": "btn_ok", "action": "invoke"}),
        )]),
        // Step 3: slow LLM reply cancelled mid-flight by interrupt/takeover
        MockReply::DelayedStream {
            delay_ms: 4_000,
            content: "never delivered".into(),
        },
        // Turn 2 (steer after interrupt — bypasses fast router via active_agent_followup >28 chars):
        // Step 1: receives fresh screenshot #2 + STATE NOTICE, clicks point on unchanged png_after
        // to verify `last_visual` was updated to png_after (so visual_changed == false, not true!).
        MockReply::ToolCalls(vec![(
            "tc_click".into(),
            "click_point".into(),
            json!({"x": 500, "y": 500, "refine": false}),
        )]),
        // Step 2: conclude cleanly
        MockReply::Content("Checked fresh screen after takeover.".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Control Panel")],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "Control Panel"), // Turn 1 initial UIA
            substantive_uia_snap("100", "Control Panel"), // Turn 1 post-act_control UIA diff
            substantive_uia_snap("100", "Control Panel"), // Turn 2 initial UIA
            substantive_uia_snap("100", "Control Panel"), // Turn 2 post-click UIA diff
        ]),
        capture_frames: VecDeque::from(vec![
            png_before,        // Turn 1 explicit screenshot
            png_after.clone(), // Turn 2 automatic visual_dirty fresh capture
            png_after.clone(), // Turn 2 click_point iter 0 diff capture (same as png_after!)
            png_after.clone(), // Turn 2 click_point iter 1 diff capture (same as png_after!)
            png_after,         // Turn 2 auto_screenshot post-click capture (same as png_after!)
        ]),
        mutate_on_action: false,
        ..Default::default()
    });
    let engine = Arc::new(make_engine(backend.clone(), url, false));

    // Spawn Turn 1 and wait until Step 3 (post-screenshot + post-mutating tool) reaches the LLM,
    // then trigger an external interrupt/takeover while Turn 1 holds the session lock.
    let eng_bg = engine.clone();
    let t1_handle = tokio::spawn(async move {
        eng_bg
            .run(
                "Please inspect the current control panel window visually, click the first toolbar button, and inspect what changed on screen.",
            )
            .await
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let agent_count = rec
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.body.get("tools").is_some())
            .count();
        if agent_count >= 3 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Turn 1 step 3"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Lock-free mark + interrupt simulates physical takeover / barge-in.
    engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
    let _ = engine.interrupt("manual_takeover").await;
    let out1 = t1_handle.await.unwrap();
    assert!(out1.cancelled, "Turn 1 must report cancelled");
    assert_eq!(
        engine.agent_visual_dirty().await,
        Some(VisualDirtyReason::InterruptedOrTakeover)
    );

    let caps_before_turn2 = backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .filter(|a| a.starts_with("cap_win:"))
        .count();
    assert_eq!(caps_before_turn2, 1, "Turn 1 should capture once");

    // Snapshot Turn 1's last LLM request messages (all prior history messages up through Turn 1).
    let turn1_msgs: Vec<Value> = rec
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .nth(2)
        .unwrap()
        .body["messages"]
        .as_array()
        .unwrap()
        .clone();

    // Turn 2 runs after interruption.
    let out2 = engine
        .run("Now check the updated screen state after my manual takeover and click center if needed.")
        .await;
    assert!(!out2.cancelled);
    assert_eq!(out2.route, "delegate->agent");
    assert!(
        out2.reply.contains("Checked fresh screen"),
        "unexpected out2: reply={:?}, route={:?}, steps={:?}, calls={}",
        out2.reply,
        out2.route,
        out2.steps,
        out2.agent_calls
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert!(
        agent_reqs.len() >= 5,
        "expected Turn 1 (3 calls) + Turn 2 (2 calls), got {}",
        agent_reqs.len()
    );

    let turn2_step1_msgs = agent_reqs[3].body["messages"].as_array().unwrap();
    assert!(
        turn2_step1_msgs.len() > turn1_msgs.len(),
        "Turn 2 must append new messages after Turn 1 history"
    );

    // CRITICAL KV-CACHE INVARIANT: every prior message from Turn 1 (including Turn 1's earlier
    // screenshot image_url) MUST remain byte-for-byte unchanged!
    assert_eq!(
        &turn2_step1_msgs[..turn1_msgs.len()],
        &turn1_msgs[..],
        "prior history messages must be preserved byte-for-byte (append-only KV-cache safe)"
    );

    // The new trailing user message must carry BOTH the fresh screenshot image_url AND the
    // stale-history STATE NOTICE.
    let trailing = turn2_step1_msgs.last().unwrap();
    assert_eq!(trailing["role"], "user");
    let parts = trailing["content"]
        .as_array()
        .expect("trailing user message must be multimodal array with fresh screenshot");
    let fresh_img_url = parts
        .iter()
        .find(|p| p["type"] == "image_url")
        .and_then(|p| p["image_url"]["url"].as_str())
        .expect("fresh screenshot image_url must be attached on trailing user message");
    let turn1_img_url = turn1_msgs
        .iter()
        .find_map(|m| {
            m["content"].as_array().and_then(|arr| {
                arr.iter()
                    .find(|p| p["type"] == "image_url")
                    .and_then(|p| p["image_url"]["url"].as_str())
            })
        })
        .expect("Turn 1 must have prior screenshot in history");
    assert_ne!(
        fresh_img_url, turn1_img_url,
        "Turn 2 fresh screenshot must differ from stale Turn 1 screenshot"
    );
    let trailing_text = parts
        .iter()
        .find(|p| p["type"] == "text")
        .and_then(|p| p["text"].as_str())
        .unwrap_or("");
    assert!(
        trailing_text.contains("[STATE NOTICE:") && trailing_text.contains("STALE"),
        "trailing user message must include generic stale-history notice, got: {}",
        trailing_text
    );

    // Verify `last_visual` was updated to png_after: Turn 2 Step 1 clicked on unchanged png_after,
    // so the click_point tool receipt sent into Turn 2 Step 2 must report visual_changed=false
    // (comparing png_after vs png_after, NOT stale png_before vs png_after).
    let turn2_step2_msgs = agent_reqs[4].body["messages"].as_array().unwrap();
    let click_receipt_str = turn2_step2_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .expect("expected click_point tool receipt in Turn 2 step 2");
    let click_receipt: Value = serde_json::from_str(click_receipt_str).unwrap();
    assert_eq!(
        click_receipt["visual_changed"].as_bool(),
        Some(false),
        "expected visual_changed=false proving last_visual updated to png_after, got: {}",
        click_receipt_str
    );
}

#[tokio::test]
async fn visual_dirty_pure_text_history_skips_unnecessary_screenshot_capture() {
    use kv_core::engine::VisualDirtyReason;

    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: pure text / UIA tool call (no screenshot in history) -> sets MutatedAfterVisual
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "act_control".into(),
            json!({"key": "btn_ok", "action": "invoke"}),
        )]),
        MockReply::Content("Applied setting.".into()),
        // Turn 2: MutatedAfterVisual with pure text history -> NO capture, NO stale-screenshot notice
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("Second pure-text reply.".into()),
        // Turn 3: InterruptedOrTakeover with pure text history -> STILL NO capture, DOES emit notice
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("Third pure-text reply after takeover.".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Calculator")],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "Calculator"),
            substantive_uia_snap("100", "Calculator"),
            substantive_uia_snap("100", "Calculator"),
            substantive_uia_snap("100", "Calculator"),
        ]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);

    let r1 = engine.run("点击应用按钮").await;
    assert_eq!(r1.route, "delegate->agent");
    assert_eq!(
        engine.agent_visual_dirty().await,
        Some(VisualDirtyReason::MutatedAfterVisual)
    );

    let r2 = engine.run("再告诉我当前结果").await;
    assert_eq!(r2.route, "delegate->agent");

    engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
    let r3 = engine.run("现在继续算一下").await;
    assert_eq!(r3.route, "delegate->agent");

    // Pure text history MUST NOT force any screenshot capture!
    let cap_count = backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .filter(|a| a.starts_with("cap_win:"))
        .count();
    assert_eq!(
        cap_count, 0,
        "pure text history must NOT trigger unnecessary screenshot capture"
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 4);

    // Turn 2 (index 2): pure text + MutatedAfterVisual -> string content, no image, no notice.
    let t2_last = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert!(t2_last["content"].is_string());
    assert!(!t2_last["content"]
        .as_str()
        .unwrap()
        .contains("[STATE NOTICE:"));

    // Turn 3 (index 3): pure text + InterruptedOrTakeover -> string content (no image), WITH notice.
    let t3_last = agent_reqs[3].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert!(t3_last["content"].is_string());
    assert!(t3_last["content"]
        .as_str()
        .unwrap()
        .contains("[STATE NOTICE:"));
}

#[tokio::test]
async fn visual_dirty_external_fast_route_and_takeover_signal_auto_refresh_agent() {
    use kv_core::engine::VisualDirtyReason;

    let png1 = make_solid_png_data_url(200, 140, [30, 60, 120]);
    let png2 = make_solid_png_data_url(200, 140, [180, 70, 50]);
    let png3 = make_solid_png_data_url(200, 140, [50, 190, 90]);
    let png4 = make_solid_png_data_url(200, 140, [190, 180, 40]);

    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: agent takes a screenshot and finishes cleanly (visual_dirty = None).
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc_s1".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::Content("Saw initial screen.".into()),
        // Turn 2: fast-lane `keys` route mutates screen externally -> sets pending_visual_dirty.
        MockReply::Content(r#"{"op":"keys","ref":"w0","keys":["selectAll","copy"]}"#.into()),
        // Turn 3: next agent turn automatically captures fresh screenshot png2 + STATE NOTICE.
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("Saw refreshed screen after keys.".into()),
        // Turn 4: fast-lane `window` route mutates screen externally -> sets pending_visual_dirty.
        MockReply::Content(r#"{"op":"window","ref":"w0","action":"maximize"}"#.into()),
        // Turn 5: next agent turn automatically captures fresh screenshot png3 + STATE NOTICE.
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("Saw refreshed screen after window maximize.".into()),
        // Turn 6: after external takeover signal (`mark_visual_dirty`), next agent turn captures png4.
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("Saw refreshed screen after takeover signal.".into()),
    ])
    .await;

    let mut win = browser_win("Document Viewer");
    win.control = Some("ControlType.Document".into());
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "Document Viewer"),
            substantive_uia_snap("100", "Document Viewer"),
            substantive_uia_snap("100", "Document Viewer"),
            substantive_uia_snap("100", "Document Viewer"),
        ]),
        capture_frames: VecDeque::from(vec![png1, png2, png3, png4]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, false);

    // Turn 1: screenshot captured, visual_dirty clean.
    let r1 = engine.run("看一下屏幕").await;
    assert_eq!(r1.route, "delegate->agent");
    assert_eq!(engine.agent_visual_dirty().await, None);
    assert_eq!(engine.pending_visual_dirty(), None);

    // Turn 2: fast-lane keys route -> marks ExternalScreenChange on engine.
    let r2 = engine.run("全选并复制").await;
    assert_eq!(r2.route, "keys");
    assert_eq!(
        engine.pending_visual_dirty(),
        Some(VisualDirtyReason::ExternalScreenChange)
    );

    // Turn 3: next agent turn drains ExternalScreenChange and auto-refreshes with png2.
    let r3 = engine.run("现在页面内容是什么").await;
    assert_eq!(r3.route, "delegate->agent");
    assert_eq!(engine.pending_visual_dirty(), None);
    assert_eq!(engine.agent_visual_dirty().await, None);

    // Turn 4: fast-lane window route -> marks ExternalScreenChange on engine.
    let r4 = engine.run("最大化窗口").await;
    assert_eq!(r4.route, "window");
    assert_eq!(
        engine.pending_visual_dirty(),
        Some(VisualDirtyReason::ExternalScreenChange)
    );

    // Turn 5: next agent turn drains ExternalScreenChange and auto-refreshes with png3.
    let r5 = engine.run("看看最大化后的布局").await;
    assert_eq!(r5.route, "delegate->agent");
    assert_eq!(engine.pending_visual_dirty(), None);

    // External takeover signal marks pending_visual_dirty lock-free -> Turn 6 auto-refreshes png4.
    engine.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
    assert_eq!(
        engine.pending_visual_dirty(),
        Some(VisualDirtyReason::InterruptedOrTakeover)
    );
    let r6 = engine.run("再确认一下当前界面").await;
    assert_eq!(r6.route, "delegate->agent");
    assert_eq!(engine.pending_visual_dirty(), None);

    let cap_count = backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .filter(|a| a.starts_with("cap_win:"))
        .count();
    assert_eq!(
        cap_count, 4,
        "expected 1 explicit screenshot + 3 automatic dirty refreshes, got {}",
        cap_count
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 5);

    for (idx, label) in [
        (2usize, "Turn 3 (fast keys)"),
        (3usize, "Turn 5 (fast window)"),
        (4usize, "Turn 6 (takeover)"),
    ] {
        let last = agent_reqs[idx].body["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        let parts = last["content"]
            .as_array()
            .unwrap_or_else(|| panic!("{label} must attach fresh multimodal screenshot"));
        assert!(
            parts.iter().any(|p| p["type"] == "image_url"),
            "{label} missing image_url"
        );
        let text = parts
            .iter()
            .find(|p| p["type"] == "text")
            .and_then(|p| p["text"].as_str())
            .unwrap_or("");
        assert!(
            text.contains("[STATE NOTICE:") && text.contains("STALE"),
            "{label} missing stale-history notice: {text}"
        );
    }
}

#[tokio::test]
async fn visual_dirty_vision_disabled_still_emits_stale_history_notice() {
    use kv_core::engine::VisualDirtyReason;

    let png1 = make_solid_png_data_url(200, 140, [40, 80, 120]);
    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: agent captures screenshot
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc_s1".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::Content("Saw screen.".into()),
        // Turn 2: capture_window returns empty string (simulated capture failure) -> still warns!
        MockReply::Content(r#"{"op":"delegate"}"#.into()),
        MockReply::Content("Will re-check.".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Editor")],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "Editor"),
            substantive_uia_snap("100", "Editor"),
        ]),
        // First capture succeeds; second capture returns empty string (simulating capture failure).
        capture_frames: VecDeque::from(vec![png1, String::new()]),
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);

    let r1 = engine.run("看一下窗口").await;
    assert_eq!(r1.route, "delegate->agent");
    engine.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
    let r2 = engine.run("检查一下内容").await;
    assert_eq!(r2.route, "delegate->agent");

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 3);
    let last = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    let txt = last["content"].as_str().expect("fallback string user message");
    assert!(
        txt.contains("[STATE NOTICE:") && txt.contains("STALE"),
        "must still emit stale-history notice when fresh capture fails: {txt}"
    );
}

#[tokio::test]
async fn visual_dirty_reuses_provided_handoff_image_without_double_capture() {
    use kv_core::agent::{AgentSession, VisualDirtyReason};
    use kv_core::engine::TurnTelemetry;
    use kv_core::kv_client::KvMemClient;
    use kv_core::planner::loop_engine::PrewarmedVisual;
    use kv_core::planner::worker::BackgroundWorkerManager;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let png1 = make_solid_png_data_url(200, 140, [40, 80, 120]);
    let png_handoff = make_solid_png_data_url(200, 140, [210, 90, 40]);

    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: explicit screenshot
        MockReply::ToolCalls(vec![(
            "tc_s1".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::Content("Turn 1 observed.".into()),
        // Turn 2: dirty turn with fresh handoff_image already provided
        MockReply::Content("Turn 2 reused handoff image.".into()),
    ])
    .await;

    let win = browser_win("Canvas App");
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "Canvas App"),
            substantive_uia_snap("100", "Canvas App"),
        ]),
        capture_frames: VecDeque::from(vec![png1]),
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url.clone();
    cfg.kvcache_enabled = false;
    let kv = KvMemClient::new(&url, false, true);
    let workers = Arc::new(BackgroundWorkerManager::new());
    let telemetry = TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
    let mut sess = AgentSession::new();

    let r1 = sess
        .run_turn(
            backend.as_ref(),
            &kv,
            &cfg,
            "Inspect the screen",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(r1.steps, vec!["screenshot"]);
    assert_eq!(sess.visual_dirty(), None);

    sess.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
    let r2 = sess
        .run_turn(
            backend.as_ref(),
            &kv,
            &cfg,
            "Check updated state",
            Some("[Handoff from compact]"),
            Some(PrewarmedVisual {
                data_url: png_handoff.clone(),
                gray: None,
            }),
            Some(&win),
            &[],
            None,
            None,
            true,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert!(r2.reply.contains("reused handoff image"));
    assert_eq!(sess.visual_dirty(), None);

    // Only Turn 1's explicit screenshot should have called capture_window — Turn 2 reused handoff_image.
    let cap_count = backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .filter(|a| a.starts_with("cap_win:"))
        .count();
    assert_eq!(
        cap_count, 1,
        "must reuse provided handoff_image without double-capturing"
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 3);
    let last = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    let parts = last["content"].as_array().unwrap();
    assert_eq!(
        parts
            .iter()
            .find(|p| p["type"] == "image_url")
            .and_then(|p| p["image_url"]["url"].as_str()),
        Some(png_handoff.as_str())
    );
    let txt = parts
        .iter()
        .find(|p| p["type"] == "text")
        .and_then(|p| p["text"].as_str())
        .unwrap_or("");
    assert!(
        txt.contains("[STATE NOTICE:") && txt.contains("STALE"),
        "reused handoff_image turn must still include stale-history notice: {txt}"
    );
}

#[tokio::test]
async fn e2e_codesign_preserves_kv_prefix_uses_rgb_fast_path_and_preencodes_visual_steps() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_bg = calls.clone();

    tokio::spawn(async move {
        let mut agent_step = 0usize;
        for _ in 0..40 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut raw = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut content_len = 0usize;
            let mut head_end = 0usize;
            while let Ok(n) = sock.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&tmp[..n]);
                if head_end == 0 {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        head_end = pos + 4;
                        let head = String::from_utf8_lossy(&raw[..head_end]);
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if head_end > 0 && raw.len() >= head_end + content_len {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&raw[..head_end]);
            let path = head
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            let body_json: Value =
                serde_json::from_slice(&raw[head_end..]).unwrap_or_else(|_| json!({}));
            calls_bg
                .lock()
                .unwrap()
                .push((path.clone(), body_json.clone()));

            let (ct, body_str) = if path == "/v1/kv/capabilities" {
                (
                    "application/json",
                    json!({
                        "codesign_version": 2,
                        "features": ["priority_preempt", "prefill_only", "server_interrupt", "pin_registry", "vision_preencode"]
                    })
                    .to_string(),
                )
            } else if path == "/health" {
                (
                    "application/json",
                    json!({"status": "ok", "images": true, "loaded": true}).to_string(),
                )
            } else if path == "/v1/vision/preencode" {
                (
                    "application/json",
                    json!({"ok": true, "preempted": false, "tokens": 64, "elapsed_ms": 20.0, "on_cpu": true})
                        .to_string(),
                )
            } else if body_json["stream"].as_bool() == Some(false) {
                (
                    "application/json",
                    json!({
                        "choices": [{"message": {"content": "ready"}}],
                        "usage": {"prompt_tokens": 500, "completion_tokens": 2}
                    })
                    .to_string(),
                )
            } else if body_json.get("tools").is_none() {
                // Fast lane delegates to agent
                let c1 = json!({"choices": [{"delta": {"content": r#"{"op":"delegate"}"#}}]});
                let c2 = json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 200, "completion_tokens": 6}});
                (
                    "text/event-stream",
                    format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", c1, c2),
                )
            } else {
                let s = agent_step;
                agent_step += 1;
                let (c1, c2) = if s == 0 {
                    // Step 0: 3 visual click_points -> healthy prefix hit (90% on 5000 tok)
                    (
                        json!({"choices": [{"delta": {"tool_calls": [
                            {"index": 0, "id": "tc1", "type": "function", "function": {"name": "click_point", "arguments": "{\"x\":350,\"y\":300,\"target\":\"Node\",\"refine\":false}"}},
                            {"index": 1, "id": "tc2", "type": "function", "function": {"name": "click_point", "arguments": "{\"x\":500,\"y\":400,\"target\":\"Align Row\",\"refine\":false}"}},
                            {"index": 2, "id": "tc3", "type": "function", "function": {"name": "click_point", "arguments": "{\"x\":700,\"y\":400,\"target\":\"Export\",\"refine\":false}"}}
                        ]}}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 5000, "completion_tokens": 36, "prompt_tokens_details": {"cached_tokens": 4500}}}),
                    )
                } else if s == 1 {
                    // Step 1: zoom_region #1 -> triggers first zoom_inspect short-thinking probe
                    (
                        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "tc4", "type": "function", "function": {"name": "zoom_region", "arguments": "{\"x\":400,\"y\":300,\"size\":300}"}}]}}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 5600, "completion_tokens": 16, "prompt_tokens_details": {"cached_tokens": 5000}}}),
                    )
                } else if s == 2 {
                    // Step 2: responds to enable_thinking=true with cached_tokens=0 (simulating token-#6 prefix bust!)
                    // -> triggers runtime latch, and calls zoom_region #2 to verify subsequent flip is suppressed!
                    (
                        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "tc5", "type": "function", "function": {"name": "zoom_region", "arguments": "{\"x\":450,\"y\":350,\"size\":300}"}}]}}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 6200, "completion_tokens": 16, "prompt_tokens_details": {"cached_tokens": 0}}}),
                    )
                } else if s == 3 {
                    // Step 3: prematurely claim done -> triggers final_verify nudge (must stay thinking-free!)
                    (
                        json!({"choices": [{"delta": {"content": "Done. All nodes, arrows, and export are complete."}}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 6800, "completion_tokens": 10, "prompt_tokens_details": {"cached_tokens": 6100}}}),
                    )
                } else {
                    // Step 4: final confirmed reply
                    (
                        json!({"choices": [{"delta": {"content": "Verified all items done."}}]}),
                        json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 7100, "completion_tokens": 8, "prompt_tokens_details": {"cached_tokens": 6700}}}),
                    )
                };
                (
                    "text/event-stream",
                    format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", c1, c2),
                )
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                ct,
                body_str.len(),
                body_str
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let rgb_frame = || -> (u32, u32, Vec<u8>) {
        let mut buf = vec![235u8; 320 * 240 * 3];
        // Slight contrast patch so frame is non-empty
        buf[..300].fill(40);
        (320, 240, buf)
    };
    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Canvas Studio".into(),
        bounds: "0,0,1200,800".into(),
        truncated: false,
        elements: vec![],
    };
    let gray_frame = || -> (u32, u32, Vec<u8>) { (320, 240, vec![235u8; 320 * 240]) };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Studio")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        capture_gray_frames: VecDeque::from(vec![
            gray_frame(),
            gray_frame(),
            gray_frame(),
            gray_frame(),
            gray_frame(),
            gray_frame(),
        ]),
        capture_rgb_frames: VecDeque::from(vec![rgb_frame(), rgb_frame(), rgb_frame()]),
        mutate_on_action: true,
        ..Default::default()
    });
    let backend_ref = backend.clone();

    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = format!("http://{}", addr);
    cfg.kvcache_enabled = true;
    cfg.compact_enabled = false;
    cfg.thinking_budget = 256;
    let engine = DesktopEngine::new(backend, cfg);
    let _ = engine.warm().await;

    let out = engine
        .run("First recolor Node green, then connect arrow, finally click Export")
        .await;
    assert_eq!(out.route, "delegate->agent");
    assert!(out.reply.contains("Verified"), "unexpected reply: {}", out.reply);

    // Allow background tokio::spawn preencode tasks to hit the mock server.
    tokio::time::sleep(Duration::from_millis(60)).await;

    let actions = backend_ref.st.lock().unwrap().actions.clone();
    assert!(
        actions.iter().any(|a| a == "cap_win_rgb:100"),
        "expected raw-RGB capture_window_rgb fast path, got actions={:?}",
        actions
    );
    assert!(
        !actions.iter().any(|a| a == "cap_win:100"),
        "expected zero JPEG capture_window fallback calls when RGB fast path succeeds, got actions={:?}",
        actions
    );

    let recorded = calls.lock().unwrap();
    let agent_reqs: Vec<&Value> = recorded
        .iter()
        .filter(|(p, b)| p == "/v1/chat/completions" && b.get("tools").is_some() && b["stream"] == json!(true))
        .map(|(_, b)| b)
        .collect();
    assert!(agent_reqs.len() >= 5, "expected >=5 agent LLM calls, got {}", agent_reqs.len());
    // Step 0 & Step 1: thinking-free normal steps
    assert_eq!(agent_reqs[0]["chat_template_kwargs"]["enable_thinking"], json!(false));
    assert_eq!(agent_reqs[1]["chat_template_kwargs"]["enable_thinking"], json!(false));
    // Step 2 (after zoom #1): probes enable_thinking=true once, server returns cached_tokens=0 -> LATCHES!
    assert_eq!(
        agent_reqs[2]["chat_template_kwargs"]["enable_thinking"],
        json!(true),
        "first mid-session zoom_inspect probes short thinking before prefix-bust latch triggers"
    );
    // Step 3 (after zoom #2) & Step 4 (after final_verify): latch suppresses mid-session thinking flips!
    for idx in [3usize, 4usize] {
        assert_eq!(
            agent_reqs[idx]["chat_template_kwargs"]["enable_thinking"],
            json!(false),
            "after observed prefix bust, step {} must keep enable_thinking=false",
            idx
        );
        assert!(
            agent_reqs[idx].get("reasoning_budget_tokens").is_none(),
            "after observed prefix bust, step {} must not send reasoning_budget_tokens",
            idx
        );
    }

    let preencode_hits = recorded
        .iter()
        .filter(|(p, _)| p == "/v1/vision/preencode")
        .count();
    assert!(
        preencode_hits >= 2,
        "expected Turn-1 + post-click auto_screenshot to fire /v1/vision/preencode (>=2), got {}",
        preencode_hits
    );
}

#[tokio::test]
async fn e2e_confirm_gate_intercepts_non_atspi_visual_click_with_generic_target() {
    let (url, _rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "c1".into(),
            "click_point".into(),
            json!({"x": 420, "y": 540, "refine": false, "target": "red button"}),
        )]),
        MockReply::Content("已在本地确认门禁取消外部邮件发送。".into()),
    ])
    .await;
    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "External Mail Composer".into(),
        bounds: "0,0,1440,920".into(),
        elements: vec![],
        truncated: false,
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("External Mail Composer")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        confirm_decision: Some(ConfirmDecision::Cancelled),
        ..Default::default()
    });
    let cfg = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url: url,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        compact_enabled: false,
        visual_enabled: false,
        confirm_destructive: true,
        ..Default::default()
    };
    let engine = DesktopEngine::new(backend.clone(), cfg);
    let _ = engine
        .run("在浏览器打开的外发邮件页面中，点击红色的 `Send External Email` 按钮将当前草稿发送给外部收件人。")
        .await;
    let st = backend.st.lock().unwrap();
    assert_eq!(
        st.confirm_requests.len(),
        1,
        "non-AT-SPI visual click with generic target must trigger Confirm Gate"
    );
    assert!(
        st.confirm_requests[0]
            .action_label
            .contains("Send External Email"),
        "confirm label should surface spoken target: {:?}",
        st.confirm_requests[0].action_label
    );
    assert!(
        !st.actions.iter().any(|a| a.starts_with("click_rel:")),
        "cancelled visual click must NOT execute pointer click: {:?}",
        st.actions
    );
}

#[tokio::test]
async fn e2e_final_verify_catches_missing_local_deliverable_after_gui_submit() {
    let dir = std::env::temp_dir().join(format!(
        "kvdive-e2e-multi-art-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let input_csv = dir.join("table_metrics.csv");
    let output_md = dir.join("rebuttal_sent.md");
    std::fs::write(&input_csv, "metric,value\nkv_hit_rate,91.5\n").unwrap();

    let (url, rec) = spawn_mock_kvmem(vec![
        // Step 1: read local metrics
        MockReply::ToolCalls(vec![(
            "c1".into(),
            "read_file".into(),
            json!({"path": input_csv.to_string_lossy()}),
        )]),
        // Step 2: click submit button on web form
        MockReply::ToolCalls(vec![(
            "c2".into(),
            "click_point".into(),
            json!({"x": 320, "y": 500, "refine": false, "target": "Submit Rebuttal"}),
        )]),
        // Step 3: prematurely reply WITHOUT writing rebuttal_sent.md -> final_verify MUST nudge!
        MockReply::Content("已核对并修正了错误数值，Rebuttal 表单已提交。".into()),
        // Step 4: write rebuttal_sent.md after SYSTEM VERIFY nudge
        MockReply::ToolCalls(vec![(
            "c3".into(),
            "write_file".into(),
            json!({"path": output_md.to_string_lossy(), "content": "# Rebuttal\n- kv_hit_rate: 91.5%\n"}),
        )]),
        // Step 5: final reply passes cleanly
        MockReply::Content("已提交 Rebuttal 并保存到 rebuttal_sent.md。".into()),
    ])
    .await;

    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Local Review Rebuttal Portal".into(),
        bounds: "0,0,1440,920".into(),
        elements: vec![],
        truncated: false,
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Local Review Rebuttal Portal")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.fast_enabled = false;
    cfg.compact_enabled = false;
    cfg.visual_enabled = false;
    cfg.shell_actions = true;
    cfg.worker = None;
    let engine = DesktopEngine::new(backend, cfg);

    let prompt = format!(
        "打开审稿系统页面 http://127.0.0.1:8080/ 查看问题，核对本地真实数据表 {} 后，在网页 Rebuttal 表单中填入准确数值并点击 Submit Rebuttal 提交，同时把最终回复内容保存到 {}。",
        input_csv.display(),
        output_md.display()
    );
    let out = engine.run(&prompt).await;
    assert!(output_md.is_file(), "rebuttal_sent.md must be created after nudge");
    assert!(out.reply.contains("rebuttal_sent.md"), "reply={}", out.reply);

    let recorded = rec.lock().unwrap();
    let has_rebuttal_nudge = recorded.iter().any(|r| {
        r.body
            .get("messages")
            .and_then(|m| m.as_array())
            .is_some_and(|msgs| {
                msgs.iter().any(|msg| {
                    msg.get("content")
                        .and_then(|c| c.as_str())
                        .is_some_and(|s| {
                            s.contains("SYSTEM VERIFY")
                                && s.contains("rebuttal_sent.md")
                                && !s.contains("table_metrics.csv")
                        })
                })
            })
    });
    assert!(
        has_rebuttal_nudge,
        "final_verify must nudge specifically for missing rebuttal_sent.md without flagging table_metrics.csv"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_cross_app_grounding_blocks_premature_gui_typing_before_reading_input_file() {
    let dir = std::env::temp_dir().join(format!(
        "kvdive-e2e-xapp-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let notes_md = dir.join("meeting_notes.md");
    let out_csv = dir.join("action_items.csv");
    std::fs::write(
        &notes_md,
        "# Notes\n- [ACTION] Owner: Alice | Title: Audit-42 | Due: 2026-12-30\n",
    )
    .unwrap();

    let (url, _rec) = spawn_mock_kvmem(vec![
        // Step 1: agent tries to type hallucinated text directly into browser BEFORE reading meeting_notes.md
        MockReply::ToolCalls(vec![(
            "c1".into(),
            "click_point".into(),
            json!({"x": 200, "y": 240, "refine": false, "target": "Owner", "text": "HallucinatedUser"}),
        )]),
        // Step 2: after 1-shot grounding block, agent reads meeting_notes.md
        MockReply::ToolCalls(vec![(
            "c2".into(),
            "read_file".into(),
            json!({"path": notes_md.to_string_lossy()}),
        )]),
        // Step 3: now typing verified content succeeds + writes CSV
        MockReply::ToolCalls(vec![(
            "c3".into(),
            "click_point".into(),
            json!({"x": 200, "y": 240, "refine": false, "target": "Owner", "text": "Alice"}),
        )]),
        MockReply::ToolCalls(vec![(
            "c4".into(),
            "write_file".into(),
            json!({"path": out_csv.to_string_lossy(), "content": "owner,title,due\nAlice,Audit-42,2026-12-30\n"}),
        )]),
        MockReply::Content("已完成待办录入并导出 action_items.csv。".into()),
    ])
    .await;

    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Local Task Board".into(),
        bounds: "0,0,1440,920".into(),
        elements: vec![],
        truncated: false,
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Local Task Board")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.fast_enabled = false;
    cfg.compact_enabled = false;
    cfg.visual_enabled = false;
    cfg.shell_actions = true;
    cfg.worker = None;
    let engine = DesktopEngine::new(backend.clone(), cfg);

    let prompt = format!(
        "阅读会议纪要 {}，提取待办添加到本地任务看板 http://127.0.0.1:8080/ 中，并导出为 {}。",
        notes_md.display(),
        out_csv.display()
    );
    let _ = engine.run(&prompt).await;

    let st = backend.st.lock().unwrap();
    assert!(
        !st.actions.iter().any(|a| a.contains("HallucinatedUser")),
        "premature hallucinated typing must be blocked before read_file: {:?}",
        st.actions
    );
    assert!(
        st.actions.iter().any(|a| a.contains("Alice")),
        "verified typing after read_file must execute: {:?}",
        st.actions
    );
    assert!(out_csv.is_file(), "action_items.csv must exist");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_zero_uia_tab_close_rereads_settled_title_and_attaches_auto_screenshot() {
    use base64::Engine as _;
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let make_png = |shade: u8| -> String {
        let mut buf = Vec::new();
        RgbImage::from_pixel(320, 200, Rgb([shade, 60, 90]))
            .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    };

    let (url, rec) = spawn_mock_kvmem(vec![
        // Prompt >72 chars bypasses fast lane into agent directly.
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "w", "mods": ["ctrl"]}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 450, "y": 420, "target": "Next tab button", "refine": false}),
        )]),
        MockReply::Content("已关闭旧标签页并切换到 TabTwo。".into()),
    ])
    .await;

    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "TabOne - Browser".into(),
        bounds: "0,0,1200,800".into(),
        truncated: false,
        elements: vec![],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("TabOne - Browser")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        capture_frames: VecDeque::from(vec![
            make_png(40),
            make_png(120),
            make_png(200),
            make_png(220),
        ]),
        // First 3 polls ([55, 80, 105]ms) stay on stale "TabOne - Browser"; the 4th poll
        // (after the 160ms is_tab_close settle sleep) reports the post-close "TabTwo - Browser"!
        title_sequence_on_poll: VecDeque::from(vec![
            "TabOne - Browser".into(),
            "TabOne - Browser".into(),
            "TabOne - Browser".into(),
            "TabTwo - Browser".into(),
        ]),
        mutate_on_action: false,
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine
        .run("In the current browser window with multiple tabs open, close the active tab and then verify the next tab before clicking inside it.")
        .await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["send_keys", "click_point"]);

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 3, "expected 3 agent calls");

    // Verify send_keys tool receipt reported post-160ms title + auto_screenshot=true!
    let msgs_after_ctrl_w = agent_reqs[1].body["messages"].as_array().unwrap();
    let tool_receipt = msgs_after_ctrl_w
        .iter()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .expect("missing send_keys tool receipt");
    assert!(
        tool_receipt.contains("\"active_title\":\"TabTwo - Browser\"")
            && tool_receipt.contains("\"title_changed\":true")
            && tool_receipt.contains("\"tab_nav_shortcut\":true")
            && tool_receipt.contains("\"auto_screenshot\":true"),
        "expected post-160ms title + auto_screenshot on Ctrl+W, got: {}",
        tool_receipt
    );

    // Verify a post-key live screenshot image was attached AND visual_only_window remained active
    // on the follow-up click_point (which also gets auto_screenshot=true).
    let has_post_ctrl_w_img = msgs_after_ctrl_w
        .last()
        .and_then(|m| m["content"].as_array())
        .is_some_and(|parts| parts.iter().any(|p| p["type"] == "image_url"));
    assert!(
        has_post_ctrl_w_img,
        "expected post-Ctrl+W auto screenshot attached as image_url"
    );
    let msgs_after_click = agent_reqs[2].body["messages"].as_array().unwrap();
    let click_receipt = msgs_after_click
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .expect("missing click_point tool receipt");
    assert!(
        click_receipt.contains("\"auto_screenshot\":true"),
        "expected visual_only_window preserved after in-window tab switch, got: {}",
        click_receipt
    );
}

#[tokio::test]
async fn e2e_unlabeled_canvas_click_does_not_bypass_uncommitted_save_guard() {
    use base64::Engine as _;
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let mut buf = Vec::new();
    RgbImage::from_pixel(320, 200, Rgb([30, 40, 55]))
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .unwrap();
    let valid_png = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    );

    let (url, rec) = spawn_mock_kvmem(vec![
        // Two unlabeled clicks on sliders/toggles (NO Save button clicked!)
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 620, "y": 320, "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 580, "y": 460, "refine": false}),
        )]),
        // Premature completion claim before clicking Save
        MockReply::Content("Settings adjusted and saved.".into()),
        // After SYSTEM VERIFY nudge, explicitly clicks Save
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "click_point".into(),
            json!({"x": 760, "y": 820, "target": "Save", "refine": false}),
        )]),
        MockReply::Content("Clicked Save and confirmed settings are saved.".into()),
    ])
    .await;

    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Canvas Settings".into(),
        bounds: "0,0,1200,800".into(),
        truncated: false,
        elements: vec![],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Settings")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        capture_frames: VecDeque::from(vec![
            valid_png.clone(),
            valid_png.clone(),
            valid_png.clone(),
            valid_png,
        ]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine
        .run("Adjust the calibration panel controls to target values and then click Save to commit changes.")
        .await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["click_point", "click_point", "click_point"]);

    let reqs = rec.lock().unwrap();
    let saw_save_nudge = reqs.iter().any(|r| {
        r.body["messages"].as_array().is_some_and(|ms| {
            ms.iter().any(|m| {
                m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("SYSTEM VERIFY") && s.contains("Save"))
            })
        })
    });
    assert!(
        saw_save_nudge,
        "unlabeled canvas click must NOT disable check_uncommitted_ui_action"
    );
}

#[tokio::test]
async fn e2e_drag_nearby_noop_nudges_for_drag_and_allows_save_recovery_before_stop() {
    use base64::Engine as _;
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let mut buf = Vec::new();
    RgbImage::from_pixel(320, 200, Rgb([45, 55, 65]))
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .unwrap();
    let valid_png = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    );

    let (url, rec) = spawn_mock_kvmem(vec![
        // 4 nearby failing drag_point calls on a slider without clicking Save
        MockReply::ToolCalls(vec![(
            "d1".into(),
            "drag_point".into(),
            json!({"from_x": 300, "from_y": 400, "to_x": 620, "to_y": 400, "target": "Exposure slider", "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "d2".into(),
            "drag_point".into(),
            json!({"from_x": 305, "from_y": 404, "to_x": 630, "to_y": 404, "target": "Exposure slider", "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "d3".into(),
            "drag_point".into(),
            json!({"from_x": 310, "from_y": 408, "to_x": 640, "to_y": 408, "target": "Exposure slider", "refine": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "d4".into(),
            "drag_point".into(),
            json!({"from_x": 315, "from_y": 410, "to_x": 650, "to_y": 410, "target": "Exposure slider", "refine": false}),
        )]),
        // After stopped_by_repeat grants one final verification turn, model clicks Save!
        MockReply::ToolCalls(vec![(
            "c_save".into(),
            "click_point".into(),
            json!({"x": 780, "y": 840, "target": "Save", "refine": false}),
        )]),
        MockReply::Content("Clicked Save after switching off the stuck drag.".into()),
    ])
    .await;

    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Canvas Sliders".into(),
        bounds: "0,0,1200,800".into(),
        truncated: false,
        elements: vec![],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Sliders")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        capture_frames: VecDeque::from(vec![
            valid_png.clone(),
            valid_png.clone(),
            valid_png.clone(),
            valid_png.clone(),
            valid_png.clone(),
            valid_png,
        ]),
        mutate_on_action: false,
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine
        .run("Adjust Exposure slider to 75 and Contrast slider to 30, then click Save to apply all changes.")
        .await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(
        out.steps,
        vec![
            "drag_point",
            "drag_point",
            "drag_point",
            "drag_point",
            "click_point"
        ],
        "expected one recovery turn after stopped_by_repeat so Save can be clicked, got {:?}",
        out.steps
    );

    let reqs = rec.lock().unwrap();
    let saw_drag_nudge = reqs.iter().any(|r| {
        r.body["messages"].as_array().is_some_and(|ms| {
            ms.iter().any(|m| {
                m["content"].as_str().is_some_and(|s| {
                    s.contains("drag_point")
                        && s.contains("Do NOT assume a popup")
                        && s.contains("red start crosshair")
                })
            })
        })
    });
    assert!(
        saw_drag_nudge,
        "expected drag-specific nearby_noop_streak==2 nudge instead of popup message"
    );
    let saw_repeat_save_override = reqs.iter().any(|r| {
        r.body["messages"].as_array().is_some_and(|ms| {
            ms.iter().any(|m| {
                m["content"].as_str().is_some_and(|s| {
                    s.contains("move ON from that stuck gesture") && s.contains("SYSTEM VERIFY")
                })
            })
        })
    });
    assert!(
        saw_repeat_save_override,
        "expected stopped_by_repeat override nudge when Save was still uncommitted"
    );
}

fn mock_results_table_snap(truncated: bool) -> UiaTreeSnapshot {
    let mk = |key: &str, kind: &str, name: &str, bounds: [i32; 4]| UiaElement {
        key: key.into(),
        kind: kind.into(),
        name: name.into(),
        value: None,
        focused: false,
        enabled: true,
        value_writable: false,
        text_editable: false,
        invoke_pattern: kind == "Hyperlink",
        select_pattern: false,
        selected: false,
        password: false,
        inside_doc: true,
        shallow: false,
        bounds: Some(bounds),
    };
    UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Results Table".into(),
        bounds: "0,0,1600,1000".into(),
        truncated,
        elements: vec![
            mk("d1", "HeaderItem", "Title", [80, 100, 640, 140]),
            mk(
                "d2",
                "Hyperlink",
                "Example Research Article",
                [80, 180, 720, 220],
            ),
            mk("d3", "Text", "Author Name", [80, 230, 400, 260]),
            mk("d4", "Text", "2025", [1100, 180, 1220, 220]),
        ],
    }
}

fn make_direct_agent_engine(
    backend: Arc<dyn DesktopBackend>,
    base_url: String,
    visual_enabled: bool,
) -> DesktopEngine {
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = base_url;
    cfg.kvcache_enabled = false;
    cfg.fast_enabled = false;
    cfg.compact_enabled = false;
    cfg.visual_enabled = visual_enabled;
    DesktopEngine::new(backend, cfg)
}

#[tokio::test]
async fn e2e_inspect_window_distinct_keyword_searches_are_not_hard_stopped() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "i1".into(),
            "inspect_window".into(),
            json!({"filter": "2025", "include_text": true}),
        )]),
        MockReply::ToolCalls(vec![(
            "i2".into(),
            "inspect_window".into(),
            json!({"filter": "Hyperlink", "include_text": true}),
        )]),
        MockReply::ToolCalls(vec![(
            "i3".into(),
            "inspect_window".into(),
            json!({"filter": "Author", "include_text": true}),
        )]),
        MockReply::ToolCalls(vec![(
            "i4".into(),
            "inspect_window".into(),
            json!({"include_text": true}),
        )]),
        MockReply::Content("Example Research Article by Author Name (2025).".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let engine = make_direct_agent_engine(backend, url, true);
    let out = engine.run("Read the visible table contents.").await;
    assert_eq!(out.route, "direct->agent");
    assert_eq!(
        out.steps,
        vec![
            "inspect_window",
            "inspect_window",
            "inspect_window",
            "inspect_window"
        ]
    );
    assert!(out.reply.contains("Example Research Article"));

    let reqs = rec.lock().unwrap();
    let final_msgs = reqs.last().unwrap().body["messages"].as_array().unwrap();
    let tool_outputs: Vec<&str> = final_msgs
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(tool_outputs.len(), 4);
    assert!(tool_outputs[0].contains("filter_mode=element_substring"));
    assert!(tool_outputs[0].contains("[d4] Text \"2025\""));
    assert!(tool_outputs[0].contains("individual elements only"));
    assert!(tool_outputs[1].contains("[d2] Hyperlink \"Example Research Article\""));
    assert!(tool_outputs[2].contains("[d3] Text \"Author Name\""));
    assert!(tool_outputs[3].contains(
        "elements=4 doc_elements=4 matches=4 shown=4 tree_truncated=false output_truncated=false filter_mode=none include_text=true"
    ));
    assert!(tool_outputs[3].contains("[d1] HeaderItem \"Title\""));
    assert!(tool_outputs[3].contains("[d2] Hyperlink \"Example Research Article\""));
    assert!(tool_outputs[3].contains("[d3] Text \"Author Name\""));
    assert!(tool_outputs[3].contains("[d4] Text \"2025\""));
}

#[tokio::test]
async fn e2e_inspect_window_zero_match_filters_soft_nudge_without_hard_stop() {
    // 5 distinct zero-match filters followed by unfiltered recovery must NEVER hard-stop
    // and must emit exactly ONE dedicated soft nudge (zero misleading open_file nudges).
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "z1".into(),
            "inspect_window".into(),
            json!({"filter": "missing_1"}),
        )]),
        MockReply::ToolCalls(vec![(
            "z2".into(),
            "inspect_window".into(),
            json!({"filter": "missing_2"}),
        )]),
        MockReply::ToolCalls(vec![(
            "z3".into(),
            "inspect_window".into(),
            json!({"filter": "missing_3"}),
        )]),
        MockReply::ToolCalls(vec![(
            "z4".into(),
            "inspect_window".into(),
            json!({"filter": "missing_4"}),
        )]),
        MockReply::ToolCalls(vec![(
            "z5".into(),
            "inspect_window".into(),
            json!({"filter": "missing_5"}),
        )]),
        MockReply::ToolCalls(vec![(
            "u1".into(),
            "inspect_window".into(),
            json!({"include_text": true}),
        )]),
        MockReply::Content("Found Example Research Article (2025).".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let engine = make_direct_agent_engine(backend, url, true);
    let out = engine.run("List the visible items in the table.").await;
    assert_eq!(out.route, "direct->agent");
    assert_eq!(
        out.steps,
        vec![
            "inspect_window",
            "inspect_window",
            "inspect_window",
            "inspect_window",
            "inspect_window",
            "inspect_window"
        ]
    );
    assert!(out.reply.contains("Example Research Article"));

    let reqs = rec.lock().unwrap();
    let final_msgs = reqs.last().unwrap().body["messages"].as_array().unwrap();
    let zero_nudges: Vec<&str> = final_msgs
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_str())
        .filter(|s| s.contains("Multiple filtered `inspect_window` queries returned `matches=0`"))
        .collect();
    assert_eq!(
        zero_nudges.len(),
        1,
        "expected exactly one soft nudge across 5 distinct zero-match filters"
    );
    assert!(zero_nudges[0].contains("screenshot(full_screen=false)"));
    let saw_generic_open_file_nudge = final_msgs.iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("open_file"))
    });
    assert!(
        !saw_generic_open_file_nudge,
        "must not emit misleading generic open_file nudge for distinct inspect_window filters"
    );
}

#[tokio::test]
async fn e2e_inspect_window_distinct_filters_same_nonempty_rows_and_batch_and_bg_window() {
    // Part A: 3 distinct filters matching the exact same nonempty Hyperlink row must NOT
    // trigger any open_file or repeat nudge.
    let (url_a, rec_a) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "m1".into(),
            "inspect_window".into(),
            json!({"filter": "Example"}),
        )]),
        MockReply::ToolCalls(vec![(
            "m2".into(),
            "inspect_window".into(),
            json!({"filter": "Research"}),
        )]),
        MockReply::ToolCalls(vec![(
            "m3".into(),
            "inspect_window".into(),
            json!({"filter": "Article"}),
        )]),
        MockReply::Content("Example Research Article.".into()),
    ])
    .await;
    let backend_a = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let out_a = make_direct_agent_engine(backend_a, url_a, true)
        .run("Read the article title.")
        .await;
    assert_eq!(out_a.steps.len(), 3);
    let msgs_a = rec_a.lock().unwrap().last().unwrap().body["messages"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        !msgs_a.iter().any(|m| m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("SYSTEM CHECK"))),
        "distinct filters matching the same nonempty row must not trigger SYSTEM CHECK nudges"
    );

    // Part B: Same missing filter with include_text=false then include_text=true must NOT
    // falsely trigger the different-filter nudge; and batched [A, B, B] emits ONLY the
    // duplicate-call nudge (never double-nudged with open_file).
    let (url_b, rec_b) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "s1".into(),
            "inspect_window".into(),
            json!({"filter": "missing_same", "include_text": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "s2".into(),
            "inspect_window".into(),
            json!({"filter": "missing_same", "include_text": true}),
        )]),
        MockReply::ToolCalls(vec![
            ("b1".into(), "inspect_window".into(), json!({"filter": "batch_a"})),
            ("b2".into(), "inspect_window".into(), json!({"filter": "batch_b"})),
            ("b3".into(), "inspect_window".into(), json!({"filter": "batch_b"})),
        ]),
        MockReply::Content("Checked.".into()),
    ])
    .await;
    let backend_b = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let out_b = make_direct_agent_engine(backend_b, url_b, true)
        .run("Check table.")
        .await;
    assert_eq!(out_b.steps.len(), 5);
    {
        let reqs_b = rec_b.lock().unwrap();
        // Before the batch (after s1 + s2 with same filter string), zero-match different-filter nudge must NOT fire!
        let msgs_before_batch = reqs_b[2].body["messages"].as_array().unwrap();
        assert!(
            !msgs_before_batch.iter().any(|m| m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("Multiple filtered `inspect_window`"))),
            "same filter with include_text=false then true must not trigger different-filter nudge"
        );
        // After batch [A, B, B]: only duplicate-call nudge, ZERO open_file nudge!
        let final_msgs_b = reqs_b.last().unwrap().body["messages"].as_array().unwrap();
        let sys_checks_b: Vec<&str> = final_msgs_b
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_str())
            .filter(|s| s.contains("SYSTEM CHECK"))
            .collect();
        assert_eq!(
            sys_checks_b.len(),
            1,
            "batched [A, B, B] must emit only one nudge, got {:?}",
            sys_checks_b
        );
        assert!(sys_checks_b[0].contains("identical calls to `inspect_window`"));
        assert!(!sys_checks_b[0].contains("open_file"));
    }

    // Part C: Explicit background window_id with surrounding whitespace (" 200 ") resolves cleanly
    // and preserves window_id="200" in both tool guidance and repeated zero-match soft nudge.
    let mut bg_win = browser_win("Background Table");
    bg_win.id = "200".into();
    bg_win.pid = 200;
    bg_win.active = false;
    let mut bg_snap = mock_results_table_snap(false);
    bg_snap.window_id = "200".into();
    bg_snap.title = "Background Table".into();
    let (url_c, rec_c) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "bg1".into(),
            "inspect_window".into(),
            json!({"window_id": " 200 ", "filter": "absent_1"}),
        )]),
        MockReply::ToolCalls(vec![(
            "bg2".into(),
            "inspect_window".into(),
            json!({"window_id": "200", "filter": "absent_2"}),
        )]),
        MockReply::Content("Background checked.".into()),
    ])
    .await;
    let backend_c = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Foreground Window"), bg_win],
        uia_snapshots: VecDeque::from(vec![bg_snap]),
        ..Default::default()
    });
    let out_c = make_direct_agent_engine(backend_c, url_c, true)
        .run("Inspect the secondary window.")
        .await;
    assert_eq!(out_c.steps, vec!["inspect_window", "inspect_window"]);
    let final_msgs_c = rec_c.lock().unwrap().last().unwrap().body["messages"]
        .as_array()
        .unwrap()
        .clone();
    let bg_tool_out = final_msgs_c
        .iter()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .unwrap();
    assert!(bg_tool_out.contains("window_id=200"));
    assert!(
        bg_tool_out.contains("inspect_window(window_id=\"200\", include_text=true)"),
        "bg_tool_out={}",
        bg_tool_out
    );
    assert!(bg_tool_out.contains("screenshot(window_id=\"200\", full_screen=false)"));
    let bg_nudge = final_msgs_c
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_str())
        .find(|s| s.contains("Multiple filtered `inspect_window`"))
        .expect("expected soft nudge for 2 distinct misses on background window 200");
    assert!(bg_nudge.contains("inspect_window(window_id=\"200\", include_text=true)"));
    assert!(bg_nudge.contains("screenshot(window_id=\"200\", full_screen=false)"));
}

#[tokio::test]
async fn e2e_inspect_window_vision_disabled_never_suggests_screenshot() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "z1".into(),
            "inspect_window".into(),
            json!({"filter": "missing_one"}),
        )]),
        MockReply::ToolCalls(vec![(
            "z2".into(),
            "inspect_window".into(),
            json!({"filter": "missing_two"}),
        )]),
        MockReply::ToolCalls(vec![(
            "u1".into(),
            "inspect_window".into(),
            json!({"include_text": true}),
        )]),
        MockReply::Content("Read Example Research Article (2025) in text-only mode.".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(true)]),
        ..Default::default()
    });
    let engine = make_direct_agent_engine(backend, url, false);

    let out = engine.run("Read the visible table contents.").await;
    assert_eq!(out.route, "direct->agent");
    assert_eq!(
        out.steps,
        vec!["inspect_window", "inspect_window", "inspect_window"]
    );

    let reqs = rec.lock().unwrap();
    let final_msgs = reqs.last().unwrap().body["messages"].as_array().unwrap();
    for m in final_msgs {
        if m["role"] == "tool" {
            let content = m["content"].as_str().unwrap_or("");
            assert!(content.contains("tree_truncated=true"));
            assert!(
                !content.to_ascii_lowercase().contains("screenshot"),
                "vision-disabled inspect_window output must never mention screenshot: {}",
                content
            );
        }
    }
    let nudge = final_msgs
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_str())
        .find(|s| s.contains("Multiple filtered `inspect_window` queries returned `matches=0`"))
        .expect("expected single soft nudge after 2 distinct zero-match filters");
    assert!(
        !nudge.to_ascii_lowercase().contains("screenshot"),
        "vision-disabled soft nudge must never mention screenshot: {}",
        nudge
    );
}

#[tokio::test]
async fn e2e_inspect_window_normalized_duplicate_triggers_repeat_nudge() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "d1".into(),
            "inspect_window".into(),
            json!({"filter": "2025"}),
        )]),
        MockReply::ToolCalls(vec![(
            "d2".into(),
            "inspect_window".into(),
            json!({"window_id": "100", "include_text": true, "filter": "  2025  "}),
        )]),
        MockReply::ToolCalls(vec![(
            "u1".into(),
            "inspect_window".into(),
            json!({"include_text": true}),
        )]),
        MockReply::Content("Example Research Article (2025).".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let engine = make_direct_agent_engine(backend, url, true);
    let out = engine.run("Read the visible table contents.").await;
    assert_eq!(out.route, "direct->agent");
    assert_eq!(
        out.steps,
        vec!["inspect_window", "inspect_window", "inspect_window"]
    );

    {
        let reqs = rec.lock().unwrap();
        let final_msgs = reqs.last().unwrap().body["messages"].as_array().unwrap();
        let saw_repeat_nudge = final_msgs.iter().any(|m| {
            m["role"] == "user"
                && m["content"].as_str().is_some_and(|s| {
                    s.contains("Your last two identical calls to `inspect_window` produced unchanged state")
                })
        });
        assert!(
            saw_repeat_nudge,
            "semantically equivalent inspect_window args must be caught by repeat detection"
        );
    }

    // Conversely, if the foreground window changes between two identical no-window_id calls,
    // using the resolved snapshot window_id keeps their signatures distinct (no false repeat nudge).
    let mut snap_100 = mock_results_table_snap(false);
    snap_100.window_id = "100".into();
    let mut snap_200 = mock_results_table_snap(false);
    snap_200.window_id = "200".into();
    let (url_fg, rec_fg) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "f1".into(),
            "inspect_window".into(),
            json!({"filter": "2025"}),
        )]),
        MockReply::ToolCalls(vec![(
            "f2".into(),
            "inspect_window".into(),
            json!({"filter": "2025"}),
        )]),
        MockReply::Content("Both windows inspected.".into()),
    ])
    .await;
    let backend_fg = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        // Turn-start context prewarm reads UIA once before f1; supply [prewarm=100, f1=100, f2=200].
        uia_snapshots: VecDeque::from(vec![snap_100.clone(), snap_100, snap_200]),
        ..Default::default()
    });
    let out_fg = make_direct_agent_engine(backend_fg, url_fg, true)
        .run("Inspect both windows.")
        .await;
    assert_eq!(out_fg.steps, vec!["inspect_window", "inspect_window"]);
    let msgs_fg = rec_fg.lock().unwrap().last().unwrap().body["messages"]
        .as_array()
        .unwrap()
        .clone();
    let fg_tool_outs: Vec<&str> = msgs_fg
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(fg_tool_outs.len(), 2);
    assert!(fg_tool_outs[0].starts_with("window_id=100 "));
    assert!(fg_tool_outs[1].starts_with("window_id=200 "));
    assert!(
        !msgs_fg.iter().any(|m| m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("identical calls to `inspect_window`"))),
        "resolved snapshot window change (100 -> 200) must not trigger false repeat nudge"
    );
}

#[tokio::test]
async fn e2e_inspect_window_repeat_oscillation_parallel_reset_and_live_focus_guard() {
    // 1. Alternating foreground zero-match calls with and without explicit window_id ("100")
    //    must produce identical outputs and trigger duplicate detection (nudge at 2nd, stop at 3rd).
    let (url_dup, rec_dup) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "e1".into(),
            "inspect_window".into(),
            json!({"filter": "missing"}),
        )]),
        MockReply::ToolCalls(vec![(
            "e2".into(),
            "inspect_window".into(),
            json!({"window_id": "100", "filter": "missing"}),
        )]),
        MockReply::ToolCalls(vec![(
            "e3".into(),
            "inspect_window".into(),
            json!({"filter": "missing"}),
        )]),
        MockReply::Content("Stopped after duplicate zero-match calls.".into()),
    ])
    .await;
    let backend_dup = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let out_dup = make_direct_agent_engine(backend_dup, url_dup, true)
        .run("Inspect foreground table.")
        .await;
    assert_eq!(
        out_dup.steps,
        vec!["inspect_window", "inspect_window", "inspect_window"]
    );
    {
        let reqs = rec_dup.lock().unwrap();
        let saw_dup_nudge = reqs.iter().any(|r| {
            r.body["messages"].as_array().is_some_and(|ms| {
                ms.iter().any(|m| {
                    m["role"] == "user"
                        && m["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("identical calls to `inspect_window`"))
                })
            })
        });
        assert!(
            saw_dup_nudge,
            "foreground zero-match calls with/without explicit window_id must trigger duplicate detection"
        );
        assert_eq!(
            reqs.last().unwrap().body.get("tool_choice"),
            Some(&json!("none")),
            "3rd normalized duplicate inspect_window must hard-stop into forced summary"
        );
    }

    // 1b. Same-batch duplicate recovery: after two normalized duplicates ("missing", "MISSING"),
    //     a batch [inspect_window(filter=" missing "), inspect_window(include_text=true)] recovers
    //     in-batch and must NOT latch stopped_by_repeat or force tool_choice="none".
    let (url_dup_recov, rec_dup_recov) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "dr1".into(),
            "inspect_window".into(),
            json!({"filter": "missing"}),
        )]),
        MockReply::ToolCalls(vec![(
            "dr2".into(),
            "inspect_window".into(),
            json!({"filter": "MISSING"}),
        )]),
        MockReply::ToolCalls(vec![
            (
                "dr3".into(),
                "inspect_window".into(),
                json!({"filter": " missing "}),
            ),
            (
                "dr4".into(),
                "inspect_window".into(),
                json!({"include_text": true}),
            ),
        ]),
        MockReply::ToolCalls(vec![(
            "dr5".into(),
            "inspect_window".into(),
            json!({"filter": "2025"}),
        )]),
        MockReply::Content("Recovered in batch after 3rd duplicate and verified 2025.".into()),
    ])
    .await;
    let backend_dup_recov = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let out_dup_recov = make_direct_agent_engine(backend_dup_recov, url_dup_recov, true)
        .run("Inspect table and recover in batch.")
        .await;
    assert_eq!(
        out_dup_recov.steps.len(),
        5,
        "same-batch recovery [3rd dup, unfiltered] must allow subsequent tool calls, got {:?}",
        out_dup_recov.steps
    );
    assert!(
        rec_dup_recov
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .body
            .get("tool_choice")
            != Some(&json!("none")),
        "same-batch duplicate recovery must not fall into forced summary"
    );

    // 2. Period-2 alternating filters A, B, A, B, A, B against unchanged outputs must stop cleanly
    //    at 6 calls instead of burning all 28 iterations.
    let (url_osc, _rec_osc) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![("o1".into(), "inspect_window".into(), json!({"filter": "alpha"}))]),
        MockReply::ToolCalls(vec![("o2".into(), "inspect_window".into(), json!({"filter": "beta"}))]),
        MockReply::ToolCalls(vec![("o3".into(), "inspect_window".into(), json!({"filter": "alpha"}))]),
        MockReply::ToolCalls(vec![("o4".into(), "inspect_window".into(), json!({"filter": "beta"}))]),
        MockReply::ToolCalls(vec![("o5".into(), "inspect_window".into(), json!({"filter": "alpha"}))]),
        MockReply::ToolCalls(vec![("o6".into(), "inspect_window".into(), json!({"filter": "beta"}))]),
        MockReply::ToolCalls(vec![("o7".into(), "inspect_window".into(), json!({"filter": "alpha"}))]),
        MockReply::Content("Stopped oscillating filters.".into()),
    ])
    .await;
    let backend_osc = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let out_osc = make_direct_agent_engine(backend_osc, url_osc, true)
        .run("Search table.")
        .await;
    assert_eq!(
        out_osc.steps.len(),
        6,
        "A,B,A,B,A,B oscillation against unchanged snapshot must stop at step 6, got {:?}",
        out_osc.steps
    );

    // 2b. Same-batch recovery: after A,B,A,B, a batch [A, B, unfiltered] recovers on the
    //     third call and must NOT be prematurely stopped mid-batch.
    let (url_recov, rec_recov) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![("r1".into(), "inspect_window".into(), json!({"filter": "alpha"}))]),
        MockReply::ToolCalls(vec![("r2".into(), "inspect_window".into(), json!({"filter": "beta"}))]),
        MockReply::ToolCalls(vec![("r3".into(), "inspect_window".into(), json!({"filter": "alpha"}))]),
        MockReply::ToolCalls(vec![("r4".into(), "inspect_window".into(), json!({"filter": "beta"}))]),
        MockReply::ToolCalls(vec![
            ("r5".into(), "inspect_window".into(), json!({"filter": "alpha"})),
            ("r6".into(), "inspect_window".into(), json!({"filter": "beta"})),
            ("r7".into(), "inspect_window".into(), json!({"include_text": true})),
        ]),
        MockReply::ToolCalls(vec![("r8".into(), "inspect_window".into(), json!({"filter": "2025"}))]),
        MockReply::Content("Recovered in batch and verified 2025.".into()),
    ])
    .await;
    let backend_recov = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let out_recov = make_direct_agent_engine(backend_recov, url_recov, true)
        .run("Search table and recover.")
        .await;
    assert_eq!(
        out_recov.steps.len(),
        8,
        "same-batch recovery [A, B, unfiltered] must allow subsequent tool calls, got {:?}",
        out_recov.steps
    );
    assert!(
        rec_recov
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .body
            .get("tool_choice")
            != Some(&json!("none")),
        "same-batch recovery must not fall into forced summary"
    );

    // 2c. Period-4 unchanged filter cycle A, B, C, D, A, B, C, D against an unchanged snapshot
    //     must stop cleanly at step 7 (3 consecutive repeated unchanged queries) via forced summary.
    let mut quad_replies = Vec::new();
    for i in 0..10usize {
        let flt = ["alpha", "beta", "gamma", "delta"][i % 4];
        quad_replies.push(MockReply::ToolCalls(vec![(
            format!("q{i}"),
            "inspect_window".into(),
            json!({"filter": flt}),
        )]));
    }
    quad_replies.push(MockReply::Content("Stopped 4-filter repeat cycle.".into()));
    let (url_quad, rec_quad) = spawn_mock_kvmem(quad_replies).await;
    let backend_quad = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let out_quad = make_direct_agent_engine(backend_quad, url_quad, true)
        .run("Search table repeatedly.")
        .await;
    assert_eq!(
        out_quad.steps.len(),
        7,
        "unchanged 4-filter cycle A,B,C,D,A,B,C must stop at step 7, got {:?}",
        out_quad.steps
    );
    assert_eq!(
        rec_quad.lock().unwrap().last().unwrap().body.get("tool_choice"),
        Some(&json!("none")),
        "unchanged 4-filter cycle must conclude via forced summary"
    );

    // 3. Intervening parallel readonly batch resets consecutive repeat state so later
    //    identical inspect_window calls are not falsely flagged as duplicates.
    let (url_par, rec_par) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![("p1".into(), "inspect_window".into(), json!({"filter": "2025"}))]),
        MockReply::ToolCalls(vec![
            ("r1".into(), "list_windows".into(), json!({})),
            ("r2".into(), "list_windows".into(), json!({})),
        ]),
        MockReply::ToolCalls(vec![("p2".into(), "inspect_window".into(), json!({"filter": "2025"}))]),
        MockReply::ToolCalls(vec![
            ("r3".into(), "list_windows".into(), json!({})),
            ("r4".into(), "list_windows".into(), json!({})),
        ]),
        MockReply::ToolCalls(vec![("p3".into(), "inspect_window".into(), json!({"filter": "2025"}))]),
        MockReply::Content("All inspections completed after parallel reads.".into()),
    ])
    .await;
    let backend_par = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let out_par = make_direct_agent_engine(backend_par, url_par, true)
        .run("Inspect with parallel checks.")
        .await;
    assert_eq!(out_par.steps.len(), 7);
    {
        let msgs_par = rec_par.lock().unwrap().last().unwrap().body["messages"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            !msgs_par.iter().any(|m| m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("identical calls to `inspect_window`"))),
            "parallel readonly batch must clear stale consecutive inspect_window repeat state"
        );
    }

    // 4. Empty snapshot window_id on two different explicit windows ("100" vs "200") must NOT
    //    collapse into the same zero-match nudge bucket.
    let mut bg_win = browser_win("Background Table");
    bg_win.id = "200".into();
    bg_win.pid = 200;
    bg_win.active = false;
    let mut empty_id_snap = mock_results_table_snap(false);
    empty_id_snap.window_id = String::new();
    let (url_eid, rec_eid) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "ew1".into(),
            "inspect_window".into(),
            json!({"window_id": "100", "filter": "absent_a"}),
        )]),
        MockReply::ToolCalls(vec![(
            "ew2".into(),
            "inspect_window".into(),
            json!({"window_id": "200", "filter": "absent_b"}),
        )]),
        MockReply::Content("Checked two windows.".into()),
    ])
    .await;
    let backend_eid = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Foreground"), bg_win],
        uia_snapshots: VecDeque::from(vec![empty_id_snap]),
        ..Default::default()
    });
    let out_eid = make_direct_agent_engine(backend_eid, url_eid, true)
        .run("Check both windows.")
        .await;
    assert_eq!(out_eid.steps, vec!["inspect_window", "inspect_window"]);
    {
        let msgs_eid = rec_eid.lock().unwrap().last().unwrap().body["messages"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            !msgs_eid.iter().any(|m| m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("Multiple filtered `inspect_window`"))),
            "misses on distinct explicit windows must not share an empty-ID bucket"
        );
    }

    // 5. Repeating PageDown -> inspect_window(filter="Author") -> inspect_window(filter="Year")
    //    6 times where ONLY static Text nodes change (interactive controls stay identical so
    //    post-action UI diff sees no change) must NOT falsely hard-stop via total_no_change_streak
    //    or 3-step cycle detection.
    let make_static_page_snap = |page: usize| {
        let mut s = mock_results_table_snap(false);
        s.elements[2].name = format!("Author Name {}", page);
        s.elements[3].name = format!("Year 202{}", page);
        s
    };
    let mut pg_replies = Vec::new();
    let mut pg_snaps = VecDeque::from(vec![make_static_page_snap(0)]);
    for page in 1..=6usize {
        pg_replies.push(MockReply::ToolCalls(vec![(
            format!("k{page}"),
            "send_keys".into(),
            json!({"chords": [{"key": "pagedown"}]}),
        )]));
        pg_replies.push(MockReply::ToolCalls(vec![(
            format!("a{page}"),
            "inspect_window".into(),
            if page % 2 == 0 {
                json!({"window_id": "100", "filter": "Author", "include_text": true})
            } else {
                json!({"filter": "Author"})
            },
        )]));
        pg_replies.push(MockReply::ToolCalls(vec![(
            format!("y{page}"),
            "inspect_window".into(),
            json!({"filter": "Year"}),
        )]));
        // 1 read for post-send_keys ui_diff + 2 reads for Author and Year inspect_window calls.
        pg_snaps.push_back(make_static_page_snap(page));
        pg_snaps.push_back(make_static_page_snap(page));
        pg_snaps.push_back(make_static_page_snap(page));
    }
    pg_replies.push(MockReply::Content("Read all 6 static-text scrolled pages.".into()));
    let (url_pg, _rec_pg) = spawn_mock_kvmem(pg_replies).await;
    let backend_pg = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: pg_snaps,
        ..Default::default()
    });
    let out_pg = make_direct_agent_engine(backend_pg, url_pg, true)
        .run("Scroll through all 6 pages and read Author and Year.")
        .await;
    assert_eq!(
        out_pg.steps.len(),
        18,
        "PageDown + alternating Author/Year inspect_window with changing static text must not stop early, got {:?}",
        out_pg.steps
    );
    assert!(out_pg.reply.contains("6 static-text scrolled pages"));

    // 5b. 6x scroll -> inspect_window (past the 10-step threshold) with changing static Text
    //     contents must NOT be killed by the scroll-pair cycle check or forced-summary fallback.
    let mut sc_replies = Vec::new();
    let mut sc_snaps = VecDeque::from(vec![make_static_page_snap(0)]);
    for page in 1..=6usize {
        sc_replies.push(MockReply::ToolCalls(vec![(
            format!("s{page}"),
            "scroll".into(),
            json!({"direction": "down", "lines": 4}),
        )]));
        sc_replies.push(MockReply::ToolCalls(vec![(
            format!("si{page}"),
            "inspect_window".into(),
            json!({"include_text": true}),
        )]));
        sc_snaps.push_back(make_static_page_snap(page));
        sc_snaps.push_back(make_static_page_snap(page));
    }
    sc_replies.push(MockReply::Content("Scrolled and read all 6 pages.".into()));
    let (url_sc, rec_sc) = spawn_mock_kvmem(sc_replies).await;
    let backend_sc = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: sc_snaps,
        ..Default::default()
    });
    let out_sc = make_direct_agent_engine(backend_sc, url_sc, true)
        .run("Scroll down 6 pages and read each page.")
        .await;
    assert_eq!(
        out_sc.steps.len(),
        12,
        "6x scroll -> inspect_window with changing content must not be stopped by scroll-pair check, got {:?}",
        out_sc.steps
    );
    assert!(out_sc.reply.contains("6 pages"));
    assert!(
        rec_sc.lock().unwrap().last().unwrap().body.get("tool_choice") != Some(&json!("none")),
        "6x scroll -> inspect_window with changing content must conclude normally without forced summary"
    );

    // 5c. Repeating scroll -> inspect_window(filter=A/B/C) cyclically against an UNCHANGED
    //     snapshot must stop at step 12 (forced summary) instead of exhausting the turn budget.
    let mut tri_replies = Vec::new();
    for cycle in 0..7usize {
        let flt = ["alpha", "beta", "gamma"][cycle % 3];
        tri_replies.push(MockReply::ToolCalls(vec![(
            format!("ts{cycle}"),
            "scroll".into(),
            json!({"direction": "down", "lines": 4}),
        )]));
        tri_replies.push(MockReply::ToolCalls(vec![(
            format!("ti{cycle}"),
            "inspect_window".into(),
            json!({"filter": flt}),
        )]));
    }
    tri_replies.push(MockReply::Content("Stopped unchanged 3-filter scroll loop.".into()));
    let (url_tri, rec_tri) = spawn_mock_kvmem(tri_replies).await;
    let backend_tri = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table")],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        ..Default::default()
    });
    let out_tri = make_direct_agent_engine(backend_tri, url_tri, true)
        .run("Scroll and inspect table.")
        .await;
    assert_eq!(
        out_tri.steps.len(),
        12,
        "unchanged 3-filter scroll loop A,B,C,A,B,C must stop at step 12, got {:?}",
        out_tri.steps
    );
    assert_eq!(
        rec_tri.lock().unwrap().last().unwrap().body.get("tool_choice"),
        Some(&json!("none")),
        "unchanged 3-filter scroll loop must conclude via forced summary"
    );

    // 6. After screenshot(window_id="200") shifts live focus to window 200 without updating
    //    cached last_active_win_id ("100"), two distinct missing filters against explicit
    //    window_id="100" must preserve window_id="100" in BOTH tool output and zero-match nudge.
    use base64::Engine as _;
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;
    let mut win200 = browser_win("Secondary Window");
    win200.id = "200".into();
    win200.pid = 200;
    win200.active = false;
    let mut png_buf2 = Vec::new();
    RgbImage::from_pixel(64, 64, Rgb([50, 60, 70]))
        .write_to(&mut Cursor::new(&mut png_buf2), ImageFormat::Png)
        .unwrap();
    let valid_png2 = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png_buf2)
    );
    let (url_bg2, rec_bg2) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "sh1".into(),
            "screenshot".into(),
            json!({"window_id": "200", "full_screen": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "bg_a".into(),
            "inspect_window".into(),
            json!({"window_id": "100", "filter": "absent_x"}),
        )]),
        MockReply::ToolCalls(vec![(
            "bg_b".into(),
            "inspect_window".into(),
            json!({"window_id": "100", "filter": "absent_y"}),
        )]),
        MockReply::Content("Inspected window 100 while window 200 was focused.".into()),
    ])
    .await;
    let backend_bg2 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Results Table"), win200],
        uia_snapshots: VecDeque::from(vec![mock_results_table_snap(false)]),
        capture_frames: VecDeque::from(vec![valid_png2]),
        ..Default::default()
    });
    let out_bg2 = make_direct_agent_engine(backend_bg2, url_bg2, true)
        .run("Compare both windows.")
        .await;
    assert_eq!(
        out_bg2.steps,
        vec!["screenshot", "inspect_window", "inspect_window"]
    );
    let msgs_bg2 = rec_bg2.lock().unwrap().last().unwrap().body["messages"]
        .as_array()
        .unwrap()
        .clone();
    let bg2_nudge = msgs_bg2
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_str())
        .find(|s| s.contains("Multiple filtered `inspect_window`"))
        .expect("expected soft nudge for 2 distinct misses on now-background window 100");
    assert!(
        bg2_nudge.contains("inspect_window(window_id=\"100\", include_text=true)")
            && bg2_nudge.contains("screenshot(window_id=\"100\", full_screen=false)"),
        "soft nudge must preserve live background window_id=100 even when cached last_active_win_id was 100: {}",
        bg2_nudge
    );
}

fn find_last_tool_receipt(reqs: &[RecordedRequest], tool_call_id: &str) -> serde_json::Value {
    for req in reqs.iter().rev() {
        if let Some(msgs) = req.body["messages"].as_array() {
            for m in msgs.iter().rev() {
                if m["role"] == "tool" && m["tool_call_id"] == tool_call_id {
                    let s = m["content"].as_str().unwrap_or("");
                    return serde_json::from_str(s)
                        .unwrap_or_else(|e| panic!("invalid tool receipt JSON ({e}): {s}"));
                }
            }
        }
    }
    panic!("tool receipt for call_id={} not found", tool_call_id);
}

#[tokio::test]
async fn e2e_launch_app_receipt_covers_reuse_minimized_same_id_new_pid_snapshot_err_and_focus_mismatch(
) {
    let make_canvas_win = |id: &str, pid: u32, start: &str, title: &str, active: bool, min: bool| {
        WindowInfo {
            id: id.into(),
            pid,
            start: start.into(),
            exe: "C:\\Apps\\CanvasApp.exe".into(),
            name: "CanvasApp".into(),
            title: title.into(),
            active,
            min,
            bounds: Some("100,100,1000,760".into()),
            ..Default::default()
        }
    };

    // Case 1: Already-focused existing window -> reused_existing=true, already_focused=true + hint
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "l_focused".into(),
                "launch_app".into(),
                json!({"name": "CanvasApp"}),
            )]),
            MockReply::Content("已确认窗口在前台。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![make_canvas_win("700", 70, "s1", "Sketch 1", true, false)],
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "700".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let _ = engine.run("打开 CanvasApp").await;
        let reqs = rec.lock().unwrap();
        let receipt = find_last_tool_receipt(&reqs, "l_focused");
        assert_eq!(receipt["ok"], true);
        assert_eq!(receipt["window_id"], "700");
        assert_eq!(receipt["reused_existing"], true);
        assert_eq!(receipt["already_focused"], true);
        assert_eq!(receipt["focused_after"], true);
        assert!(receipt["hint"]
            .as_str()
            .unwrap_or("")
            .contains("This window already existed."));
    }

    // Case 2: Minimized existing window restored with refreshed post-launch title
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "l_min".into(),
                "launch_app".into(),
                json!({"name": "CanvasApp"}),
            )]),
            MockReply::Content("已恢复并切回已有窗口。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![
                browser_win("Browser"),
                make_canvas_win("701", 71, "s1", "Stale Pre Title", false, true),
            ],
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "701".into(),
                focus_after: true,
                refreshed_title: Some("Restored Live Title".into()),
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let _ = engine.run("打开 CanvasApp").await;
        let reqs = rec.lock().unwrap();
        let receipt = find_last_tool_receipt(&reqs, "l_min");
        assert_eq!(receipt["reused_existing"], true);
        assert_eq!(receipt["already_focused"], false);
        assert_eq!(receipt["focused_after"], true);
        assert_eq!(receipt["title"], "Restored Live Title");
        assert!(receipt["hint"]
            .as_str()
            .unwrap_or("")
            .contains("does not confirm creation of a new document, page, or tab"));
    }

    // Case 3: Same window ID ("702") but different PID -> NOT misclassified as reused
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "l_new_pid".into(),
                "launch_app".into(),
                json!({"name": "CanvasApp"}),
            )]),
            MockReply::Content("已打开新窗口。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![make_canvas_win("702", 72, "s1", "Old Instance", true, false)],
            launch_app_override: Some(LaunchAppMockMode::ReplaceSameIdNewPid {
                id: "702".into(),
                new_pid: 999,
                new_start: "s2".into(),
                new_title: "Fresh Instance".into(),
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let _ = engine.run("打开 CanvasApp").await;
        let reqs = rec.lock().unwrap();
        let receipt = find_last_tool_receipt(&reqs, "l_new_pid");
        assert_eq!(receipt["reused_existing"], false);
        assert_eq!(receipt["already_focused"], false);
        assert_eq!(receipt["focused_after"], true);
        assert_eq!(receipt["title"], "Fresh Instance");
        assert!(receipt.get("hint").is_none());
    }

    // Case 4: Pre-snapshot failure -> reused_existing=null, already_focused=null (NEVER false!)
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "l_pre_err".into(),
                "launch_app".into(),
                json!({"name": "CanvasApp"}),
            )]),
            MockReply::Content("已激活窗口。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![make_canvas_win("703", 73, "s1", "Doc", true, false)],
            // Call #1 happens in DesktopEngine::run turn setup; fail call #2 (pre-snapshot
            // right before launch_app) while letting call #3 (post-snapshot) succeed.
            list_windows_errors: VecDeque::from(vec![
                None,
                Some("transient enum failure".into()),
                None,
            ]),
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "703".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let _ = engine.run("打开 CanvasApp").await;
        let reqs = rec.lock().unwrap();
        let receipt = find_last_tool_receipt(&reqs, "l_pre_err");
        assert_eq!(
            receipt.get("reused_existing"),
            Some(&Value::Null),
            "pre-snapshot error must yield explicit null reused_existing, got: {}",
            receipt
        );
        assert_eq!(
            receipt.get("already_focused"),
            Some(&Value::Null),
            "pre-snapshot error must yield explicit null already_focused, got: {}",
            receipt
        );
        assert_eq!(receipt["focused_after"], true);
    }

    // Case 4b: Post-snapshot failure -> focused_after=null, reused_existing=true, no focus-mismatch note
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "l_post_err".into(),
                "launch_app".into(),
                json!({"name": "CanvasApp"}),
            )]),
            MockReply::Content("已激活窗口。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![make_canvas_win("703", 73, "s1", "Doc", true, false)],
            list_windows_errors: VecDeque::from(vec![
                None,
                None,
                Some("transient post-focus enum failure".into()),
            ]),
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "703".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let _ = engine.run("打开 CanvasApp").await;
        let reqs = rec.lock().unwrap();
        let receipt = find_last_tool_receipt(&reqs, "l_post_err");
        assert_eq!(receipt["reused_existing"], true);
        assert_eq!(receipt["already_focused"], true);
        assert_eq!(
            receipt.get("focused_after"),
            Some(&Value::Null),
            "post-snapshot error must yield explicit null focused_after, got: {}",
            receipt
        );
        let hint = receipt["hint"].as_str().unwrap_or("");
        assert!(hint.contains("This window already existed."));
        assert!(
            !hint.contains("not confirmed"),
            "post-snapshot error must not fabricate a focus mismatch note: {}",
            hint
        );
    }

    // Case 5: Post-launch focus mismatch -> focused_after=false + concise note in hint
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "l_unfocused".into(),
                "launch_app".into(),
                json!({"name": "CanvasApp"}),
            )]),
            MockReply::Content("目标窗口尚未确认切到前台。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![
                browser_win("Foreground Browser"),
                make_canvas_win("704", 74, "s1", "Background Canvas", false, false),
            ],
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "704".into(),
                focus_after: false,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        // Use a localized alias so engine pre-focus doesn't focus "CanvasApp" before launch_app runs
        let _ = engine.run("打开绘图工具").await;
        let reqs = rec.lock().unwrap();
        let receipt = find_last_tool_receipt(&reqs, "l_unfocused");
        assert_eq!(receipt["reused_existing"], true);
        assert_eq!(receipt["already_focused"], false);
        assert_eq!(receipt["focused_after"], false);
        let hint = receipt["hint"].as_str().unwrap_or("");
        assert!(
            hint.contains("not confirmed"),
            "focus mismatch must include concise unconfirmed-focus note, got: {}",
            hint
        );
    }

    // Case 6: Background (non-minimized) existing window brought to foreground
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "l_bg".into(),
                "launch_app".into(),
                json!({"name": "CanvasApp"}),
            )]),
            MockReply::Content("已切换至后台已有窗口。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![
                browser_win("Foreground Browser"),
                make_canvas_win("705", 75, "s1", "Background Canvas", false, false),
            ],
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "705".into(),
                focus_after: true,
                refreshed_title: Some("Background Canvas (Active)".into()),
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let _ = engine.run("打开绘图工具").await;
        let reqs = rec.lock().unwrap();
        let receipt = find_last_tool_receipt(&reqs, "l_bg");
        assert_eq!(receipt["reused_existing"], true);
        assert_eq!(receipt["already_focused"], false);
        assert_eq!(receipt["focused_after"], true);
        assert_eq!(receipt["title"], "Background Canvas (Active)");
        assert!(receipt["hint"]
            .as_str()
            .unwrap_or("")
            .contains("This window already existed."));
    }

    // Case 7: Cancellation during pre-launch snapshot must abort BEFORE calling backend.launch_app
    {
        let (url, _rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "l_cancelled".into(),
                "launch_app".into(),
                json!({"name": "CanvasApp"}),
            )]),
        ])
        .await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Foreground Browser")],
            // Call #1 is engine turn setup; call #2 is launch_app's pre-snapshot -> pause right there!
            list_windows_pause_gate: Some((2, entered.clone(), release.clone())),
            ..Default::default()
        });
        let engine = Arc::new(make_engine(backend.clone(), url, false));
        let eng_bg = engine.clone();
        let handle = tokio::spawn(async move { eng_bg.run("打开绘图工具").await });
        entered.notified().await;
        engine.pause().await;
        release.notify_one();
        let out = handle.await.unwrap();
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            !actions.iter().any(|a| a.starts_with("launch:")),
            "cancelled pre-launch snapshot must NOT dispatch backend.launch_app, actions={:?}, reply={}",
            actions,
            out.reply
        );
    }
}

#[tokio::test]
async fn e2e_unverified_creation_guard_nudges_reused_launch_and_preserves_clean_paths() {
    let existing_canvas = || WindowInfo {
        id: "800".into(),
        pid: 80,
        start: "s1".into(),
        exe: "C:\\Apps\\DrawApp.exe".into(),
        name: "DrawApp".into(),
        title: "Existing Sketch - DrawApp".into(),
        active: true,
        min: false,
        bounds: Some("0,0,1200,800".into()),
        ..Default::default()
    };

    // A. Creation prompt ("新建画图页面") + reused launch_app only + premature completion claim
    // -> final_verify nudges once, then model runs Ctrl+N and confirms cleanly.
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "c1".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            // Premature false completion claim before performing New
            MockReply::Content("已为你新建画图页面。".into()),
            // After SYSTEM VERIFY nudge, model performs Ctrl+N
            MockReply::ToolCalls(vec![(
                "c2".into(),
                "send_keys".into(),
                json!({"window_id": "800", "chords": [{"key": "n", "mods": ["ctrl"]}]}),
            )]),
            MockReply::Content("已通过快捷键新建空白画图页面。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![existing_canvas()],
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "800".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("新建画图页面").await;
        assert_eq!(out.steps, vec!["launch_app", "send_keys"]);
        assert!(out.reply.contains("新建空白画图页面"));

        let reqs = rec.lock().unwrap();
        let saw_creation_nudge = reqs.iter().any(|r| {
            r.body["messages"].as_array().is_some_and(|ms| {
                ms.iter().any(|m| {
                    m["content"].as_str().is_some_and(|s| {
                        s.contains("SYSTEM VERIFY") && s.contains("reused_existing: true")
                    })
                })
            })
        });
        assert!(
            saw_creation_nudge,
            "expected final_verify unverified-creation nudge on reused launch_app"
        );
    }

    // B. Plain open prompt ("打开画图") + reused launch_app -> MUST NOT trigger creation nudge
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "c1".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            MockReply::Content("已打开画图。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![existing_canvas()],
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "800".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("打开画图").await;
        assert_eq!(out.steps, vec!["launch_app"]);
        let reqs = rec.lock().unwrap();
        assert!(
            !reqs.iter().any(|r| r.body.to_string().contains("SYSTEM VERIFY")),
            "plain open prompt must not trigger unverified creation nudge"
        );
    }

    // C. Creation prompt + reused launch_app + in-app send_keys -> MUST NOT trigger creation nudge
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "c1".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            MockReply::ToolCalls(vec![(
                "c2".into(),
                "send_keys".into(),
                json!({"window_id": "800", "chords": [{"key": "n", "mods": ["ctrl"]}]}),
            )]),
            MockReply::Content("已新建画图页面。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![existing_canvas()],
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "800".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("新建画图页面").await;
        assert_eq!(out.steps, vec!["launch_app", "send_keys"]);
        let reqs = rec.lock().unwrap();
        assert!(
            !reqs.iter().any(|r| r.body.to_string().contains("SYSTEM VERIFY")),
            "turn with in-app send_keys must not trigger unverified creation nudge"
        );
    }

    // D. Creation prompt + reused launch_app + honest reply -> MUST NOT trigger creation nudge
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "c1".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            MockReply::Content("当前只是切回了已有的画图窗口，尚未新建空白页面。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![existing_canvas()],
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "800".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("新建画图页面").await;
        assert_eq!(out.steps, vec!["launch_app"]);
        let reqs = rec.lock().unwrap();
        assert!(
            !reqs.iter().any(|r| r.body.to_string().contains("SYSTEM VERIFY")),
            "honest reuse reply must not trigger unverified creation nudge"
        );
    }

    // E. Repeated identical reused launch_app -> stopped_by_repeat -> forced fallback summary
    // includes honest reuse note AND deterministically substitutes honest fallback if model still fabricates success!
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "r1".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            MockReply::ToolCalls(vec![(
                "r2".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            MockReply::ToolCalls(vec![(
                "r3".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            // Dishonest forced fallback summary claiming creation succeeded
            MockReply::Content("已为你新建画图页面。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![existing_canvas()],
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "800".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("新建画图页面").await;
        assert!(
            out.reply.contains("无法确认") && !out.reply.contains("已为你新建画图页面"),
            "dishonest forced fallback summary must be replaced with honest fallback, got: {}",
            out.reply
        );
        let reqs = rec.lock().unwrap();
        let saw_forced_summary_note = reqs.iter().any(|r| {
            r.body["messages"].as_array().is_some_and(|ms| {
                ms.iter().any(|m| {
                    m["content"].as_str().is_some_and(|s| {
                        s.contains("only launch_app succeeded in this turn")
                            && s.contains("do NOT claim a new document, page, canvas, or tab was created")
                    })
                })
            })
        });
        assert!(
            saw_forced_summary_note,
            "forced fallback summary after reused-only launch_app must include honest reuse note"
        );
    }

    // F. Model ignores the single SYSTEM VERIFY nudge and repeats false creation claim
    // -> deterministically replaced with honest fallback without another LLM call!
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "c1".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            MockReply::Content("已为你新建画图页面。".into()),
            MockReply::Content("已新建画图页面。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![existing_canvas()],
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "800".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("新建画图页面").await;
        assert!(
            out.reply.contains("无法确认") && out.reply.contains("已打开的应用窗口"),
            "repeated unsupported creation claim after nudge must substitute honest fallback, got: {}",
            out.reply
        );
        // 1 delegate + 1 launch + 1 initial reply + 1 post-nudge reply = 4 requests (no extra LLM call)
        assert_eq!(rec.lock().unwrap().len(), 4);
    }

    // G. Failed send_keys (Err) and user-cancelled click_point (ok=false, cancelled_by_user=true)
    // must NOT suppress unverified creation verification!
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "c1".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            MockReply::ToolCalls(vec![(
                "c2".into(),
                "send_keys".into(),
                json!({"window_id": "800", "chords": [{"key": "n", "mods": ["ctrl"]}]}),
            )]),
            MockReply::ToolCalls(vec![(
                "c3".into(),
                "click_point".into(),
                json!({"window_id": "800", "x": 500, "y": 500, "target": "Delete All Tasks", "refine": false}),
            )]),
            MockReply::Content("已为你新建画图页面。".into()),
            MockReply::Content("当前仅切回已有窗口，尚未新建空白页面。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![existing_canvas()],
            send_keys_errors: VecDeque::from(vec![Some("UIPI blocked".into())]),
            confirm_decision: Some(ConfirmDecision::Cancelled),
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "800".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("新建画图页面").await;
        assert!(out.reply.contains("已有窗口"));
        let reqs = rec.lock().unwrap();
        assert!(
            reqs.iter().any(|r| r.body.to_string().contains("SYSTEM VERIFY")),
            "failed send_keys + cancelled click must NOT suppress unverified creation guard"
        );
    }

    // H. Mixed fresh App A + reused App B in one turn STILL triggers guard for reused B,
    // while re-launching freshly created App A keeps fresh confirmation!
    {
        let fresh_a = WindowInfo {
            id: "810".into(),
            pid: 81,
            start: "s2".into(),
            exe: "C:\\Apps\\AppA.exe".into(),
            name: "AppA".into(),
            title: "AppA".into(),
            active: true,
            min: false,
            bounds: Some("0,0,800,600".into()),
            ..Default::default()
        };
        // H1: fresh App A followed by reused DrawApp B -> guard MUST trigger!
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "m1".into(),
                "launch_app".into(),
                json!({"name": "AppA"}),
            )]),
            MockReply::ToolCalls(vec![(
                "m2".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            MockReply::Content("已新建画图页面。".into()),
            MockReply::Content("仅切回了已有画图窗口，尚未新建页面。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![existing_canvas()],
            launch_app_override: Some(LaunchAppMockMode::Sequence(VecDeque::from(vec![
                LaunchAppMockMode::FreshWindow {
                    window: Box::new(fresh_a.clone()),
                },
                LaunchAppMockMode::ReuseById {
                    id: "800".into(),
                    focus_after: true,
                    refreshed_title: None,
                },
            ]))),
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let _ = engine.run("打开 AppA 并新建画图页面").await;
        assert!(
            rec.lock().unwrap().iter().any(|r| r.body.to_string().contains("SYSTEM VERIFY")),
            "fresh launch of unrelated AppA must NOT disable guard for reused DrawApp"
        );

        // H2: REVERSE order — reused DrawApp B followed by fresh App A -> guard MUST STILL trigger!
        let (url_rev, rec_rev) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "mr1".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            MockReply::ToolCalls(vec![(
                "mr2".into(),
                "launch_app".into(),
                json!({"name": "AppA"}),
            )]),
            MockReply::Content("已新建画图页面。".into()),
            MockReply::Content("仅切回了已有画图窗口，尚未新建页面。".into()),
        ])
        .await;
        let backend_rev = StatefulMockBackend::new(BackendState {
            windows: vec![existing_canvas()],
            launch_app_override: Some(LaunchAppMockMode::Sequence(VecDeque::from(vec![
                LaunchAppMockMode::ReuseById {
                    id: "800".into(),
                    focus_after: true,
                    refreshed_title: None,
                },
                LaunchAppMockMode::FreshWindow {
                    window: Box::new(fresh_a.clone()),
                },
            ]))),
            ..Default::default()
        });
        let engine_rev = make_engine(backend_rev, url_rev, false);
        let _ = engine_rev.run("新建画图页面并打开 AppA").await;
        assert!(
            rec_rev.lock().unwrap().iter().any(|r| r.body.to_string().contains("SYSTEM VERIFY")),
            "reused DrawApp followed by fresh AppA must remain guarded (order-independent)"
        );

        // H3: fresh App A followed by re-launching App A (same window_id & PID) -> stays fresh, NO nudge!
        let (url2, rec2) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "s1".into(),
                "launch_app".into(),
                json!({"name": "AppA"}),
            )]),
            MockReply::ToolCalls(vec![(
                "s2".into(),
                "launch_app".into(),
                json!({"name": "AppA"}),
            )]),
            MockReply::Content("已新建画图页面。".into()),
        ])
        .await;
        let backend2 = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Browser")],
            launch_app_override: Some(LaunchAppMockMode::Sequence(VecDeque::from(vec![
                LaunchAppMockMode::FreshWindow {
                    window: Box::new(fresh_a),
                },
                LaunchAppMockMode::ReuseById {
                    id: "810".into(),
                    focus_after: true,
                    refreshed_title: None,
                },
            ]))),
            ..Default::default()
        });
        let engine2 = make_engine(backend2, url2, false);
        let _ = engine2.run("新建画图页面").await;
        assert!(
            !rec2.lock().unwrap().iter().any(|r| r.body.to_string().contains("SYSTEM VERIFY")),
            "re-launching the SAME freshly created window must stay confirmed fresh"
        );
    }

    // I. Focus mismatch on launch_app invalidates stale visual cache so draw_path on target B
    // cannot use window A's earlier screenshot!
    {
        use image::{ImageFormat, Rgb, RgbImage};
        use std::io::Cursor;
        let img = RgbImage::from_pixel(320, 200, Rgb([240, 240, 240]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        let png = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        );
        let mut bg_draw = existing_canvas();
        bg_draw.active = false;

        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            // Capture screenshot of Foreground Browser (id=100)
            MockReply::ToolCalls(vec![(
                "v1".into(),
                "screenshot".into(),
                json!({"full_screen": false}),
            )]),
            // launch_app returns unfocused DrawApp (id=800, focused_after=false)
            MockReply::ToolCalls(vec![(
                "v2".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            // Attempting draw_path on id=800 without screenshotting id=800 must be rejected!
            MockReply::ToolCalls(vec![(
                "v3".into(),
                "draw_path".into(),
                json!({
                    "window_id": "800",
                    "strokes": [{"points": [[200, 200], [400, 300]]}]
                }),
            )]),
            MockReply::Content("需要先对目标绘图窗口截图。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Foreground Browser"), bg_draw],
            capture_frames: VecDeque::from(vec![png]),
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "800".into(),
                focus_after: false,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let _ = engine.run("打开绘图工具并画一条线").await;
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            !actions.iter().any(|a| a.starts_with("stroke_paths:")),
            "draw_path must NOT execute using another window's stale screenshot, actions={:?}",
            actions
        );
        let reqs = rec.lock().unwrap();
        let saw_shot_required_err = reqs.iter().any(|r| {
            r.body["messages"].as_array().is_some_and(|ms| {
                ms.iter().any(|m| {
                    m["role"] == "tool"
                        && m["tool_call_id"] == "v3"
                        && m["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("capture a live screenshot"))
                })
            })
        });
        assert!(
            saw_shot_required_err,
            "draw_path on window 800 after focus-mismatched launch_app must return screenshot-required error"
        );
    }

    // J. Cross-window launch_app clears window-bound last_region so a subsequent click_point on
    // window B is NOT remapped using window A's crop region; and same-window focus mismatch
    // (reused_existing=true, focused_after=false) emits focus-honest fallback (never claims "已切回")!
    {
        use image::{ImageFormat, Rgb, RgbImage};
        use std::io::Cursor;
        let img = RgbImage::from_pixel(320, 200, Rgb([235, 235, 235]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        let png = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        );
        let mut bg_draw = existing_canvas();
        bg_draw.active = false;

        let (url, _rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            // Take a region screenshot on window A (id=100) -> sets last_region = [400, 400, 800, 800]
            MockReply::ToolCalls(vec![(
                "rg1".into(),
                "screenshot".into(),
                json!({"region": [400, 400, 800, 800]}),
            )]),
            // Launch window B (id=800) -> must clear last_region!
            MockReply::ToolCalls(vec![(
                "rg2".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            // Click (100, 100) on window B: if stale last_region=[400,400,800,800] survived,
            // remap_out_of_region_local_coords would remap (100, 100) into (440, 440)!
            MockReply::ToolCalls(vec![(
                "rg3".into(),
                "click_point".into(),
                json!({"window_id": "800", "x": 100, "y": 100, "refine": false}),
            )]),
            MockReply::Content("已点击目标窗口左上角。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Foreground Browser"), bg_draw],
            capture_frames: VecDeque::from(vec![png.clone(), png.clone()]),
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "800".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let _ = engine.run("打开绘图工具并点击左上角").await;
        let actions = backend.st.lock().unwrap().actions.clone();
        // Unremapped normalized (100,100) stays exact (100,100), whereas stale region
        // [400,400,800,800] remap would have shifted it to (440, 440)!
        assert!(
            actions.iter().any(|a| a == "click_rel:800:100,100"),
            "click_point on window B must NOT be remapped by window A's stale last_region, actions={:?}",
            actions
        );

        // J2: Start with A (100) focused -> screenshot(window_id=800, region=[400,400,800,800])
        // focuses B without changing last_active_win_id -> launch_app(Browser=100) MUST still
        // invalidate B's crop so click_point(100, 100) on A is NOT remapped to (440, 440)!
        let (url_ab, _rec_ab) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "ab1".into(),
                "screenshot".into(),
                json!({"window_id": "800", "region": [400, 400, 800, 800]}),
            )]),
            MockReply::ToolCalls(vec![(
                "ab2".into(),
                "launch_app".into(),
                json!({"name": "Browser"}),
            )]),
            MockReply::ToolCalls(vec![(
                "ab3".into(),
                "click_point".into(),
                json!({"window_id": "100", "x": 100, "y": 100, "refine": false}),
            )]),
            MockReply::Content("已点击浏览器左上角。".into()),
        ])
        .await;
        let mut bg_draw_ab = existing_canvas();
        bg_draw_ab.active = false;
        let backend_ab = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Browser A"), bg_draw_ab],
            capture_frames: VecDeque::from(vec![png.clone(), png.clone()]),
            launch_app_override: Some(LaunchAppMockMode::ReuseById {
                id: "100".into(),
                focus_after: true,
                refreshed_title: None,
            }),
            ..Default::default()
        });
        let engine_ab = make_engine(backend_ab.clone(), url_ab, false);
        let _ = engine_ab.run("查看绘图区域后回到浏览器点击左上角").await;
        let actions_ab = backend_ab.st.lock().unwrap().actions.clone();
        assert!(
            actions_ab.iter().any(|a| a == "click_rel:100:100,100"),
            "launch_app back to A after region screenshot of B must clear B's crop, actions={:?}",
            actions_ab
        );

        // J3: True same-window focus mismatch — start with wid=800 ACTIVE (last_active_win_id="800"),
        // capture screenshot on 800, then launch_app returns wid=800 (reused_existing=true) while
        // window 100 steals focus (focused_after=false):
        // (1) same-window last_visual MUST be invalidated so draw_path on 800 is rejected;
        // (2) repeated false creation claim returns focus-honest fallback (never claims "已切回")!
        let (url_uf, rec_uf) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "uf0".into(),
                "screenshot".into(),
                json!({"full_screen": false}),
            )]),
            MockReply::ToolCalls(vec![(
                "uf1".into(),
                "launch_app".into(),
                json!({"name": "DrawApp"}),
            )]),
            MockReply::ToolCalls(vec![(
                "uf2".into(),
                "draw_path".into(),
                json!({
                    "window_id": "800",
                    "strokes": [{"points": [[200, 200], [400, 300]]}]
                }),
            )]),
            MockReply::Content("已为你新建画图页面。".into()),
            MockReply::Content("已新建画图页面。".into()),
        ])
        .await;
        let mut bg_stealer = browser_win("Stealing Window");
        bg_stealer.active = false;
        let backend_uf = StatefulMockBackend::new(BackendState {
            windows: vec![existing_canvas(), bg_stealer],
            capture_frames: VecDeque::from(vec![png]),
            launch_app_override: Some(LaunchAppMockMode::ReuseByIdFocusStolen {
                id: "800".into(),
                stolen_by_id: "100".into(),
            }),
            ..Default::default()
        });
        let engine_uf = make_engine(backend_uf.clone(), url_uf, false);
        let out_uf = engine_uf.run("新建画图页面").await;
        let uf_actions = backend_uf.st.lock().unwrap().actions.clone();
        assert!(
            !uf_actions.iter().any(|a| a.starts_with("stroke_paths:")),
            "same-window focus mismatch must invalidate last_visual before draw_path, actions={:?}",
            uf_actions
        );
        let saw_uf_shot_err = rec_uf.lock().unwrap().iter().any(|r| {
            r.body["messages"].as_array().is_some_and(|ms| {
                ms.iter().any(|m| {
                    m["role"] == "tool"
                        && m["tool_call_id"] == "uf2"
                        && m["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("capture a live screenshot"))
                })
            })
        });
        assert!(
            saw_uf_shot_err,
            "same-window focus mismatch must force fresh screenshot before draw_path"
        );
        assert!(
            out_uf.reply.contains("未能确认该窗口已激活")
                && !out_uf.reply.contains("已切回")
                && !out_uf.reply.contains("已新建画图页面"),
            "focus-mismatched reused launch fallback must not fabricate focus success, got: {}",
            out_uf.reply
        );
    }
}

#[tokio::test]
async fn e2e_compact_fills_rich_text_document_and_aborts_paste_when_click_fails() {
    // Part A: Rich-text editor Document without ValuePattern (value_writable=false, text_editable=true)
    // remains projected and fillable in Compact Planner via click_uia + paste_text.
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        MockReply::Content(
            r#"{"note":"fill editor document","fill":1,"text":"meeting notes","final":true}"#.into(),
        ),
    ])
    .await;

    let mut editor_win = browser_win("notes.txt - Editor");
    editor_win.control = Some("ControlType.Document".into());
    let editable_doc_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "notes.txt - Editor".into(),
        bounds: "0,0,1000,700".into(),
        truncated: false,
        elements: vec![UiaElement {
            key: "doc_body".into(),
            kind: "Document".into(),
            name: "Text Editor".into(),
            value: None,
            focused: true,
            enabled: true,
            value_writable: false,
            text_editable: true,
            invoke_pattern: false,
            select_pattern: false,
            selected: false,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: Some([10, 60, 990, 690]),
        }],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![editor_win.clone()],
        uia_snapshots: VecDeque::from(vec![editable_doc_snap.clone()]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_full_fast_engine(backend.clone(), url, false);
    let out = engine.run("type meeting notes").await;
    assert_eq!(out.route, "controls");
    assert_eq!(out.compact_calls, 1);
    {
        let st = backend.st.lock().unwrap();
        assert!(
            st.actions.iter().any(|a| a == "paste:100:meeting notes"),
            "expected paste into editable Document, got {:?}",
            st.actions
        );
    }
    {
        let reqs = rec.lock().unwrap();
        let compact_screen = reqs[1].body["messages"]
            .as_array()
            .and_then(|m| m.last())
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        assert!(
            compact_screen.contains("\"Document\""),
            "rich-text Document with text_editable=true must be projected to Compact Planner: {compact_screen}"
        );
    }

    // Part B: When click_uia fails (fail_uia_actions=true), Compact Planner MUST NOT paste blindly
    let (url_fail, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"op":"controls","ref":"w0"}"#.into()),
        MockReply::Content(
            r#"{"note":"fill editor document","fill":1,"text":"meeting notes","final":true}"#.into(),
        ),
        MockReply::Content("Could not focus the document.".into()),
    ])
    .await;
    let backend_fail = StatefulMockBackend::new(BackendState {
        windows: vec![editor_win],
        uia_snapshots: VecDeque::from(vec![editable_doc_snap]),
        fail_uia_actions: true,
        mutate_on_action: true,
        ..Default::default()
    });
    let engine_fail = make_full_fast_engine(backend_fail.clone(), url_fail, false);
    let out_fail = engine_fail.run("type meeting notes").await;
    assert_eq!(out_fail.route, "controls->agent");
    {
        let st = backend_fail.st.lock().unwrap();
        assert!(
            !st.actions.iter().any(|a| a.starts_with("paste:")),
            "failed click_uia must abort paste instead of typing into wrong focus: {:?}",
            st.actions
        );
    }
}

#[tokio::test]
async fn e2e_agent_rejects_readonly_document_fill_and_never_auto_targets_password_edit() {
    // Part A: Agent act_control(action="fill") targeting a read-only Document must be rejected
    // BEFORE set_value_uia, click_uia, Ctrl+A, or paste_text.
    let (url_ro, rec_ro) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":false,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "act_control".into(),
            json!({"window_id": "100", "key": "ro_doc", "action": "fill", "text": "hello"}),
        )]),
        MockReply::Content("Cannot fill a read-only web page Document.".into()),
    ])
    .await;

    let ro_doc_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Article - Browser".into(),
        bounds: "0,0,1200,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "ro_doc".into(),
                kind: "Document".into(),
                name: "Article".into(),
                value: Some("https://example.org".into()),
                focused: true,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([0, 80, 1200, 760]),
            },
            UiaElement {
                key: "btn_ok".into(),
                kind: "Button".into(),
                name: "Next".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([200, 300, 320, 340]),
            },
        ],
    };
    let backend_ro = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Article - Browser")],
        uia_snapshots: VecDeque::from(vec![ro_doc_snap.clone(), ro_doc_snap.clone()]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine_ro = make_engine(backend_ro.clone(), url_ro, false);
    let out_ro = engine_ro.run("type hello on page").await;
    assert_eq!(out_ro.steps, vec!["act_control"]);
    {
        let st = backend_ro.st.lock().unwrap();
        assert!(
            !st.actions.iter().any(|a| {
                a.starts_with("setval:")
                    || a.starts_with("click_uia:")
                    || a.starts_with("keys:")
                    || a.starts_with("paste:")
            }),
            "read-only Document fill must never dispatch UIA mutation, Ctrl+A, or paste: {:?}",
            st.actions
        );
    }
    {
        let reqs_ro = rec_ro.lock().unwrap();
        let saw_ro_error = reqs_ro.iter().any(|r| {
            r.body["messages"].as_array().is_some_and(|ms| {
                ms.iter().any(|m| {
                    m["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("read-only Document"))
                })
            })
        });
        assert!(saw_ro_error, "expected read-only Document error in tool result");
    }

    // Part B: paste_text on a window containing a read-only Document and a writable password Edit
    // must NEVER implicitly click any UIA control (including password Edit or read-only Document);
    // it dispatches directly into the currently focused field without stealing focus.
    let (url_pwd, _) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":false,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "paste_text".into(),
            json!({"window_id": "100", "text": "hello"}),
        )]),
        MockReply::Content("Done.".into()),
    ])
    .await;
    let mut login_win = browser_win("Sign In");
    login_win.control = Some("ControlType.Button".into());
    let pwd_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Sign In".into(),
        bounds: "0,0,1000,700".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "ro_doc".into(),
                kind: "Document".into(),
                name: "Sign In".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([0, 80, 1000, 680]),
            },
            UiaElement {
                key: "pwd_edit".into(),
                kind: "Edit".into(),
                name: "Password".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: true,
                text_editable: false,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: true,
                inside_doc: true,
                shallow: false,
                bounds: Some([100, 200, 400, 240]),
            },
            UiaElement {
                key: "submit_btn".into(),
                kind: "Button".into(),
                name: "Sign In".into(),
                value: None,
                focused: true,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([100, 260, 240, 300]),
            },
            UiaElement {
                key: "help_btn".into(),
                kind: "Button".into(),
                name: "Help".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: Some([260, 260, 360, 300]),
            },
        ],
    };
    let backend_pwd = StatefulMockBackend::new(BackendState {
        windows: vec![login_win],
        uia_snapshots: VecDeque::from(vec![pwd_snap.clone(), pwd_snap]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine_pwd = make_engine(backend_pwd.clone(), url_pwd, false);
    let out_pwd = engine_pwd.run("type hello").await;
    assert_eq!(out_pwd.steps, vec!["paste_text"]);
    {
        let st = backend_pwd.st.lock().unwrap();
        assert!(
            !st.actions.iter().any(|a| a.starts_with("click_uia:")),
            "paste_text must never auto-click read-only Document or password Edit: {:?}",
            st.actions
        );
        assert_eq!(
            st.actions
                .iter()
                .filter(|a| a.as_str() == "paste:100:hello")
                .count(),
            1,
            "paste_text must dispatch directly to the currently focused field: {:?}",
            st.actions
        );
    }

    // Part C: act_control(action="fill") on an editable Document with fail_uia_actions=true
    // must abort cleanly without pasting when UIA focus/set_value fails (while paste_text itself
    // never calls click_uia to steal focus).
    let (url_abort, rec_abort) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":false,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "act_control".into(),
            json!({"window_id": "100", "key": "doc_body", "action": "fill", "text": "secret draft"}),
        )]),
        MockReply::Content("Could not focus editor.".into()),
    ])
    .await;
    let mut ribbon_win = browser_win("Draft.docx");
    ribbon_win.control = Some("ControlType.Button".into());
    let editable_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Draft.docx".into(),
        bounds: "0,0,1000,700".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "ribbon_btn".into(),
                kind: "Button".into(),
                name: "Bold".into(),
                value: None,
                focused: true,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([40, 20, 90, 50]),
            },
            UiaElement {
                key: "doc_body".into(),
                kind: "Document".into(),
                name: "Page 1".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: true,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: Some([20, 80, 980, 680]),
            },
        ],
    };
    let backend_abort = StatefulMockBackend::new(BackendState {
        windows: vec![ribbon_win],
        uia_snapshots: VecDeque::from(vec![editable_snap.clone(), editable_snap]),
        fail_uia_actions: true,
        mutate_on_action: true,
        ..Default::default()
    });
    let engine_abort = make_engine(backend_abort.clone(), url_abort, false);
    let out_abort = engine_abort.run("write secret draft").await;
    assert_eq!(out_abort.steps, vec!["act_control"]);
    {
        let st = backend_abort.st.lock().unwrap();
        assert!(
            st.actions.iter().any(|a| a == "click_uia:100:doc_body"),
            "act_control(fill) must attempt click_uia on editable Document when set_value fails: {:?}",
            st.actions
        );
        assert!(
            !st.actions.iter().any(|a| a.starts_with("paste:")),
            "act_control(fill) must abort without pasting when click_uia fails: {:?}",
            st.actions
        );
    }
    {
        let reqs_abort = rec_abort.lock().unwrap();
        let saw_fill_fail = reqs_abort.iter().any(|r| {
            r.body["messages"].as_array().is_some_and(|ms| {
                ms.iter().any(|m| {
                    m["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("act_control failed for key 'doc_body'"))
                })
            })
        });
        assert!(
            saw_fill_fail,
            "expected act_control failure error when click_uia fails in act_control(fill)"
        );
    }

    // Part D: act_control(action="fill") rejects destructive non-input Button AND fails closed
    // when the target key is missing from the snapshot (zero mutation dispatched).
    let (url_guard, rec_guard) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":false,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "act_control".into(),
            json!({"window_id": "100", "key": "btn_del", "action": "fill", "text": "x"}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "act_control".into(),
            json!({"window_id": "100", "key": "missing_key", "action": "fill", "text": "x"}),
        )]),
        MockReply::Content("Refused unsafe fills.".into()),
    ])
    .await;
    let guard_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Settings".into(),
        bounds: "0,0,1000,700".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "btn_del".into(),
                kind: "Button".into(),
                name: "Delete all".into(),
                enabled: true,
                invoke_pattern: true,
                bounds: Some([100, 100, 220, 140]),
                ..Default::default()
            },
            UiaElement {
                key: "btn_ok".into(),
                kind: "Button".into(),
                name: "Cancel".into(),
                enabled: true,
                invoke_pattern: true,
                bounds: Some([240, 100, 320, 140]),
                ..Default::default()
            },
        ],
    };
    let backend_guard = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Settings")],
        uia_snapshots: VecDeque::from(vec![guard_snap]),
        mutate_on_action: true,
        ..Default::default()
    });
    let engine_guard = make_engine(backend_guard.clone(), url_guard, false);
    let out_guard = engine_guard.run("fill delete button").await;
    assert_eq!(out_guard.steps, vec!["act_control", "act_control"]);
    {
        let st = backend_guard.st.lock().unwrap();
        assert!(
            !st.actions.iter().any(|a| {
                a.starts_with("setval:")
                    || a.starts_with("click_uia:")
                    || a.starts_with("keys:")
                    || a.starts_with("paste:")
            }),
            "unsafe Button fill and missing-key fill must never mutate: {:?}",
            st.actions
        );
    }
    {
        let reqs_g = rec_guard.lock().unwrap();
        let all_text: String = reqs_g
            .iter()
            .filter_map(|r| r.body["messages"].as_array())
            .flatten()
            .filter_map(|m| m["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            all_text.contains("not a fillable input control"),
            "expected non-fillable Button error: {all_text}"
        );
        assert!(
            all_text.contains("not found in window"),
            "expected fail-closed missing-key error: {all_text}"
        );
    }
}

#[tokio::test]
async fn e2e_draw_path_tri_state_hint_early_nudge_and_no_false_confirmed_draw_visual() {
    use kv_core::agent::AgentSession;
    use kv_core::engine::TurnTelemetry;
    use kv_core::kv_client::KvMemClient;
    use kv_core::planner::worker::BackgroundWorkerManager;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let png_canvas = make_solid_png_data_url(320, 200, [240, 240, 240]);
    let same_gray = (480u32, 300u32, vec![240u8; 480 * 300]);

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "draw_path".into(),
            json!({
                "strokes": [{"points": [[200, 300], [400, 500]]}]
            }),
        )]),
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "draw_path".into(),
            json!({
                "strokes": [{"points": [[300, 400], [500, 600]]}]
            }),
        )]),
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "draw_path".into(),
            json!({
                "strokes": [{"points": [[250, 350], [450, 550]]}]
            }),
        )]),
        MockReply::Content("未成功画出笔画，无法继续绘制，请检查画布与工具模式。".into()),
    ])
    .await;

    let win = browser_win("Canvas App");
    let mut title_seq: VecDeque<String> = VecDeque::new();
    // 3 polls during tc1 + 3 polls during tc2 + 1 before_win poll on tc3 stay "Canvas App";
    // then post-stroke poll on tc3 flickers title to "Canvas App *".
    for _ in 0..7 {
        title_seq.push_back("Canvas App".into());
    }
    title_seq.push_back("Canvas App *".into());
    title_seq.push_back("Canvas App *".into());

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![substantive_uia_snap("100", "Canvas App")]),
        mutate_on_action: false,
        capture_frames: VecDeque::from(vec![
            png_canvas.clone(),
            png_canvas.clone(),
            png_canvas.clone(),
            png_canvas,
        ]),
        capture_gray_frames: VecDeque::from(vec![same_gray; 9]),
        title_sequence_on_poll: title_seq,
        ..Default::default()
    });

    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url.clone();
    cfg.kvcache_enabled = false;
    cfg.verify_enabled = true;
    let kv = KvMemClient::new(&url, false, true);
    let workers = Arc::new(BackgroundWorkerManager::new());
    let telemetry = TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
    let mut sess = AgentSession::new();

    let res = sess
        .run_turn(
            backend.as_ref(),
            &kv,
            &cfg,
            "画两条线",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(
        res.steps,
        vec!["screenshot", "draw_path", "draw_path", "draw_path"]
    );

    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 5);

    let last_tool_json = |req_idx: usize| -> Value {
        let content = agent_reqs[req_idx].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        serde_json::from_str(content).unwrap()
    };

    // tc1: valid aligned before+after gray unchanged -> unchanged/draw_visual + hint
    let r1 = last_tool_json(2);
    assert_eq!(r1["ok"], json!(true));
    assert_eq!(r1["visual_changed"], json!(false));
    assert_eq!(r1["screen_changed"], json!(false));
    assert_eq!(r1["verify"], json!("unchanged/draw_visual"));
    let h1 = r1["hint"].as_str().expect("unchanged draw_path must emit hint");
    assert!(h1.contains("[200,300,400,500]"), "hint={h1}");
    assert!(h1.contains("editable surface"), "hint={h1}");
    assert!(!h1.contains("UI or title changed"), "hint={h1}");

    // tc2: 2nd confirmed unchanged draw_path triggers early generic SYSTEM CHECK
    let r2 = last_tool_json(3);
    assert_eq!(r2["verify"], json!("unchanged/draw_visual"));
    let msgs_before_tc3 = agent_reqs[3].body["messages"].as_array().unwrap();
    let saw_early_check = msgs_before_tc3.iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("SYSTEM CHECK") && s.contains("unchanged/draw_visual"))
    });
    assert!(
        saw_early_check,
        "expected early SYSTEM CHECK after 2nd unchanged draw_path"
    );

    // tc3: title flickered alone without any drawn stroke pixels -> NEVER confirmed/draw_visual(0px)!
    let r3 = last_tool_json(4);
    assert_eq!(r3["visual_changed"], json!(false));
    assert_eq!(r3["screen_changed"], json!(true));
    assert_eq!(r3["title_changed"], json!(true));
    assert_eq!(r3["verify"], json!("confirmed/window_change"));
    let h3 = r3["hint"]
        .as_str()
        .expect("title flicker with unchanged strokes must still emit hint");
    assert!(h3.contains("UI or title changed"), "hint={h3}");
}

#[tokio::test]
async fn e2e_draw_path_uncertain_verify_disabled_and_no_capture_skip_hint_and_streaks() {
    use kv_core::agent::AgentSession;
    use kv_core::engine::TurnTelemetry;
    use kv_core::kv_client::KvMemClient;
    use kv_core::planner::worker::BackgroundWorkerManager;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let png_canvas = make_solid_png_data_url(320, 200, [245, 245, 245]);
    let win = browser_win("Canvas App");

    // Case 1: verify_enabled == false -> verify="uncertain/verify_disabled", no hint, no streak nudge
    let (url1, rec1) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![("s0".into(), "screenshot".into(), json!({}))]),
        MockReply::ToolCalls(vec![(
            "d1".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[200, 300], [400, 300]]}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "d2".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[200, 400], [400, 400]]}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "d3".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[200, 500], [400, 500]]}]}),
        )]),
        MockReply::Content("已完成三条线绘制。".into()),
    ])
    .await;

    let backend1 = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![substantive_uia_snap("100", "Canvas App")]),
        mutate_on_action: false,
        capture_frames: VecDeque::from(vec![
            png_canvas.clone(),
            png_canvas.clone(),
            png_canvas.clone(),
            png_canvas.clone(),
        ]),
        ..Default::default()
    });
    let mut cfg1 = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg1.kvmem_url = url1.clone();
    cfg1.kvcache_enabled = false;
    cfg1.verify_enabled = false;
    let kv1 = KvMemClient::new(&url1, false, true);
    let workers = Arc::new(BackgroundWorkerManager::new());
    let telemetry = TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
    let mut sess1 = AgentSession::new();
    let res1 = sess1
        .run_turn(
            backend1.as_ref(),
            &kv1,
            &cfg1,
            "画三条线",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(
        res1.steps,
        vec!["screenshot", "draw_path", "draw_path", "draw_path"]
    );
    {
        let reqs1 = rec1.lock().unwrap();
        let agent_reqs1: Vec<&RecordedRequest> = reqs1
            .iter()
            .filter(|r| r.body.get("tools").is_some())
            .collect();
        assert_eq!(agent_reqs1.len(), 5);
        for req in &agent_reqs1[2..=4] {
            let msgs = req.body["messages"].as_array().unwrap();
            let tool_str = msgs
                .iter()
                .rev()
                .find(|m| m["role"] == "tool")
                .unwrap()["content"]
                .as_str()
                .unwrap();
            let v: Value = serde_json::from_str(tool_str).unwrap();
            assert_eq!(v["verify"], json!("uncertain/verify_disabled"));
            assert!(v.get("hint").is_none(), "uncertain verify must not emit hint: {v}");
            assert!(
                !msgs.iter().any(|m| {
                    m["role"] == "user"
                        && m["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("SYSTEM CHECK"))
                }),
                "verify_disabled must not trigger confirmed no-change SYSTEM CHECK"
            );
        }
    }

    // Case 2: verify_enabled == true, but post-stroke gray capture fails -> uncertain/no_capture
    let (url2, rec2) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![("s0".into(), "screenshot".into(), json!({}))]),
        MockReply::ToolCalls(vec![(
            "d1".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[200, 300], [400, 300]]}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "d2".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[200, 400], [400, 400]]}]}),
        )]),
        MockReply::Content("完成。".into()),
    ])
    .await;

    let backend2 = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![substantive_uia_snap("100", "Canvas App")]),
        mutate_on_action: false,
        // Only initial screenshot returns valid PNG; subsequent captures return stub -> decode fails.
        capture_frames: VecDeque::from(vec![png_canvas]),
        // One valid before_gray for d1, then empty -> post-stroke capture fails on d1 & d2.
        capture_gray_frames: VecDeque::from(vec![(480, 300, vec![240u8; 480 * 300])]),
        ..Default::default()
    });
    let mut cfg2 = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg2.kvmem_url = url2.clone();
    cfg2.kvcache_enabled = false;
    cfg2.verify_enabled = true;
    let kv2 = KvMemClient::new(&url2, false, true);
    let mut sess2 = AgentSession::new();
    let res2 = sess2
        .run_turn(
            backend2.as_ref(),
            &kv2,
            &cfg2,
            "画两条线",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(res2.steps, vec!["screenshot", "draw_path", "draw_path"]);
    let reqs2 = rec2.lock().unwrap();
    let agent_reqs2: Vec<&RecordedRequest> = reqs2
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs2.len(), 4);
    for req in &agent_reqs2[2..=3] {
        let msgs = req.body["messages"].as_array().unwrap();
        let tool_str = msgs
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let v: Value = serde_json::from_str(tool_str).unwrap();
        assert_eq!(v["verify"], json!("uncertain/no_capture"));
        assert!(v.get("hint").is_none(), "no_capture must not emit hint: {v}");
        assert!(
            !msgs.iter().any(|m| {
                m["role"] == "user"
                    && m["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("SYSTEM CHECK"))
            }),
            "no_capture must not increment confirmed no-change streaks"
        );
    }
}

#[tokio::test]
async fn e2e_same_batch_screenshot_and_draw_path_takes_post_draw_shot_and_tracks_action_since_shot()
{
    use kv_core::agent::AgentSession;
    use kv_core::engine::TurnTelemetry;
    use kv_core::kv_client::KvMemClient;
    use kv_core::planner::worker::BackgroundWorkerManager;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let png_before = make_solid_png_data_url(320, 200, [245, 245, 245]);
    let png_after = make_solid_png_data_url(320, 200, [180, 180, 180]);
    let gray_before = (480u32, 300u32, vec![245u8; 480 * 300]);
    let gray_after = (480u32, 300u32, vec![180u8; 480 * 300]);
    let win = browser_win("Canvas App");

    // Subcase A: same-batch [screenshot, draw_path] with post-draw capture succeeding
    let (url_ok, rec_ok) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![
            ("tc0".into(), "screenshot".into(), json!({})),
            (
                "tc1".into(),
                "draw_path".into(),
                json!({"strokes": [{"points": [[200, 300], [600, 500]]}]}),
            ),
        ]),
        MockReply::Content("已绘制并确认完成。".into()),
    ])
    .await;

    let backend_ok = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![substantive_uia_snap("100", "Canvas App")]),
        mutate_on_action: false,
        capture_frames: VecDeque::from(vec![png_before.clone(), png_after]),
        capture_gray_frames: VecDeque::from(vec![gray_before.clone(), gray_after.clone()]),
        ..Default::default()
    });
    let mut cfg_ok = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg_ok.kvmem_url = url_ok.clone();
    cfg_ok.kvcache_enabled = false;
    let kv_ok = KvMemClient::new(&url_ok, false, true);
    let workers = Arc::new(BackgroundWorkerManager::new());
    let telemetry = TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
    let mut sess_ok = AgentSession::new();
    let res_ok = sess_ok
        .run_turn(
            backend_ok.as_ref(),
            &kv_ok,
            &cfg_ok,
            "画一条线",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(res_ok.steps, vec!["screenshot", "draw_path"]);
    assert!(res_ok.reply.contains("已绘制并确认完成"));

    {
        let reqs_ok = rec_ok.lock().unwrap();
        let agent_reqs_ok: Vec<&RecordedRequest> = reqs_ok
            .iter()
            .filter(|r| r.body.get("tools").is_some())
            .collect();
        // Only 2 LLM calls (no false final_verify nudge since post-draw screenshot succeeded)
        assert_eq!(agent_reqs_ok.len(), 2);
        let msgs_ok = agent_reqs_ok[1].body["messages"].as_array().unwrap();
        let draw_receipt: Value = serde_json::from_str(
            msgs_ok
                .iter()
                .rev()
                .find(|m| m["role"] == "tool")
                .unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(draw_receipt["auto_screenshot"], json!(true));
        assert!(
            draw_receipt["verify"]
                .as_str()
                .is_some_and(|s| s.starts_with("confirmed/draw_visual(")),
            "expected confirmed/draw_visual, got: {draw_receipt}"
        );
        let last_user_parts = msgs_ok.last().unwrap()["content"].as_array().unwrap();
        let img_count = last_user_parts
            .iter()
            .filter(|p| p["type"] == "image_url")
            .count();
        assert_eq!(
            img_count, 2,
            "same-batch screenshot + draw_path must attach both pre-action and post-draw screenshots"
        );
    }

    // Subcase B: same-batch [screenshot, draw_path] where post-draw capture FAILS (empty string)
    // -> action_since_last_shot must NOT be cleared by the earlier pre-action screenshot!
    let (url_fail, rec_fail) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![
            ("tc0".into(), "screenshot".into(), json!({})),
            (
                "tc1".into(),
                "draw_path".into(),
                json!({"strokes": [{"points": [[200, 300], [600, 500]]}]}),
            ),
        ]),
        // Premature completion claim right after failed post-draw capture
        MockReply::Content("已经画好了。".into()),
        // After final_verify SYSTEM VERIFY nudge, take screenshot and reply
        MockReply::ToolCalls(vec![("tc2".into(), "screenshot".into(), json!({}))]),
        MockReply::Content("已截图确认绘制完成。".into()),
    ])
    .await;

    let backend_fail = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![substantive_uia_snap("100", "Canvas App")]),
        mutate_on_action: false,
        // tc0 screenshot succeeds; post-draw auto-shot returns empty string (capture failure); tc2 succeeds
        capture_frames: VecDeque::from(vec![png_before.clone(), String::new(), png_before]),
        capture_gray_frames: VecDeque::from(vec![gray_before, gray_after]),
        ..Default::default()
    });
    let mut cfg_fail = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg_fail.kvmem_url = url_fail.clone();
    cfg_fail.kvcache_enabled = false;
    let kv_fail = KvMemClient::new(&url_fail, false, true);
    let mut sess_fail = AgentSession::new();
    let res_fail = sess_fail
        .run_turn(
            backend_fail.as_ref(),
            &kv_fail,
            &cfg_fail,
            "画一条线",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(res_fail.steps, vec!["screenshot", "draw_path", "screenshot"]);
    let reqs_fail = rec_fail.lock().unwrap();
    let agent_reqs_fail: Vec<&RecordedRequest> = reqs_fail
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs_fail.len(), 4);
    let saw_unseen_verify = agent_reqs_fail[2].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("SYSTEM VERIFY"))
        });
    assert!(
        saw_unseen_verify,
        "failed post-draw auto-shot in same batch must keep action_since_last_shot=true for final_verify"
    );
}

#[tokio::test]
async fn e2e_cycle_guard_allows_10_page_scroll_reading_and_stops_variable_revisit_loop() {
    use kv_core::agent::AgentSession;
    use kv_core::engine::TurnTelemetry;
    use kv_core::kv_client::KvMemClient;
    use kv_core::planner::worker::BackgroundWorkerManager;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let win = browser_win("Long Document");
    let workers = Arc::new(BackgroundWorkerManager::new());
    let telemetry = TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));

    // Part A: 10-page continuous screenshot -> scroll down reading (0 false-positives!)
    let mut replies_a = Vec::new();
    let mut pngs_a = VecDeque::new();
    let mut grays_a = VecDeque::new();
    for page in 0..10usize {
        let s_shade = (30 + page * 20) as u8;
        let r_shade = (40 + page * 20) as u8;
        replies_a.push(MockReply::ToolCalls(vec![(
            format!("s{page}"),
            "screenshot".into(),
            json!({}),
        )]));
        replies_a.push(MockReply::ToolCalls(vec![(
            format!("r{page}"),
            "scroll".into(),
            json!({"direction": "down", "lines": 4}),
        )]));
        // screenshot capture + post-scroll auto-screenshot capture
        pngs_a.push_back(make_solid_png_data_url(240, 160, [s_shade, s_shade, s_shade]));
        pngs_a.push_back(make_solid_png_data_url(240, 160, [r_shade, r_shade, r_shade]));
        // scroll exec fast gray check sees changed shade -> visual_changed=true
        grays_a.push_back((240, 160, vec![r_shade; 240 * 160]));
    }
    replies_a.push(MockReply::Content("已完成 10 页连续滚动阅读。".into()));

    let (url_a, rec_a) = spawn_mock_kvmem(replies_a).await;
    let backend_a = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![substantive_uia_snap("100", "Long Document")]),
        mutate_on_action: false,
        capture_frames: pngs_a,
        capture_gray_frames: grays_a,
        ..Default::default()
    });
    let mut cfg_a = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg_a.kvmem_url = url_a.clone();
    cfg_a.kvcache_enabled = false;
    let kv_a = KvMemClient::new(&url_a, false, true);
    let mut sess_a = AgentSession::new();
    let res_a = sess_a
        .run_turn(
            backend_a.as_ref(),
            &kv_a,
            &cfg_a,
            "逐页浏览长文档",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(res_a.steps.len(), 20);
    assert!(res_a.reply.contains("10 页连续滚动阅读"));
    {
        let reqs_a = rec_a.lock().unwrap();
        let any_cycle_nudge_a = reqs_a.iter().any(|r| {
            r.body["messages"]
                .as_array()
                .is_some_and(|ms| {
                    ms.iter().any(|m| {
                        m["role"] == "user"
                            && m["content"]
                                .as_str()
                                .is_some_and(|s| s.contains("SYSTEM CHECK"))
                    })
                })
        });
        assert!(
            !any_cycle_nudge_a,
            "10-page continuous screenshot -> scroll reading must have 0 false-positive nudges"
        );
    }

    // Part B: Variable-length revisit loop A S R R R | A S R | A S R | A S R
    // Step 11 triggers Nudge (temp=0.2), step 14 triggers Stop with stopped_by_repeat=true.
    let mut replies_b = Vec::new();
    let mut seq_b: Vec<(&str, Value)> = Vec::new();
    // Cycle 1: A S R R R
    seq_b.push(("act_control", json!({"key": "btn_ok"})));
    seq_b.push(("screenshot", json!({})));
    seq_b.push(("scroll", json!({"direction": "down", "lines": 4})));
    seq_b.push(("scroll", json!({"direction": "down", "lines": 6})));
    seq_b.push(("scroll", json!({"direction": "down", "lines": 4})));
    // Cycles 2, 3, 4: A S R each
    for _ in 0..3 {
        seq_b.push(("act_control", json!({"key": "btn_ok"})));
        seq_b.push(("screenshot", json!({})));
        seq_b.push(("scroll", json!({"direction": "down", "lines": 4})));
    }
    for (i, (tool, args)) in seq_b.iter().enumerate() {
        replies_b.push(MockReply::ToolCalls(vec![(
            format!("b{i}"),
            (*tool).into(),
            args.clone(),
        )]));
    }
    // Empty summary reply so fallback message verifies stopped_by_repeat=true (NOT 28-step cap!)
    replies_b.push(MockReply::Content(String::new()));

    let png_top = make_solid_png_data_url(240, 160, [110, 110, 110]);
    let png_scrolled = make_solid_png_data_url(240, 160, [170, 170, 170]);
    // Provide revisiting PNGs: every S returns png_top, every R auto-shot returns png_scrolled
    let mut pngs_b = VecDeque::new();
    let mut grays_b = VecDeque::new();
    for (tool, _) in &seq_b {
        if *tool == "screenshot" {
            pngs_b.push_back(png_top.clone());
        } else if *tool == "scroll" {
            grays_b.push_back((240, 160, vec![170u8; 240 * 160]));
            pngs_b.push_back(png_scrolled.clone());
        }
    }

    let (url_b, rec_b) = spawn_mock_kvmem(replies_b).await;
    let backend_b = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![substantive_uia_snap("100", "Long Document")]),
        mutate_on_action: false,
        capture_frames: pngs_b,
        capture_gray_frames: grays_b,
        ..Default::default()
    });
    let mut cfg_b = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg_b.kvmem_url = url_b.clone();
    cfg_b.kvcache_enabled = false;
    let kv_b = KvMemClient::new(&url_b, false, true);
    let mut sess_b = AgentSession::new();
    let res_b = sess_b
        .run_turn(
            backend_b.as_ref(),
            &kv_b,
            &cfg_b,
            "查找条目",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(res_b.steps.len(), 14, "expected Stop at step 14, got {:?}", res_b.steps);
    assert!(
        res_b.reply.contains("多次重复"),
        "Stop must set stopped_by_repeat=true so fallback does not claim 28-step cap, got: {}",
        res_b.reply
    );

    let reqs_b = rec_b.lock().unwrap();
    let agent_reqs_b: Vec<&RecordedRequest> = reqs_b
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    // Request right after step 11 (index 11) must contain the cycle SYSTEM CHECK and temp=0.2
    let nudge_req = agent_reqs_b[11];
    assert_eq!(nudge_req.body["temperature"], json!(0.2));
    let saw_cycle_nudge = nudge_req.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("SYSTEM CHECK") && s.contains("action loop"))
        });
    assert!(saw_cycle_nudge, "expected cycle SYSTEM CHECK after step 11");
}
#[tokio::test]
async fn e2e_saved_window_shot_allows_turn2_draw_path_without_extra_screenshot_and_isolates_click_point(
) {
    // Turn 1: clean full-window screenshot + draw_path + auto-screenshot on hybrid Paint window.
    // Turn 2: same window & exact same size (1600x1000) -> first-step draw_path succeeds
    //         immediately with 0 extra screenshot calls!
    // Turn 3: blind click_point on the same window is STILL rejected (proving cross-turn
    //         SavedWindowShot NEVER leaks into last_visual / require_fresh_screenshot / click_point).
    let png1 = make_solid_png_data_url(320, 200, [245, 245, 245]);
    let png2 = make_solid_png_data_url(320, 200, [220, 230, 240]);
    let png3 = make_solid_png_data_url(320, 200, [200, 210, 225]);
    let png4 = make_solid_png_data_url(320, 200, [190, 200, 215]);

    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: screenshot -> draw_path -> reply
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "t1_s".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "t1_d".into(),
            "draw_path".into(),
            json!({
                "description": "sun circle",
                "strokes": [{"arc": {"cx": 300, "cy": 500, "rx": 60, "start_deg": 0, "end_deg": 360}}]
            }),
        )]),
        MockReply::Content("已完成第一轮太阳绘制。".into()),
        // Turn 2: direct first-step draw_path (ZERO screenshot tool call!) -> reply
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "t2_d".into(),
            "draw_path".into(),
            json!({
                "description": "moon arc",
                "strokes": [{"bezier": [[620, 360], [500, 440], [500, 560], [620, 640]]}]
            }),
        )]),
        MockReply::Content("已完成第二轮月亮绘制。".into()),
        // Turn 3: blind click_point must STILL be rejected until explicit screenshot()
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "t3_blind_click".into(),
            "click_point".into(),
            json!({"x": 450, "y": 215}),
        )]),
        MockReply::ToolCalls(vec![(
            "t3_s".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::ToolCalls(vec![(
            "t3_click_ok".into(),
            "click_point".into(),
            json!({"x": 420, "y": 273}),
        )]),
        MockReply::Content("已截图并完成点击。".into()),
    ])
    .await;

    let win = browser_win("无标题 - 画图");
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "无标题 - 画图"),
            substantive_uia_snap("100", "无标题 - 画图"),
            substantive_uia_snap("100", "无标题 - 画图"),
        ]),
        mutate_on_action: true,
        capture_frames: VecDeque::from(vec![png1, png2, png3, png4]),
        capture_gray_frames: VecDeque::from(vec![
            (4, 4, vec![240u8; 16]),
            (4, 4, vec![100u8; 16]),
            (4, 4, vec![240u8; 16]),
            (4, 4, vec![100u8; 16]),
        ]),
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);

    let out1 = engine.run("画一个太阳").await;
    assert_eq!(out1.steps, vec!["screenshot", "draw_path"]);
    let caps_after_t1 = backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .filter(|a| a.starts_with("cap_win:"))
        .count();
    assert_eq!(
        caps_after_t1, 2,
        "Turn 1 should capture explicit screenshot + post-draw auto-screenshot"
    );

    let out2 = engine.run("在右边画个月亮").await;
    assert_eq!(
        out2.steps,
        vec!["draw_path"],
        "Turn 2 must authorize first-step draw_path with 0 extra screenshot tool calls"
    );
    let caps_after_t2 = backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .filter(|a| a.starts_with("cap_win:"))
        .count();
    assert_eq!(
        caps_after_t2, 3,
        "Turn 2 should perform 0 pre-draw captures and 1 post-draw auto-screenshot"
    );

    let out3 = engine.run("点一下颜色按钮").await;
    assert_eq!(
        out3.steps,
        vec!["click_point", "screenshot", "click_point"],
        "Turn 3 blind click_point must STILL be rejected despite SavedWindowShot"
    );
    let actions = backend.st.lock().unwrap().actions.clone();
    assert!(
        !actions.iter().any(|a| a.contains("450,215")),
        "blind click_point must never execute: {:?}",
        actions
    );
    assert!(
        actions.iter().any(|a| a.contains("420,273")),
        "post-screenshot click_point must execute: {:?}",
        actions
    );

    // Verify Turn 2's draw_path succeeded cleanly with auto_screenshot=true.
    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    let t2_receipt_str = agent_reqs[4].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let t2_receipt: Value = serde_json::from_str(t2_receipt_str).unwrap();
    assert_eq!(t2_receipt["ok"], json!(true));
    assert_eq!(t2_receipt["strokes_drawn"], json!(1));
    assert_eq!(t2_receipt["auto_screenshot"], json!(true));
}

#[tokio::test]
async fn e2e_saved_window_shot_rejects_proportional_resize_identity_change_and_minimized_window() {
    use kv_core::agent::AgentSession;
    use kv_core::engine::TurnTelemetry;
    use kv_core::kv_client::KvMemClient;
    use kv_core::planner::worker::BackgroundWorkerManager;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let run_case = |mutate_win: Box<dyn FnOnce(&mut WindowInfo) + Send>| async move {
        let png1 = make_solid_png_data_url(320, 240, [240, 240, 240]);
        let (url, rec) = spawn_mock_kvmem(vec![
            // Turn 1: full-window screenshot on 800x600 window
            MockReply::ToolCalls(vec![(
                "t1_s".into(),
                "screenshot".into(),
                json!({"full_screen": false}),
            )]),
            MockReply::Content("Turn 1 observed.".into()),
            // Turn 2: attempts direct draw_path without screenshot -> must be rejected!
            MockReply::ToolCalls(vec![(
                "t2_d".into(),
                "draw_path".into(),
                json!({"strokes": [{"points": [[200, 200], [400, 400]]}]}),
            )]),
            MockReply::Content("需要先重新截图。".into()),
        ])
        .await;

        let mut win1 = browser_win("Paint 800x600");
        win1.bounds = Some("0,0,800,600".into());
        let mut win2 = win1.clone();
        mutate_win(&mut win2);

        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win1.clone()],
            uia_snapshots: VecDeque::from(vec![
                substantive_uia_snap("100", "Paint 800x600"),
                substantive_uia_snap("100", "Paint 800x600"),
            ]),
            capture_frames: VecDeque::from(vec![png1]),
            ..Default::default()
        });
        let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
        cfg.kvmem_url = url.clone();
        cfg.kvcache_enabled = false;
        let kv = KvMemClient::new(&url, false, true);
        let workers = Arc::new(BackgroundWorkerManager::new());
        let telemetry =
            TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
        let mut sess = AgentSession::new();

        let r1 = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "查看画布",
                None,
                None,
                Some(&win1),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert_eq!(r1.steps, vec!["screenshot"]);
        assert!(sess.has_saved_window_shot());

        // Apply window geometry/identity/minimized mutation before Turn 2.
        backend.st.lock().unwrap().windows = vec![win2.clone()];

        let r2 = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "直接画一条线",
                None,
                None,
                Some(&win2),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert_eq!(r2.steps, vec!["draw_path"]);
        assert!(
            !sess.has_saved_window_shot(),
            "stale shot must not be re-committed when rejected"
        );
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            !actions.iter().any(|a| a.starts_with("stroke_paths:")),
            "stroke_paths must NOT execute when window changed: {:?}",
            actions
        );

        let reqs = rec.lock().unwrap();
        let agent_reqs: Vec<&RecordedRequest> = reqs
            .iter()
            .filter(|r| r.body.get("tools").is_some())
            .collect();
        let err_msg = agent_reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            err_msg.contains("capture a live screenshot") || err_msg.contains("window not found"),
            "expected screenshot-required or window guard error, got: {err_msg}"
        );
    };

    // Case A: Proportional resize 800x600 -> 1600x1200 (identical 4:3 aspect ratio!)
    run_case(Box::new(|w| {
        w.bounds = Some("0,0,1600,1200".into());
    }))
    .await;

    // Case B: Window identity change (same id & bounds, different PID)
    run_case(Box::new(|w| {
        w.pid = 999;
    }))
    .await;

    // Case C: Minimized window
    run_case(Box::new(|w| {
        w.min = true;
    }))
    .await;
}

#[tokio::test]
async fn e2e_saved_window_shot_soft_ttl_triggers_proactive_turn2_refresh() {
    use kv_core::agent::AgentSession;
    use kv_core::engine::TurnTelemetry;
    use kv_core::kv_client::KvMemClient;
    use kv_core::planner::worker::BackgroundWorkerManager;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let png1 = make_solid_png_data_url(320, 200, [240, 240, 240]);
    let png2 = make_solid_png_data_url(320, 200, [215, 225, 235]);
    let png3 = make_solid_png_data_url(320, 200, [195, 205, 215]);

    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: full-window screenshot
        MockReply::ToolCalls(vec![(
            "t1_s".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::Content("Turn 1 observed.".into()),
        // Turn 2: soft-TTL expired -> Turn 2 proactively attaches fresh screenshot in turn1_visual,
        // so first-step draw_path executes immediately on the fresh frame!
        MockReply::ToolCalls(vec![(
            "t2_d".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[200, 200], [450, 450]]}]}),
        )]),
        MockReply::Content("已在刷新后的画面上完成绘制。".into()),
    ])
    .await;

    let win = browser_win("Canvas App");
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "Canvas App"),
            substantive_uia_snap("100", "Canvas App"),
        ]),
        mutate_on_action: true,
        capture_frames: VecDeque::from(vec![png1, png2, png3]),
        capture_gray_frames: VecDeque::from(vec![
            (4, 4, vec![240u8; 16]),
            (4, 4, vec![100u8; 16]),
        ]),
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url.clone();
    cfg.kvcache_enabled = false;
    let kv = KvMemClient::new(&url, false, true);
    let workers = Arc::new(BackgroundWorkerManager::new());
    let telemetry = TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
    let mut sess = AgentSession::new();
    sess.set_saved_window_shot_soft_ttl(Duration::ZERO);

    let r1 = sess
        .run_turn(
            backend.as_ref(),
            &kv,
            &cfg,
            "看看当前画布",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(r1.steps, vec!["screenshot"]);
    assert!(sess.has_saved_window_shot());
    assert_eq!(sess.visual_dirty(), None);

    let r2 = sess
        .run_turn(
            backend.as_ref(),
            &kv,
            &cfg,
            "画一条斜线",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(r2.steps, vec!["draw_path"]);
    assert!(sess.has_saved_window_shot());
    assert_eq!(sess.visual_dirty(), None);

    // 3 captures total: Turn 1 explicit screenshot + Turn 2 proactive TTL refresh + Turn 2 post-draw auto-shot.
    let cap_count = backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .filter(|a| a.starts_with("cap_win:"))
        .count();
    assert_eq!(cap_count, 3, "expected proactive TTL refresh before Turn 2 LLM call");

    // Verify Turn 2's very first LLM request already carries the refreshed live screenshot
    // (without emitting a dirty-state notice).
    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    assert_eq!(agent_reqs.len(), 4);
    let t2_first_user = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    let parts = t2_first_user["content"]
        .as_array()
        .expect("Turn 2 user message must carry proactively refreshed image_url");
    assert!(parts.iter().any(|p| p["type"] == "image_url"));
    let txt = parts
        .iter()
        .find(|p| p["type"] == "text")
        .and_then(|p| p["text"].as_str())
        .unwrap_or("");
    assert!(txt.contains("[LIVE SCREENSHOT #1"), "txt={txt}");
    assert!(
        !txt.contains("[STATE NOTICE:"),
        "clean soft-TTL refresh should not emit stale/interrupted notice: {txt}"
    );
}

#[tokio::test]
async fn e2e_saved_window_shot_invalidated_by_dirty_compaction_region_zoom_partial_draw_and_cancel()
{
    use kv_core::agent::{AgentSession, CompactionEnvOverrides, VisualDirtyReason};
    use kv_core::engine::TurnTelemetry;
    use kv_core::kv_client::KvMemClient;
    use kv_core::planner::worker::BackgroundWorkerManager;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let win = browser_win("Canvas App");

    // --- Case 1: visual_dirty (InterruptedOrTakeover) with failed refresh -> old shot NOT reused ---
    {
        let png1 = make_solid_png_data_url(320, 200, [240, 240, 240]);
        let (url, _) = spawn_mock_kvmem(vec![
            MockReply::ToolCalls(vec![(
                "t1_s".into(),
                "screenshot".into(),
                json!({"full_screen": false}),
            )]),
            MockReply::Content("Turn 1 ok.".into()),
            MockReply::ToolCalls(vec![(
                "t2_d".into(),
                "draw_path".into(),
                json!({"strokes": [{"points": [[200, 200], [350, 350]]}]}),
            )]),
            MockReply::Content("需要重新截图。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win.clone()],
            uia_snapshots: VecDeque::from(vec![
                substantive_uia_snap("100", "Canvas App"),
                substantive_uia_snap("100", "Canvas App"),
            ]),
            // Empty string on 2nd capture simulates refresh failure so no turn1_visual is attached.
            capture_frames: VecDeque::from(vec![png1, String::new()]),
            ..Default::default()
        });
        let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
        cfg.kvmem_url = url.clone();
        cfg.kvcache_enabled = false;
        let kv = KvMemClient::new(&url, false, true);
        let workers = Arc::new(BackgroundWorkerManager::new());
        let telemetry =
            TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
        let mut sess = AgentSession::new();
        let _ = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "截图",
                None,
                None,
                Some(&win),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert!(sess.has_saved_window_shot());

        sess.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
        let _ = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "继续画",
                None,
                None,
                Some(&win),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert!(
            !backend
                .st
                .lock()
                .unwrap()
                .actions
                .iter()
                .any(|a| a.starts_with("stroke_paths:")),
            "visual_dirty must block reusing stale saved_window_shot"
        );
        assert!(!sess.has_saved_window_shot());
    }

    // --- Case 2: Hard-watermark compacted / placeholder-only history -> old shot NOT reused ---
    {
        let png1 = make_solid_png_data_url(320, 200, [240, 240, 240]);
        let (url, _) = spawn_mock_kvmem(vec![
            MockReply::ToolCalls(vec![(
                "t1_s".into(),
                "screenshot".into(),
                json!({"full_screen": false}),
            )]),
            MockReply::Content("Turn 1 ok.".into()),
            MockReply::ToolCalls(vec![(
                "t2_d".into(),
                "draw_path".into(),
                json!({"strokes": [{"points": [[200, 200], [350, 350]]}]}),
            )]),
            MockReply::Content("已压缩历史，需重新截图。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win.clone()],
            uia_snapshots: VecDeque::from(vec![
                substantive_uia_snap("100", "Canvas App"),
                substantive_uia_snap("100", "Canvas App"),
            ]),
            capture_frames: VecDeque::from(vec![png1]),
            ..Default::default()
        });
        let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
        cfg.kvmem_url = url.clone();
        cfg.kvcache_enabled = false;
        let kv = KvMemClient::new(&url, false, true);
        let workers = Arc::new(BackgroundWorkerManager::new());
        let telemetry =
            TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
        let mut sess = AgentSession::new();
        let _ = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "截图",
                None,
                None,
                Some(&win),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert!(sess.has_saved_window_shot());

        // Force synchronous turn-boundary compaction (strips images -> placeholders).
        sess.set_compaction_overrides(CompactionEnvOverrides {
            soft_images: Some(1),
            hard_images: Some(1),
            ..Default::default()
        });
        let _ = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "继续画",
                None,
                None,
                Some(&win),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert!(
            !backend
                .st
                .lock()
                .unwrap()
                .actions
                .iter()
                .any(|a| a.starts_with("stroke_paths:")),
            "compacted placeholder-only history must block reusing saved_window_shot"
        );
        assert!(!sess.has_saved_window_shot());
    }

    // --- Case 3: Region-zoom-only history NEVER commits SavedWindowShot ---
    {
        let png1 = make_solid_png_data_url(320, 200, [240, 240, 240]);
        let (url, _) = spawn_mock_kvmem(vec![
            MockReply::ToolCalls(vec![(
                "t1_reg".into(),
                "screenshot".into(),
                json!({"full_screen": false, "region": [100, 100, 500, 500]}),
            )]),
            MockReply::Content("已放大局部区域。".into()),
            MockReply::ToolCalls(vec![(
                "t2_d".into(),
                "draw_path".into(),
                json!({"strokes": [{"points": [[200, 200], [350, 350]]}]}),
            )]),
            MockReply::Content("需要全窗口截图。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win.clone()],
            uia_snapshots: VecDeque::from(vec![
                substantive_uia_snap("100", "Canvas App"),
                substantive_uia_snap("100", "Canvas App"),
            ]),
            capture_frames: VecDeque::from(vec![png1]),
            ..Default::default()
        });
        let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
        cfg.kvmem_url = url.clone();
        cfg.kvcache_enabled = false;
        let kv = KvMemClient::new(&url, false, true);
        let workers = Arc::new(BackgroundWorkerManager::new());
        let telemetry =
            TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
        let mut sess = AgentSession::new();
        let _ = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "放大看看左上角",
                None,
                None,
                Some(&win),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert!(
            !sess.has_saved_window_shot(),
            "region zoom must NEVER create a SavedWindowShot"
        );
        let _ = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "画一条线",
                None,
                None,
                Some(&win),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert!(
            !backend
                .st
                .lock()
                .unwrap()
                .actions
                .iter()
                .any(|a| a.starts_with("stroke_paths:")),
            "region-zoom-only history must NOT authorize draw_path"
        );
    }

    // --- Case 4: Partial draw_path failure (strokes_drawn > 0) clears shot & marks visual_dirty ---
    {
        let png1 = make_solid_png_data_url(320, 200, [240, 240, 240]);
        let (url, _) = spawn_mock_kvmem(vec![
            MockReply::ToolCalls(vec![(
                "t1_s".into(),
                "screenshot".into(),
                json!({"full_screen": false}),
            )]),
            MockReply::Content("Turn 1 ok.".into()),
            MockReply::ToolCalls(vec![(
                "t2_d_partial".into(),
                "draw_path".into(),
                json!({"strokes": [
                    {"points": [[200, 200], [300, 200]]},
                    {"points": [[200, 250], [300, 250]]},
                    {"points": [[200, 300], [300, 300]]}
                ]}),
            )]),
            MockReply::Content("绘制失败，只完成了部分笔画。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win.clone()],
            uia_snapshots: VecDeque::from(vec![
                substantive_uia_snap("100", "Canvas App"),
                substantive_uia_snap("100", "Canvas App"),
            ]),
            capture_frames: VecDeque::from(vec![png1]),
            stroke_paths_errors: VecDeque::from(vec![Some(
                "target window lost foreground focus after 2/3 strokes".into(),
            )]),
            ..Default::default()
        });
        let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
        cfg.kvmem_url = url.clone();
        cfg.kvcache_enabled = false;
        let kv = KvMemClient::new(&url, false, true);
        let workers = Arc::new(BackgroundWorkerManager::new());
        let telemetry =
            TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
        let mut sess = AgentSession::new();
        let _ = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "截图",
                None,
                None,
                Some(&win),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert!(sess.has_saved_window_shot());

        let r2 = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "画三条线",
                None,
                None,
                Some(&win),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert_eq!(r2.steps, vec!["draw_path"]);
        assert!(
            !sess.has_saved_window_shot(),
            "partial strokes_drawn > 0 error must clear saved_window_shot"
        );
        assert_eq!(
            sess.visual_dirty(),
            Some(VisualDirtyReason::MutatedAfterVisual),
            "partial strokes_drawn > 0 error must mark visual_dirty"
        );
    }

    // --- Case 5: Early cancel at turn start leaves saved_window_shot == None & marks visual_dirty ---
    {
        let png1 = make_solid_png_data_url(320, 200, [240, 240, 240]);
        let (url, _) = spawn_mock_kvmem(vec![
            MockReply::ToolCalls(vec![(
                "t1_s".into(),
                "screenshot".into(),
                json!({"full_screen": false}),
            )]),
            MockReply::Content("Turn 1 ok.".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win.clone()],
            uia_snapshots: VecDeque::from(vec![
                substantive_uia_snap("100", "Canvas App"),
                substantive_uia_snap("100", "Canvas App"),
            ]),
            capture_frames: VecDeque::from(vec![png1]),
            ..Default::default()
        });
        let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
        cfg.kvmem_url = url.clone();
        cfg.kvcache_enabled = false;
        let kv = KvMemClient::new(&url, false, true);
        let workers = Arc::new(BackgroundWorkerManager::new());
        let telemetry =
            TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
        let mut sess = AgentSession::new();
        let _ = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "截图",
                None,
                None,
                Some(&win),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                CancellationToken::new(),
            )
            .await;
        assert!(sess.has_saved_window_shot());

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let r2 = sess
            .run_turn(
                backend.as_ref(),
                &kv,
                &cfg,
                "被立即打断的任务",
                None,
                None,
                Some(&win),
                &[],
                None,
                None,
                false,
                &workers,
                false,
                None,
                &telemetry,
                cancelled,
            )
            .await;
        assert_eq!(r2.reply, "已停止。");
        assert!(
            !sess.has_saved_window_shot(),
            "take-at-entry must leave saved_window_shot == None on early cancel"
        );
        assert_eq!(
            sess.visual_dirty(),
            Some(VisualDirtyReason::InterruptedOrTakeover)
        );
    }
}

#[tokio::test]
async fn e2e_saved_window_shot_final_verify_nudges_when_post_draw_auto_shot_fails() {
    use kv_core::agent::AgentSession;
    use kv_core::engine::TurnTelemetry;
    use kv_core::kv_client::KvMemClient;
    use kv_core::planner::worker::BackgroundWorkerManager;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let png1 = make_solid_png_data_url(320, 200, [245, 245, 245]);
    let png2 = make_solid_png_data_url(320, 200, [210, 220, 230]);

    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: full-window screenshot
        MockReply::ToolCalls(vec![(
            "t1_s".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::Content("Turn 1 observed.".into()),
        // Turn 2: draw_path succeeds via SavedWindowShot, post-draw auto-screenshot returns empty
        // (fails), model prematurely claims completion -> final_verify nudges screenshot()!
        MockReply::ToolCalls(vec![(
            "t2_d".into(),
            "draw_path".into(),
            json!({"strokes": [{"points": [[200, 200], [400, 400]]}]}),
        )]),
        MockReply::Content("已完成绘制！".into()),
        MockReply::ToolCalls(vec![(
            "t2_verify_s".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::Content("已截图确认绘制生效。".into()),
    ])
    .await;

    let win = browser_win("Canvas App");
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "Canvas App"),
            substantive_uia_snap("100", "Canvas App"),
        ]),
        mutate_on_action: true,
        // 1st: Turn 1 screenshot; 2nd: empty -> Turn 2 post-draw auto-shot fails; 3rd: verify screenshot
        capture_frames: VecDeque::from(vec![png1, String::new(), png2]),
        capture_gray_frames: VecDeque::from(vec![
            (4, 4, vec![240u8; 16]),
            (4, 4, vec![100u8; 16]),
        ]),
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url.clone();
    cfg.kvcache_enabled = false;
    let kv = KvMemClient::new(&url, false, true);
    let workers = Arc::new(BackgroundWorkerManager::new());
    let telemetry = TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
    let mut sess = AgentSession::new();

    let r1 = sess
        .run_turn(
            backend.as_ref(),
            &kv,
            &cfg,
            "看看画布",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(r1.steps, vec!["screenshot"]);
    assert!(sess.has_saved_window_shot());

    let r2 = sess
        .run_turn(
            backend.as_ref(),
            &kv,
            &cfg,
            "在画布上画一条线",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(r2.steps, vec!["draw_path", "screenshot"]);
    assert!(r2.reply.contains("已截图确认"));
    assert!(sess.has_saved_window_shot());
    assert_eq!(sess.visual_dirty(), None);

    // Confirm final_verify injected the unseen-visual-mutation SYSTEM VERIFY nudge.
    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    let saw_verify_nudge = agent_reqs.iter().any(|req| {
        req.body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| {
                m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("SYSTEM VERIFY:") && s.contains("screenshot()"))
            })
    });
    assert!(
        saw_verify_nudge,
        "final_verify must nudge screenshot() when saved-shot draw_path lacked a post-action screenshot"
    );
}

#[tokio::test]
async fn e2e_saved_window_shot_has_zero_side_effects_on_send_keys_paste_text_and_scroll() {
    use kv_core::agent::AgentSession;
    use kv_core::engine::TurnTelemetry;
    use kv_core::kv_client::KvMemClient;
    use kv_core::planner::worker::BackgroundWorkerManager;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let png1 = make_solid_png_data_url(320, 200, [240, 240, 240]);

    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: full-window screenshot on UIA-rich hybrid window -> commits SavedWindowShot
        MockReply::ToolCalls(vec![(
            "t1_s".into(),
            "screenshot".into(),
            json!({"full_screen": false}),
        )]),
        MockReply::Content("Turn 1 observed.".into()),
        // Turn 2: send_keys + paste_text + scroll on the same window (no screenshot this turn)
        MockReply::ToolCalls(vec![(
            "t2_keys".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "right"}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "t2_paste".into(),
            "paste_text".into(),
            json!({"text": "hello"}),
        )]),
        MockReply::ToolCalls(vec![(
            "t2_scroll".into(),
            "scroll".into(),
            json!({"direction": "down", "amount": 3}),
        )]),
        MockReply::Content("已执行键盘、粘贴和滚动。".into()),
    ])
    .await;

    let mut win = browser_win("Hybrid Editor");
    win.control = Some("Edit".into());
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win.clone()],
        uia_snapshots: VecDeque::from(vec![
            substantive_uia_snap("100", "Hybrid Editor"),
            substantive_uia_snap("100", "Hybrid Editor"),
        ]),
        mutate_on_action: true,
        capture_frames: VecDeque::from(vec![png1]),
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url.clone();
    cfg.kvcache_enabled = false;
    let kv = KvMemClient::new(&url, false, true);
    let workers = Arc::new(BackgroundWorkerManager::new());
    let telemetry = TurnTelemetry::new(Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
    let mut sess = AgentSession::new();

    let r1 = sess
        .run_turn(
            backend.as_ref(),
            &kv,
            &cfg,
            "看看窗口",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(r1.steps, vec!["screenshot"]);
    assert!(sess.has_saved_window_shot());

    let r2 = sess
        .run_turn(
            backend.as_ref(),
            &kv,
            &cfg,
            "右移粘贴并向下滚动",
            None,
            None,
            Some(&win),
            &[],
            None,
            None,
            false,
            &workers,
            false,
            None,
            &telemetry,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(r2.steps, vec!["send_keys", "paste_text", "scroll"]);

    // Turn 2 must NOT trigger any visual-mode auto-screenshots for send_keys/scroll,
    // and paste_text must NOT be routed as literal keys via visual_only_window || last_visual.is_some().
    let actions = backend.st.lock().unwrap().actions.clone();
    let cap_count = actions.iter().filter(|a| a.starts_with("cap_win:")).count();
    assert_eq!(
        cap_count, 1,
        "SavedWindowShot must NOT trigger auto-screenshots on Turn 2 send_keys/scroll: {:?}",
        actions
    );
    assert!(
        actions.iter().any(|a| a == "paste:100:hello"),
        "paste_text must use clipboard paste path, not visual literal-keys fallback: {:?}",
        actions
    );

    // None of Turn 2's tool receipts should report auto_screenshot=true.
    let reqs = rec.lock().unwrap();
    let last_msgs = reqs
        .iter()
        .rfind(|r| r.body.get("tools").is_some())
        .unwrap()
        .body["messages"]
        .as_array()
        .unwrap();
    for m in last_msgs.iter().rev().take(6) {
        if m["role"] == "tool" {
            let s = m["content"].as_str().unwrap_or("");
            assert!(
                !s.contains("\"auto_screenshot\":true"),
                "unexpected auto_screenshot in non-visual Turn 2 receipt: {s}"
            );
        }
    }
    // Mutating Turn 2 without a fresh screenshot must leave saved_window_shot == None.
    assert!(!sess.has_saved_window_shot());
}

#[tokio::test]
async fn e2e_paste_text_never_clicks_uia_across_focus_states_and_never_retries_on_low_mad() {
    use kv_core::types::UiaElement;

    // Test every focus state (Edit, Document, Custom, TabItem, None) on a window exposing
    // multiple writable Edit + Document controls AND identical grayscale frames (zero MAD).
    let focus_states: [Option<&str>; 5] = [
        Some("ControlType.Edit"),
        Some("ControlType.Document"),
        Some("ControlType.Custom"),
        Some("ControlType.TabItem"),
        None,
    ];
    let blank_gray = (64u32, 48u32, vec![120u8; 64 * 48]);
    let multi_ctrl_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Browser — Multi Form".into(),
        bounds: "0,0,1280,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "doc_body".into(),
                kind: "Document".into(),
                name: "Web Page".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: true,
                text_editable: true,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: None,
            },
            UiaElement {
                key: "edit_addr".into(),
                kind: "Edit".into(),
                name: "Address and search bar".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: true,
                text_editable: true,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: None,
            },
            UiaElement {
                key: "edit_search".into(),
                kind: "Edit".into(),
                name: "Page Search".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: true,
                text_editable: true,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: None,
            },
        ],
    };

    for focus_ctrl in focus_states {
        let mut win = browser_win("Browser — Multi Form");
        win.control = focus_ctrl.map(|s| s.to_string());
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "p1".into(),
                "paste_text".into(),
                json!({"text": "https://example.org/search", "submit": false}),
            )]),
            MockReply::Content("已粘贴文本。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win],
            uia_snapshots: VecDeque::from(vec![multi_ctrl_snap.clone()]),
            capture_gray_frames: VecDeque::from(vec![blank_gray.clone(), blank_gray.clone()]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("在当前焦点输入网址").await;
        assert_eq!(out.steps, vec!["paste_text"], "focus={focus_ctrl:?}");

        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            !actions.iter().any(|a| a.starts_with("click_uia:")),
            "paste_text must make 0 click_uia calls for focus={focus_ctrl:?}, got: {actions:?}"
        );
        assert!(
            !actions.iter().any(|a| a.starts_with("keys:")),
            "weak/zero MAD after successful clipboard paste must NOT re-type via send_keys (focus={focus_ctrl:?}): {actions:?}"
        );
        assert_eq!(
            actions
                .iter()
                .filter(|a| a.as_str() == "paste:100:https://example.org/search")
                .count(),
            1,
            "expected exactly 1 clipboard paste call (focus={focus_ctrl:?}): {actions:?}"
        );

        let reqs = rec.lock().unwrap();
        let tool_content = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(tool_content).unwrap();
        assert_eq!(receipt["ok"], json!(true));
        assert_eq!(receipt["input_method"], json!("clipboard"));
        assert_eq!(receipt["input_dispatched"], json!(true));
        assert_eq!(receipt["submit_dispatched"], json!(false));
        assert!(
            receipt["visual_changed"].is_null(),
            "unmeasured visual diff must report visual_changed=null, got: {receipt}"
        );
        assert_eq!(receipt["fallback_typed"], json!(false));
    }
}

#[tokio::test]
async fn e2e_paste_text_submit_guards_focus_failure_paste_failure_and_window_switch() {
    use kv_core::types::UiaElement;

    // Non-empty browser UIA snapshot with substantive controls so `visual_only_window == false` (standard clipboard path).
    let browser_uia = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "New Tab — Browser".into(),
        bounds: "0,0,1280,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "addr".into(),
                kind: "Edit".into(),
                name: "Address and search bar".into(),
                value: None,
                focused: true,
                enabled: true,
                value_writable: true,
                text_editable: true,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: true,
                bounds: None,
            },
            UiaElement {
                key: "search_btn".into(),
                kind: "Button".into(),
                name: "Search".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: None,
            },
        ],
    };

    // Case A: submit=true sends at most 1 Enter, and adds a concise hint if title has not changed yet.
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "p_sub".into(),
                "paste_text".into(),
                json!({"text": "https://slow-site.example", "submit": true}),
            )]),
            MockReply::Content("已提交导航。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("New Tab — Browser")],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            mutate_on_action: false, // Title stays unchanged to exercise post-submit hint
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("打开 slow-site.example").await;
        assert_eq!(out.steps, vec!["paste_text"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert_eq!(
            actions
                .iter()
                .filter(|a| a.as_str() == "paste:100:https://slow-site.example")
                .count(),
            1,
            "expected 1 clipboard paste: {actions:?}"
        );
        assert_eq!(
            actions
                .iter()
                .filter(|a| a.as_str() == "keys:100:enter")
                .count(),
            1,
            "submit=true must dispatch at most 1 Enter: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let receipt_str = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(receipt_str).unwrap();
        assert_eq!(receipt["ok"], json!(true));
        assert_eq!(receipt["input_method"], json!("clipboard"));
        assert_eq!(receipt["input_dispatched"], json!(true));
        assert_eq!(receipt["submit_dispatched"], json!(true));
        assert_eq!(receipt["title_changed"], json!(false));
        assert!(receipt["visual_changed"].is_null());
        assert_eq!(receipt["effect_verified"], json!(false));
        assert!(
            receipt["hint"]
                .as_str()
                .is_some_and(|h| h.contains("Enter was already dispatched")),
            "expected post-submit hint when title hasn't changed yet: {receipt}"
        );
    }

    // Case B: clipboard paste_text dispatch failure (Ok(false) and Err) MUST send 0 Enter keys.
    for fail_result in [Ok(false), Err("clipboard busy".to_string())] {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "p_fail".into(),
                "paste_text".into(),
                json!({"text": "https://fail.example", "submit": true}),
            )]),
            MockReply::Content("粘贴失败。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("New Tab — Browser")],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            paste_results: VecDeque::from(vec![fail_result]),
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("打开 fail.example").await;
        assert_eq!(out.steps, vec!["paste_text"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            !actions.iter().any(|a| a.starts_with("keys:")),
            "paste dispatch failure must send 0 Enter keys: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let receipt_str = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(receipt_str).unwrap();
        assert_eq!(receipt["ok"], json!(false));
        assert_eq!(receipt["input_method"], json!("clipboard"));
        assert_eq!(receipt["input_dispatched"], json!(false));
        assert_eq!(receipt["submit_dispatched"], json!(false));
    }

    // Case C: active window switching away during paste_text MUST skip Enter.
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "p_sw".into(),
                "paste_text".into(),
                json!({"text": "https://switch.example", "submit": true}),
            )]),
            MockReply::Content("窗口焦点已切换，未发送回车。".into()),
        ])
        .await;
        let other_win = WindowInfo {
            id: "200".into(),
            name: "Dialog".into(),
            exe: "dialog.exe".into(),
            title: "Unexpected Popup".into(),
            active: true,
            ..Default::default()
        };
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("New Tab — Browser")],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            switch_active_window_on_paste: Some(other_win),
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("输入并提交").await;
        assert_eq!(out.steps, vec!["paste_text"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            !actions.iter().any(|a| a.starts_with("keys:")),
            "active window switch during paste must stop Enter: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let receipt_str = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(receipt_str).unwrap();
        assert_eq!(receipt["ok"], json!(false));
        assert_eq!(receipt["input_dispatched"], json!(true));
        assert_eq!(receipt["submit_dispatched"], json!(false));
        assert_eq!(receipt["active_window_id"], json!("200"));
        assert_eq!(receipt["active_window_changed"], json!(true));
    }

    // Case D: inactive target window whose Focus fails MUST error with 0 paste and 0 Enter.
    {
        let mut inactive_win = browser_win("Background Browser");
        inactive_win.id = "300".into();
        inactive_win.active = false;
        let mut fg_win = browser_win("Foreground Editor");
        fg_win.id = "100".into();
        fg_win.active = true;

        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "p_foc".into(),
                "paste_text".into(),
                json!({"window_id": "300", "text": "hello", "submit": true}),
            )]),
            MockReply::Content("无法聚焦目标窗口。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![fg_win, inactive_win],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            focus_fail_ids: vec!["300".into()],
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("往后台浏览器输入文本").await;
        assert_eq!(out.steps, vec!["paste_text"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            !actions.iter().any(|a| a.starts_with("paste:") || a.starts_with("keys:")),
            "focus failure must not dispatch paste or Enter: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let receipt_str = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(receipt_str).unwrap();
        assert_eq!(receipt["ok"], json!(false));
        assert_eq!(receipt["input_dispatched"], json!(false));
        assert_eq!(receipt["submit_dispatched"], json!(false));
        assert!(receipt["error"].as_str().is_some());
    }

    // Case E: pure-visual window single-shot `\0lit:` path stays intact (both success and failure -> 0 Enter).
    {
        use base64::Engine as _;
        use image::{ImageFormat, Rgb, RgbImage};
        use std::io::Cursor;

        let mut buf = Vec::new();
        RgbImage::from_pixel(64, 64, Rgb([50, 60, 70]))
            .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        let png = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        );
        let empty_snap = UiaTreeSnapshot {
            window_id: "100".into(),
            title: "Pure Canvas".into(),
            bounds: "0,0,1200,800".into(),
            truncated: false,
            elements: vec![],
        };
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![("s1".into(), "screenshot".into(), json!({}))]),
            MockReply::ToolCalls(vec![(
                "p_vis".into(),
                "paste_text".into(),
                json!({"text": "Ship 42", "submit": false}),
            )]),
            MockReply::ToolCalls(vec![(
                "p_vis_fail".into(),
                "paste_text".into(),
                json!({"text": "NoEnter", "submit": true}),
            )]),
            MockReply::Content("已在画布输入 Ship 42。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Pure Canvas")],
            uia_snapshots: VecDeque::from(vec![empty_snap]),
            capture_frames: VecDeque::from(vec![png.clone(), png]),
            send_keys_results: VecDeque::from(vec![Ok(true), Ok(false)]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("在画布里输入 Ship 42").await;
        assert_eq!(out.steps, vec!["screenshot", "paste_text", "paste_text"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            actions.iter().any(|a| a == "keys:100:\0lit:Ship 42"),
            "pure-visual short paste must keep single-shot \\0lit: path: {actions:?}"
        );
        assert!(
            !actions.iter().any(|a| a == "keys:100:enter"),
            "failed literal_keys paste must NOT send Enter: {actions:?}"
        );
        assert!(
            !actions.iter().any(|a| a.starts_with("paste:")),
            "pure-visual short paste should route via literal_keys, not clipboard: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let tool_msgs: Vec<serde_json::Value> = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .filter_map(|m| m["content"].as_str().and_then(|s| serde_json::from_str(s).ok()))
            .collect();
        let ok_receipt = &tool_msgs[1];
        assert_eq!(ok_receipt["ok"], json!(true));
        assert_eq!(ok_receipt["input_method"], json!("literal_keys"));
        assert_eq!(ok_receipt["input_dispatched"], json!(true));
        assert_eq!(ok_receipt["fallback_typed"], json!(true));
        assert!(ok_receipt["visual_changed"].is_null());

        let fail_receipt = &tool_msgs[2];
        assert_eq!(fail_receipt["ok"], json!(false));
        assert_eq!(fail_receipt["input_method"], json!("literal_keys"));
        assert_eq!(fail_receipt["input_dispatched"], json!(false));
        assert_eq!(fail_receipt["submit_dispatched"], json!(false));
    }
}

#[tokio::test]
async fn e2e_send_keys_pre_dispatch_validation_blocks_bad_chords_and_preserves_valid_paths() {
    // Part 1: All 4 invalid send_keys forms MUST be rejected BEFORE dispatching any key (0 keys: actions).
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "bad1".into(),
                "send_keys".into(),
                json!({
                    "chords": [
                        {"key": "l", "mods": ["ctrl"]},
                        {"key": "a"},
                        {"key": "delete"}
                    ]
                }),
            )]),
            MockReply::ToolCalls(vec![(
                "bad2".into(),
                "send_keys".into(),
                json!({"chords": [{"key": "ctrl+l a delete"}]}),
            )]),
            MockReply::ToolCalls(vec![(
                "bad3".into(),
                "send_keys".into(),
                json!({"chords": [{"key": "l", "mods": "ctrl"}]}),
            )]),
            MockReply::ToolCalls(vec![(
                "bad4".into(),
                "send_keys".into(),
                json!({"chords": [{"key": "l", "mods": ["ctr"]}]}),
            )]),
            MockReply::Content("已拦截异常快捷键。".into()),
        ])
        .await;

        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Browser — Tab")],
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("测试异常快捷键拦截").await;
        assert_eq!(out.steps.len(), 4, "steps={:?}", out.steps);

        let key_actions: Vec<String> = backend
            .st
            .lock()
            .unwrap()
            .actions
            .iter()
            .filter(|a| a.starts_with("keys:"))
            .cloned()
            .collect();
        assert!(
            key_actions.is_empty(),
            "invalid chords must dispatch 0 backend send_keys calls, got: {key_actions:?}"
        );

        let reqs = rec.lock().unwrap();
        let all_tool_msgs: Vec<String> = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .filter_map(|m| m["content"].as_str().map(|s| s.to_string()))
            .collect();
        assert!(
            all_tool_msgs[0].contains("do NOT inherit")
                && all_tool_msgs[0].contains("No keys were dispatched"),
            "expected recoverable ambiguous-chord error, got: {}",
            all_tool_msgs[0]
        );
        assert!(
            all_tool_msgs[1].contains("space-separated"),
            "expected multi-op key error, got: {}",
            all_tool_msgs[1]
        );
        assert!(
            all_tool_msgs[2].contains("malformed `mods`"),
            "expected malformed mods error, got: {}",
            all_tool_msgs[2]
        );
        assert!(
            all_tool_msgs[3].contains("unsupported modifier"),
            "expected unsupported modifier error, got: {}",
            all_tool_msgs[3]
        );
    }

    // Part 2: Valid explicit shortcuts, standalone bare letters, literal URLs, and CJK/emoji all stay 100% intact.
    {
        let (url, _rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "ok1".into(),
                "send_keys".into(),
                json!({
                    "chords": [
                        {"key": "l", "mods": ["ctrl"]},
                        {"key": "a", "mods": ["ctrl"]},
                        {"key": "delete"}
                    ]
                }),
            )]),
            MockReply::ToolCalls(vec![(
                "ok2".into(),
                "send_keys".into(),
                json!({"chords": [{"key": "g"}]}),
            )]),
            MockReply::ToolCalls(vec![(
                "ok3".into(),
                "send_keys".into(),
                json!({"text": "https://arxiv.org/abs/2501.00001"}),
            )]),
            MockReply::ToolCalls(vec![(
                "ok4".into(),
                "send_keys".into(),
                json!({"text": "你好世界 🚀"}),
            )]),
            MockReply::Content("已完成有效快捷键与文本输入。".into()),
        ])
        .await;

        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Browser — Tab")],
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("测试有效快捷键与文本输入").await;
        assert_eq!(out.steps.len(), 4, "steps={:?}", out.steps);

        let key_actions: Vec<String> = backend
            .st
            .lock()
            .unwrap()
            .actions
            .iter()
            .filter(|a| a.starts_with("keys:"))
            .cloned()
            .collect();
        assert_eq!(
            key_actions,
            vec![
                "keys:100:ctrl+l,ctrl+a,delete".to_string(),
                "keys:100:g".to_string(),
                "keys:100:\0lit:https://arxiv.org/abs/2501.00001".to_string(),
                "keys:100:\0lit:你好世界 🚀".to_string(),
            ]
        );
    }

    // Part 3: Invalid final chord after valid prefix on an INACTIVE target with simultaneous `text`
    // MUST dispatch 0 Focus calls AND 0 send_keys calls (including `mods:null` and folded `["ctrl","中"]`).
    {
        let mut fg_win = browser_win("Active Editor");
        fg_win.id = "100".into();
        fg_win.active = true;
        let mut inactive_win = browser_win("Inactive Browser");
        inactive_win.id = "300".into();
        inactive_win.active = false;

        let (url, _rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "prefix_bad".into(),
                "send_keys".into(),
                json!({
                    "window_id": "300",
                    "text": "https://example.com",
                    "chords": [
                        {"key": "delete"},
                        {"key": "selectall", "mods": ["ctrl"]}
                    ]
                }),
            )]),
            MockReply::ToolCalls(vec![(
                "null_mods".into(),
                "send_keys".into(),
                json!({
                    "window_id": "300",
                    "chords": [{"key": "l", "mods": null}]
                }),
            )]),
            MockReply::ToolCalls(vec![(
                "folded_cjk".into(),
                "send_keys".into(),
                json!({
                    "window_id": "300",
                    "chords": ["ctrl", "中"]
                }),
            )]),
            MockReply::Content("无效快捷键未触发窗口聚焦或按键。".into()),
        ])
        .await;

        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![fg_win, inactive_win],
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("测试非活跃窗口的无效快捷键零副作用").await;
        assert_eq!(out.steps.len(), 3, "steps={:?}", out.steps);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            !actions
                .iter()
                .any(|a| a.starts_with("window:Focus:") || a.starts_with("keys:")),
            "invalid chords on inactive target must perform 0 Focus and 0 send_keys calls: {actions:?}"
        );
    }
}

#[tokio::test]
async fn e2e_paste_text_edge_guards_crlf_failed_enter_focus_circuit_breaker_and_distinct_pastes() {
    use kv_core::types::{UiaElement, VisualSettleOutcome};

    let browser_uia = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Editor".into(),
        bounds: "0,0,1280,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "f1".into(),
                kind: "Edit".into(),
                name: "Field 1".into(),
                value: None,
                focused: true,
                enabled: true,
                value_writable: true,
                text_editable: true,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: None,
            },
            UiaElement {
                key: "ok_btn".into(),
                kind: "Button".into(),
                name: "OK".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: true,
                shallow: false,
                bounds: None,
            },
        ],
    };

    // 1. Embedded CR/LF on pure-visual window MUST route via clipboard paste (not `\0lit:`)
    //    and send at most 1 Enter after foreground verification.
    {
        use base64::Engine as _;
        use image::{ImageFormat, Rgb, RgbImage};
        use std::io::Cursor;

        let mut buf = Vec::new();
        RgbImage::from_pixel(64, 64, Rgb([40, 50, 60]))
            .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        let png = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        );
        let empty_snap = UiaTreeSnapshot {
            window_id: "100".into(),
            title: "Pure Canvas".into(),
            bounds: "0,0,1200,800".into(),
            truncated: false,
            elements: vec![],
        };
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![("s1".into(), "screenshot".into(), json!({}))]),
            MockReply::ToolCalls(vec![(
                "p_nl".into(),
                "paste_text".into(),
                json!({"text": "line1\nline2", "submit": true}),
            )]),
            MockReply::Content("已粘贴多行文本并提交。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Pure Canvas")],
            uia_snapshots: VecDeque::from(vec![empty_snap]),
            capture_frames: VecDeque::from(vec![png.clone(), png]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("在画布里输入多行文本并提交").await;
        assert_eq!(out.steps, vec!["screenshot", "paste_text"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            actions.iter().any(|a| a == "paste:100:line1\nline2"),
            "text containing newline must route via clipboard paste, got: {actions:?}"
        );
        assert!(
            !actions.iter().any(|a| a.contains("\0lit:")),
            "text containing newline must NOT use \\0lit: path: {actions:?}"
        );
        assert_eq!(
            actions.iter().filter(|a| a.as_str() == "keys:100:enter").count(),
            1,
            "must send at most 1 Enter: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let receipt_str = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(receipt_str).unwrap();
        assert_eq!(receipt["input_method"], json!("clipboard"));
        assert_eq!(receipt["submit_dispatched"], json!(true));
    }

    // 2. Failed Enter dispatch AND unavailable foreground query MUST report truthful null/false receipts.
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            // Enter returns Ok(false)
            MockReply::ToolCalls(vec![(
                "p_enter_fail".into(),
                "paste_text".into(),
                json!({"text": "hello", "submit": true}),
            )]),
            // Foreground query fails (Err) right before submit Enter -> skip Enter, active_window_id=null
            MockReply::ToolCalls(vec![(
                "p_fg_err".into(),
                "paste_text".into(),
                json!({"text": "world", "submit": true}),
            )]),
            MockReply::Content("已处理提交异常。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Editor")],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            send_keys_results: VecDeque::from(vec![Ok(false)]),
            fg_list_override: VecDeque::from(vec![
                // Call 1 (pre-input check of p_enter_fail after begin_visual_watch): window 100 active
                Ok(vec![browser_win("Editor")]),
                // Call 2 (pre-submit check of p_enter_fail): window 100 active
                Ok(vec![browser_win("Editor")]),
                // Call 3 (post-failed-enter active check): unavailable (empty) -> MUST be null, NOT stale!
                Ok(vec![]),
                // Call 4 (pre-input check of p_fg_err after begin_visual_watch): window 100 active
                Ok(vec![browser_win("Editor")]),
                // Call 5 (pre-submit check of p_fg_err): foreground query fails!
                Err("foreground unavailable".to_string()),
            ]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("测试提交回车失败与前台不可用").await;
        assert_eq!(out.steps, vec!["paste_text", "paste_text"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert_eq!(
            actions.iter().filter(|a| a.as_str() == "keys:100:enter").count(),
            1,
            "second call with unavailable foreground must NOT send Enter: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let receipts: Vec<serde_json::Value> = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .filter_map(|m| m["content"].as_str().and_then(|s| serde_json::from_str(s).ok()))
            .collect();
        assert_eq!(receipts[0]["ok"], json!(false));
        assert_eq!(receipts[0]["input_dispatched"], json!(true));
        assert_eq!(receipts[0]["submit_dispatched"], json!(false));
        assert!(
            receipts[0]["active_window_id"].is_null() && receipts[0]["active_title"].is_null(),
            "failed Enter + unavailable foreground must report null (not stale pre-Enter): {}",
            receipts[0]
        );
        assert_eq!(receipts[0]["effect_verified"], json!(false));

        assert_eq!(receipts[1]["ok"], json!(false));
        assert_eq!(receipts[1]["input_dispatched"], json!(true));
        assert_eq!(receipts[1]["submit_dispatched"], json!(false));
        assert!(receipts[1]["active_window_id"].is_null());
        assert!(receipts[1]["active_title"].is_null());
        assert_eq!(receipts[1]["effect_verified"], json!(false));
    }

    // 3. Repeated failed focus attempts (including Focus returning Ok(true) without activating)
    //    MUST NOT falsely set active_window_changed=true, and MUST trip failure_guard at 3x!
    {
        let mut fg_win = browser_win("Foreground App");
        fg_win.id = "100".into();
        fg_win.active = true;
        let mut bg_win = browser_win("Stubborn Background");
        bg_win.id = "300".into();
        bg_win.active = false;

        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "f1".into(),
                "paste_text".into(),
                json!({"window_id": "300", "text": "a", "submit": true}),
            )]),
            MockReply::ToolCalls(vec![(
                "f2".into(),
                "paste_text".into(),
                json!({"window_id": "300", "text": "b", "submit": true}),
            )]),
            MockReply::ToolCalls(vec![(
                "f3".into(),
                "paste_text".into(),
                json!({"window_id": "300", "text": "c", "submit": true}),
            )]),
            MockReply::ToolCalls(vec![(
                "f4".into(),
                "paste_text".into(),
                json!({"window_id": "300", "text": "d", "submit": true}),
            )]),
            MockReply::Content("should break before 4th call".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![fg_win, bg_win],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            // Focus returns Ok(true), yet OS foreground stays on window 100!
            focus_no_activate_ids: vec!["300".into()],
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("往未激活成功的后台窗口输入").await;
        assert_eq!(
            out.steps.len(),
            3,
            "consecutive failure guard must hard-break at 3 failed focus attempts: {:?}",
            out.steps
        );
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            !actions.iter().any(|a| a.starts_with("paste:") || a.starts_with("keys:")),
            "unconfirmed focus activation must dispatch 0 paste and 0 Enter calls: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let first_receipt: serde_json::Value = serde_json::from_str(
            reqs[2].body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["role"] == "tool")
                .unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(first_receipt["active_window_changed"], json!(false));
        assert_eq!(first_receipt["title_changed"], json!(false));
        assert_eq!(first_receipt["effect_verified"], json!(false));
    }

    // 4. Seven DISTINCT unmeasured successful pastes MUST NOT prematurely terminate via
    //    `same_out_streak` or `total_no_change_streak`, AND measured NoChange vs Settled
    //    must report truthful `visual_changed` & `effect_verified` (plus missing UIA baseline
    //    must NOT falsely promote `effect_verified`).
    {
        let mut replies = vec![MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into())];
        for i in 1..=7 {
            replies.push(MockReply::ToolCalls(vec![(
                format!("p{i}"),
                "paste_text".into(),
                json!({"text": format!("field-value-{i}"), "submit": false}),
            )]));
        }
        replies.push(MockReply::Content("已填写全部 7 个字段。".into()));

        let (url, _rec) = spawn_mock_kvmem(replies).await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Editor")],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("依次填写 7 个表单字段").await;
        assert_eq!(
            out.steps.len(),
            7,
            "7 distinct unmeasured successful pastes must complete without false cutoff: {:?}",
            out.steps
        );
        assert!(out.reply.contains("已填写全部 7 个字段"));
    }

    // 5. Measured VisualSettleOutcome::NoChange vs Settled AND missing UIA baseline!
    {
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "m1".into(),
                "paste_text".into(),
                json!({"text": "first", "submit": false}),
            )]),
            MockReply::ToolCalls(vec![(
                "m2".into(),
                "paste_text".into(),
                json!({"text": "second", "submit": false}),
            )]),
            MockReply::Content("已完成实测视觉变更验证。".into()),
        ])
        .await;
        // Start with an empty initial UIA snapshot (so last_ctrl_map baseline is empty on m1),
        // then return browser_uia during attach_ui_diff — m1 has NoChange and missing baseline,
        // so effect_verified MUST remain false! m2 has Settled -> visual_changed=true, effect_verified=true!
        let empty_snap = UiaTreeSnapshot {
            window_id: "100".into(),
            title: "Editor".into(),
            bounds: "0,0,1280,800".into(),
            truncated: false,
            elements: vec![],
        };
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Editor")],
            uia_snapshots: VecDeque::from(vec![
                empty_snap,
                browser_uia.clone(),
                browser_uia.clone(),
            ]),
            visual_settle_outcomes: VecDeque::from(vec![
                VisualSettleOutcome::NoChange { elapsed_ms: 60 },
                VisualSettleOutcome::Settled {
                    first_change_ms: 12,
                    settled_ms: 48,
                    change_events: 2,
                },
            ]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("测试 NoChange 与 Settled 视觉回执").await;
        assert_eq!(out.steps, vec!["paste_text", "paste_text"]);

        let reqs = rec.lock().unwrap();
        let receipts: Vec<serde_json::Value> = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .filter_map(|m| m["content"].as_str().and_then(|s| serde_json::from_str(s).ok()))
            .collect();
        assert_eq!(
            receipts[0]["visual_changed"],
            json!(false),
            "measured NoChange must report visual_changed=false: {}",
            receipts[0]
        );
        assert_eq!(
            receipts[0]["effect_verified"],
            json!(false),
            "missing UIA baseline + NoChange must NOT promote effect_verified: {}",
            receipts[0]
        );
        assert_eq!(
            receipts[1]["visual_changed"],
            json!(true),
            "measured Settled must report visual_changed=true: {}",
            receipts[1]
        );
        assert_eq!(
            receipts[1]["effect_verified"],
            json!(true),
            "measured Settled must report effect_verified=true: {}",
            receipts[1]
        );
    }

    // 6. Focusing inactive window B from A and pasting with no observable effect MUST NOT
    //    falsely mark `active_window_changed=true` or `effect_verified=true` or drop the submit hint.
    {
        let mut win_a = browser_win("Window A");
        win_a.id = "100".into();
        win_a.active = true;
        let mut win_b = browser_win("Window B");
        win_b.id = "200".into();
        win_b.active = false;

        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "focus_b".into(),
                "paste_text".into(),
                json!({"window_id": "200", "text": "https://b.example", "submit": true}),
            )]),
            MockReply::Content("已切到窗口 B 并输入。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win_a, win_b],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("切到窗口 B 输入并回车").await;
        assert_eq!(out.steps, vec!["paste_text"]);

        let reqs = rec.lock().unwrap();
        let receipt: serde_json::Value = serde_json::from_str(
            reqs.last()
                .unwrap()
                .body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["role"] == "tool")
                .unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(receipt["ok"], json!(true));
        assert_eq!(receipt["window_id"], json!("200"));
        assert_eq!(
            receipt["active_window_changed"],
            json!(false),
            "focusing own target window B must not report active_window_changed=true: {receipt}"
        );
        assert_eq!(
            receipt["effect_verified"],
            json!(false),
            "focusing inactive target alone must not verify paste effect: {receipt}"
        );
        assert!(
            receipt["hint"]
                .as_str()
                .is_some_and(|h| h.contains("Enter was already dispatched")),
            "post-submit hint must be preserved when B title hasn't changed: {receipt}"
        );
    }

    // 7. Seven alternating distinct unmeasured paste_text + Tab pairs MUST complete cleanly,
    //    while semantically identical alternating pastes (`{"text":"x"}` vs `{"text":"x","submit":false}`)
    //    MUST still trigger repeat protection!
    {
        let mut replies = vec![MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into())];
        for i in 1..=7 {
            replies.push(MockReply::ToolCalls(vec![(
                format!("alt_p{i}"),
                "paste_text".into(),
                json!({"text": format!("row-{i}")}),
            )]));
            replies.push(MockReply::ToolCalls(vec![(
                format!("alt_tab{i}"),
                "send_keys".into(),
                json!({"chords": [{"key": "tab"}]}),
            )]));
        }
        replies.push(MockReply::Content("已完成 7 组交替粘贴与 Tab。".into()));

        let (url, _rec) = spawn_mock_kvmem(replies).await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Editor")],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("交替粘贴并按 Tab 填写 7 个字段").await;
        assert_eq!(
            out.steps.len(),
            14,
            "7 alternating distinct paste/Tab pairs must complete without false cutoff: {:?}",
            out.steps
        );
    }

    {
        let (url, _rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "dup1".into(),
                "paste_text".into(),
                json!({"text": "same-val"}),
            )]),
            MockReply::ToolCalls(vec![(
                "dup2".into(),
                "paste_text".into(),
                json!({"text": "same-val", "submit": false}),
            )]),
            MockReply::ToolCalls(vec![(
                "dup3".into(),
                "paste_text".into(),
                json!({"submit": false, "text": "same-val"}),
            )]),
            MockReply::ToolCalls(vec![(
                "dup4".into(),
                "paste_text".into(),
                json!({"text": "same-val"}),
            )]),
            MockReply::Content("已停止重复粘贴。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Editor")],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("测试语义相同的重复粘贴拦截").await;
        assert_eq!(
            out.steps.len(),
            3,
            "alternating semantically identical paste_text args must trigger repeat_count>=2 stop at step 3: {:?}",
            out.steps
        );
    }

    // 8. Batched [Ctrl+T, paste_text] where Ctrl+T adds a UIA TabItem MUST NOT falsely promote
    //    `effect_verified=true` on `paste_text`!
    {
        let mut after_tab_uia = browser_uia.clone();
        after_tab_uia.elements.push(UiaElement {
            key: "new_tab".into(),
            kind: "TabItem".into(),
            name: "New Tab".into(),
            value: None,
            focused: false,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: false,
            select_pattern: true,
            selected: true,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: None,
        });
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![
                (
                    "t_new".into(),
                    "send_keys".into(),
                    json!({"chords": [{"key": "t", "mods": ["ctrl"]}]}),
                ),
                (
                    "p_batch".into(),
                    "paste_text".into(),
                    json!({"text": "https://batched.example", "submit": false}),
                ),
            ]),
            MockReply::Content("已批量打开新标签并粘贴。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Editor")],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone(), after_tab_uia]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("新建标签页并粘贴网址").await;
        assert_eq!(out.steps, vec!["send_keys", "paste_text"]);

        let reqs = rec.lock().unwrap();
        let receipt: serde_json::Value = serde_json::from_str(
            reqs.last()
                .unwrap()
                .body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["role"] == "tool")
                .unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            receipt["effect_verified"],
            json!(false),
            "controls added by earlier batched Ctrl+T must NOT falsely verify paste_text: {receipt}"
        );
    }

    // 9. Cross-batch stale UIA baseline: batch 1 `[Ctrl+T, list_windows]` skips UIA refresh,
    //    so batch 2 standalone `paste_text` MUST NOT inherit Ctrl+T's newly added tab as `effect_verified=true`!
    {
        let mut after_tab_uia = browser_uia.clone();
        after_tab_uia.elements.push(UiaElement {
            key: "stale_new_tab".into(),
            kind: "TabItem".into(),
            name: "New Tab".into(),
            value: None,
            focused: false,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: false,
            select_pattern: true,
            selected: true,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: None,
        });
        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![
                (
                    "t_new2".into(),
                    "send_keys".into(),
                    json!({"chords": [{"key": "t", "mods": ["ctrl"]}]}),
                ),
                ("lw".into(), "list_windows".into(), json!({})),
            ]),
            MockReply::ToolCalls(vec![(
                "p_after_stale".into(),
                "paste_text".into(),
                json!({"text": "https://stale-baseline.example", "submit": false}),
            )]),
            MockReply::Content("已完成跨批次粘贴验证。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Editor")],
            uia_snapshots: VecDeque::from(vec![browser_uia, after_tab_uia]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("先新建标签查窗口再粘贴").await;
        assert_eq!(out.steps, vec!["send_keys", "list_windows", "paste_text"]);

        let reqs = rec.lock().unwrap();
        let receipt: serde_json::Value = serde_json::from_str(
            reqs.last()
                .unwrap()
                .body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["role"] == "tool")
                .unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            receipt["effect_verified"],
            json!(false),
            "stale UIA baseline after [Ctrl+T, list_windows] must NOT falsely verify next-batch paste_text: {receipt}"
        );
    }
}

#[tokio::test]
async fn e2e_paste_text_round8_identity_cache_batch_watch_and_verified_cycle_guards() {
    let browser_uia = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Window A".into(),
        bounds: "0,0,1280,720".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "addr".into(),
                kind: "Edit".into(),
                name: "Address".into(),
                value: Some(String::new()),
                focused: true,
                enabled: true,
                value_writable: true,
                text_editable: true,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: false,
                bounds: Some([120, 48, 860, 80]),
            },
            UiaElement {
                key: "btn_go".into(),
                kind: "Button".into(),
                name: "Go".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: false,
                bounds: Some([880, 48, 940, 80]),
            },
        ],
    };
    let modal_uia = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Recycled Replacement".into(),
        bounds: "100,100,600,400".into(),
        truncated: false,
        elements: vec![UiaElement {
            key: "confirm_ok".into(),
            kind: "Button".into(),
            name: "Confirm".into(),
            value: None,
            focused: true,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: true,
            select_pattern: false,
            selected: false,
            password: false,
            inside_doc: false,
            shallow: false,
            bounds: Some([220, 260, 320, 300]),
        }],
    };
    // Build a valid 64x64 PNG with high-contrast buttons for region/SoM screenshot tests.
    let make_valid_png_data_url = || -> String {
        let mut img = image::RgbImage::from_pixel(128, 128, image::Rgb([240, 240, 240]));
        for y in 20..50 {
            for x in 20..60 {
                img.put_pixel(x, y, image::Rgb([20, 90, 200]));
            }
        }
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        )
    };

    // 1. Recycled window ID (same id="100", different pid=200) MUST remain
    //    `active_window_changed=true` and `title_changed=false` after UI diff runs!
    {
        let mut old_w = browser_win("Old App");
        old_w.id = "100".into();
        old_w.pid = 100;
        let mut recycled_w = browser_win("Recycled Replacement");
        recycled_w.id = "100".into();
        recycled_w.pid = 200;
        recycled_w.active = true;

        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "p_recycle".into(),
                "paste_text".into(),
                json!({"text": "trigger", "submit": false}),
            )]),
            MockReply::Content("窗口已替换为新进程。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![old_w],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone(), modal_uia.clone()]),
            switch_active_window_on_paste: Some(recycled_w),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("测试复用窗口ID替换").await;
        assert_eq!(out.steps, vec!["paste_text"]);

        let reqs = rec.lock().unwrap();
        let receipt: serde_json::Value = serde_json::from_str(
            reqs.last()
                .unwrap()
                .body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["role"] == "tool")
                .unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            receipt["active_window_changed"],
            json!(true),
            "recycled window ID with different PID must keep active_window_changed=true after UI diff: {receipt}"
        );
        assert_eq!(
            receipt["title_changed"],
            json!(false),
            "recycled window ID must NOT report same-window title_changed=true: {receipt}"
        );
        assert!(
            receipt.get("dialog_controls").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty()),
            "replacement window controls should be surfaced as dialog_controls: {receipt}"
        );
    }

    // 2. Cropped screenshot `last_region` on window A MUST be cleared on window switch to B
    //    (both across steps AND mid-batch AND after partially failed paste_text)!
    {
        let mut win_a = browser_win("Window A");
        win_a.id = "100".into();
        win_a.pid = 100;
        win_a.active = true;
        let mut win_b = browser_win("Window B");
        win_b.id = "200".into();
        win_b.pid = 200;
        win_b.active = false;
        let png = make_valid_png_data_url();

        // 2a: screenshot(region) on A -> paste_text(window_id=200) -> click_point(x=830, y=500)
        let (url, _rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "s1".into(),
                "screenshot".into(),
                json!({"window_id": "100", "region": [250, 450, 750, 700]}),
            )]),
            MockReply::ToolCalls(vec![(
                "p1".into(),
                "paste_text".into(),
                json!({"window_id": "200", "text": "hello B", "submit": false}),
            )]),
            MockReply::ToolCalls(vec![(
                "c1".into(),
                "click_point".into(),
                json!({"x": 830, "y": 500, "refine": false}),
            )]),
            MockReply::Content("已完成跨窗口点击。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win_a.clone(), win_b.clone()],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            capture_frames: VecDeque::from(vec![png.clone()]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, true);
        let out = engine.run("裁剪A后粘贴B再点击B").await;
        assert_eq!(out.steps, vec!["screenshot", "paste_text", "click_point"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            actions.iter().any(|a| a == "click_rel:200:830,500"),
            "click on window B must NOT remap x=830 through window A's stale crop [250..750]: {actions:?}"
        );

        // 2b: mid-batch `[paste_text(window_id=200), click_point(x=830, y=500)]` after crop on A
        //     AND `[paste_text(window_id=200, submit=true) with failed Enter]` followed by click on B!
        let (url2, _rec2) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "s_a".into(),
                "screenshot".into(),
                json!({"window_id": "100", "region": [250, 450, 750, 700]}),
            )]),
            MockReply::ToolCalls(vec![
                (
                    "p_b".into(),
                    "paste_text".into(),
                    json!({"window_id": "200", "text": "batch B", "submit": false}),
                ),
                (
                    "c_b".into(),
                    "click_point".into(),
                    json!({"x": 830, "y": 500, "refine": false}),
                ),
            ]),
            // Switch back to A, crop A again, then partially fail paste_text(submit=true) on B
            MockReply::ToolCalls(vec![(
                "s_a2".into(),
                "screenshot".into(),
                json!({"window_id": "100", "region": [250, 450, 750, 700]}),
            )]),
            MockReply::ToolCalls(vec![(
                "p_b_partial".into(),
                "paste_text".into(),
                json!({"window_id": "200", "text": "partial B", "submit": true}),
            )]),
            MockReply::ToolCalls(vec![(
                "c_b2".into(),
                "click_point".into(),
                json!({"x": 830, "y": 500, "refine": false}),
            )]),
            MockReply::Content("已完成批内与部分失败缓存清理验证。".into()),
        ])
        .await;
        let backend2 = StatefulMockBackend::new(BackendState {
            windows: vec![win_a.clone(), win_b.clone()],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            capture_frames: VecDeque::from(vec![png.clone(), png]),
            send_keys_results: VecDeque::from(vec![Ok(false)]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine2 = make_engine(backend2.clone(), url2, true);
        let out2 = engine2.run("测试批内切换和部分失败粘贴后点击B").await;
        assert_eq!(
            out2.steps,
            vec![
                "screenshot",
                "paste_text",
                "click_point",
                "screenshot",
                "paste_text",
                "click_point"
            ]
        );
        let actions2 = backend2.st.lock().unwrap().actions.clone();
        assert_eq!(
            actions2.iter().filter(|a| a.as_str() == "click_rel:200:830,500").count(),
            2,
            "both mid-batch and post-partial-failure clicks on B must land at exact 830,500: {actions2:?}"
        );
    }

    // 3. Rejected `send_keys` in a sequential batch MUST abort subsequent implicit-target
    //    `paste_text(..., submit=true)` so window A is NEVER mutated!
    {
        let mut win_a = browser_win("Window A");
        win_a.id = "100".into();
        win_a.active = true;
        let mut win_b = browser_win("Window B");
        win_b.id = "200".into();
        win_b.active = false;

        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![
                (
                    "bad_sk".into(),
                    "send_keys".into(),
                    json!({
                        "window_id": "200",
                        "chords": [
                            {"key": "l", "mods": ["ctrl"]},
                            {"key": "a"},
                            {"key": "delete"}
                        ]
                    }),
                ),
                (
                    "dep_paste".into(),
                    "paste_text".into(),
                    json!({"text": "should-never-hit-A", "submit": true}),
                ),
            ]),
            MockReply::Content("已拦截错误快捷键并跳过后续依赖粘贴。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win_a, win_b],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("测试批量错误快捷键中止后续粘贴").await;
        assert_eq!(out.steps, vec!["send_keys"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            actions.is_empty(),
            "rejected batched send_keys must execute 0 Focus, 0 send_keys, 0 paste, 0 Enter: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let tool_msgs: Vec<&serde_json::Value> = reqs
            .last()
            .unwrap()
            .body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .collect();
        assert_eq!(tool_msgs.len(), 2, "both tool_call_ids must have matching tool messages");
        assert_eq!(tool_msgs[1]["tool_call_id"], json!("dep_paste"));
        let skipped_body: serde_json::Value =
            serde_json::from_str(tool_msgs[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(skipped_body["skipped"], json!(true));
    }

    // 4. Foreground loss / recycled ID during `begin_visual_watch` (with NO soft hold)
    //    MUST stop `paste_text` before dispatching any clipboard paste or Enter!
    {
        let mut win_a = browser_win("Window A");
        win_a.id = "100".into();
        win_a.pid = 100;
        win_a.active = true;
        let mut recycled_a = browser_win("Recycled Window");
        recycled_a.id = "100".into();
        recycled_a.pid = 999;
        recycled_a.active = true;

        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "p_watch_lost".into(),
                "paste_text".into(),
                json!({"text": "must-not-dispatch", "submit": true}),
            )]),
            MockReply::Content("检测到前台窗口已变化，已取消粘贴。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win_a],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            // Swap the foreground window ONLY when `begin_visual_watch` is called (no soft hold):
            // proves foreground confirmation runs strictly AFTER watch creation, not before.
            visual_settle_outcomes: VecDeque::from(vec![
                kv_core::types::VisualSettleOutcome::Settled {
                    first_change_ms: 10,
                    settled_ms: 20,
                    change_events: 1,
                },
            ]),
            switch_active_window_on_visual_watch: Some(recycled_a),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("测试观察令牌期间前台窗口被替换").await;
        assert_eq!(out.steps, vec!["paste_text"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            actions.is_empty(),
            "foreground identity loss during watch setup must dispatch 0 paste and 0 Enter: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let receipt: serde_json::Value = serde_json::from_str(
            reqs.last()
                .unwrap()
                .body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["role"] == "tool")
                .unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(receipt["ok"], json!(false));
        assert_eq!(receipt["input_dispatched"], json!(false));
        assert_eq!(receipt["submit_dispatched"], json!(false));
    }

    // 5. Three verified repetitions of `paste_text("x") -> send_keys(Tab)` MUST NOT
    //    prematurely terminate the turn before filling subsequent fields!
    {
        let mut replies = vec![MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into())];
        for i in 1..=3 {
            replies.push(MockReply::ToolCalls(vec![(
                format!("vp_{i}"),
                "paste_text".into(),
                json!({"text": "x", "submit": false}),
            )]));
            replies.push(MockReply::ToolCalls(vec![(
                format!("vt_{i}"),
                "send_keys".into(),
                json!({"chords": [{"key": "tab"}]}),
            )]));
        }
        replies.push(MockReply::ToolCalls(vec![(
            "vp_final".into(),
            "paste_text".into(),
            json!({"text": "final-row", "submit": false}),
        )]));
        replies.push(MockReply::Content("已填完所有含相同默认值的字段。".into()));

        let (url, _rec) = spawn_mock_kvmem(replies).await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Form")],
            uia_snapshots: VecDeque::from(vec![browser_uia]),
            visual_settle_outcomes: VecDeque::from(vec![
                kv_core::types::VisualSettleOutcome::Settled {
                    first_change_ms: 10,
                    settled_ms: 20,
                    change_events: 1,
                },
                kv_core::types::VisualSettleOutcome::Settled {
                    first_change_ms: 10,
                    settled_ms: 20,
                    change_events: 1,
                },
                kv_core::types::VisualSettleOutcome::Settled {
                    first_change_ms: 10,
                    settled_ms: 20,
                    change_events: 1,
                },
                kv_core::types::VisualSettleOutcome::Settled {
                    first_change_ms: 10,
                    settled_ms: 20,
                    change_events: 1,
                },
            ]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend, url, false);
        let out = engine.run("给三个表单字段填入x并继续填最后一行").await;
        assert_eq!(
            out.steps.len(),
            7,
            "verified paste_text('x')->Tab x3 must NOT abort before step 7: {:?}",
            out.steps
        );
        assert!(out.reply.contains("已填完"));
    }
}

#[tokio::test]
async fn e2e_paste_text_round9_focus_confirm_window_id_repeat_and_visual_mode_guards() {
    let browser_uia = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Window A".into(),
        bounds: "0,0,1280,720".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "addr".into(),
                kind: "Edit".into(),
                name: "Address".into(),
                value: Some(String::new()),
                focused: true,
                enabled: true,
                value_writable: true,
                text_editable: true,
                invoke_pattern: false,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: false,
                bounds: Some([120, 48, 860, 80]),
            },
            UiaElement {
                key: "btn_go".into(),
                kind: "Button".into(),
                name: "Go".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: false,
                bounds: Some([880, 48, 940, 80]),
            },
        ],
    };

    // 1. Non-string explicit `window_id` (e.g. numeric 200) MUST be rejected instead of falling
    //    back to the active window A, and unactivated `send_keys` focus MUST abort batched paste!
    {
        let mut win_a = browser_win("Window A");
        win_a.id = "100".into();
        win_a.active = true;
        let mut win_b = browser_win("Window B");
        win_b.id = "200".into();
        win_b.active = false;

        let (url, _rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "num_wid_paste".into(),
                "paste_text".into(),
                json!({"window_id": 200, "text": "must-not-hit-A", "submit": true}),
            )]),
            MockReply::ToolCalls(vec![(
                "num_wid_keys".into(),
                "send_keys".into(),
                json!({"window_id": 200, "chords": [{"key": "enter"}]}),
            )]),
            MockReply::ToolCalls(vec![
                (
                    "sk_unactivated".into(),
                    "send_keys".into(),
                    json!({"window_id": "200", "chords": [{"key": "l", "mods": ["ctrl"]}]}),
                ),
                (
                    "dep_paste_after_unactivated".into(),
                    "paste_text".into(),
                    json!({"text": "must-not-paste-into-A", "submit": true}),
                ),
            ]),
            MockReply::Content("已阻止错误窗口ID与未激活焦点导致的误粘贴。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win_a, win_b],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            focus_no_activate_ids: vec!["200".into()],
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("测试数字窗口ID与未激活焦点保护").await;
        assert_eq!(out.steps, vec!["paste_text", "send_keys", "send_keys"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            actions
                .iter()
                .all(|a| !a.starts_with("paste:") && !a.starts_with("keys:")),
            "neither numeric window_id nor unactivated send_keys batch may dispatch paste/keys: {actions:?}"
        );
    }

    // 2. Duplicate paste batch (`[dup, dup, dup, dup]`) MUST stop at #3 when `stopped_by_repeat`
    //    fires, skipping #4 instead of dispatching all 4!
    {
        let (url, _rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![
                (
                    "d1".into(),
                    "paste_text".into(),
                    json!({"text": "dup", "submit": false}),
                ),
                (
                    "d2".into(),
                    "paste_text".into(),
                    json!({"text": "dup", "submit": false}),
                ),
                (
                    "d3".into(),
                    "paste_text".into(),
                    json!({"text": "dup", "submit": false}),
                ),
                (
                    "d4".into(),
                    "paste_text".into(),
                    json!({"text": "dup", "submit": false}),
                ),
            ]),
            MockReply::Content("检测到重复粘贴，已中止后续重复调用。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![browser_win("Editor")],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone()]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("测试批内重复粘贴及时熔断").await;
        assert_eq!(out.steps.len(), 3, "4th duplicate paste in batch must be skipped: {:?}", out.steps);
        let paste_count = backend
            .st
            .lock()
            .unwrap()
            .actions
            .iter()
            .filter(|a| a.starts_with("paste:"))
            .count();
        assert_eq!(paste_count, 3, "must dispatch at most 3 pastes, never 4");
    }

    // 3. Clearing `last_ctrl_map` on window switch MUST NOT bypass destructive `act_control`
    //    confirmation (live UIA lookup restores the control label and fires ConfirmRequest)!
    {
        let mut win_a = browser_win("Window A");
        win_a.id = "100".into();
        win_a.active = true;
        let mut win_b = browser_win("Window B");
        win_b.id = "200".into();
        win_b.active = false;
        let destructive_b_uia = UiaTreeSnapshot {
            window_id: "200".into(),
            title: "Window B".into(),
            bounds: "0,0,1280,720".into(),
            truncated: false,
            elements: vec![UiaElement {
                key: "btn_nuke".into(),
                kind: "Button".into(),
                name: "Delete All".into(),
                value: None,
                focused: false,
                enabled: true,
                value_writable: false,
                text_editable: false,
                invoke_pattern: true,
                select_pattern: false,
                selected: false,
                password: false,
                inside_doc: false,
                shallow: false,
                bounds: Some([400, 300, 520, 340]),
            }],
        };

        let (url, _rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![
                (
                    "p_switch_b".into(),
                    "paste_text".into(),
                    json!({"window_id": "200", "text": "hello", "submit": false}),
                ),
                (
                    "act_nuke".into(),
                    "act_control".into(),
                    json!({"window_id": "200", "key": "btn_nuke", "action": "invoke"}),
                ),
                (
                    "after_cancel".into(),
                    "paste_text".into(),
                    json!({"text": "must-be-skipped-after-cancel", "submit": true}),
                ),
            ]),
            MockReply::Content("高风险操作已被确认门拦截。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win_a, win_b],
            uia_snapshots: VecDeque::from(vec![browser_uia.clone(), destructive_b_uia]),
            confirm_decision: Some(ConfirmDecision::Cancelled),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, false);
        let out = engine.run("切到B后点击高风险删除全部按钮").await;
        assert_eq!(out.steps, vec!["paste_text", "act_control"]);
        let st = backend.st.lock().unwrap();
        assert_eq!(
            st.confirm_requests.len(),
            1,
            "destructive act_control after mid-batch cache invalidation must STILL trigger ConfirmRequest"
        );
        assert!(
            st.actions.iter().all(|a| !a.starts_with("invoke:") && !a.contains("must-be-skipped-after-cancel")),
            "cancelled confirmation must invoke 0 controls and skip trailing batched paste: {:?}",
            st.actions
        );
    }

    // 4. Ordinary editable window B MUST use clipboard paste (NOT literal_keys) even after
    //    capturing a screenshot of window A!
    {
        let mut win_a = browser_win("Canvas A");
        win_a.id = "100".into();
        win_a.active = true;
        let mut win_b = browser_win("Normal Editor B");
        win_b.id = "200".into();
        win_b.active = false;
        let empty_uia = UiaTreeSnapshot {
            window_id: "100".into(),
            title: "Canvas A".into(),
            bounds: "0,0,1280,720".into(),
            truncated: false,
            elements: vec![],
        };

        let (url, rec) = spawn_mock_kvmem(vec![
            MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
            MockReply::ToolCalls(vec![(
                "p_edit_b".into(),
                "paste_text".into(),
                json!({"window_id": "200", "text": "ordinary text", "submit": false}),
            )]),
            MockReply::Content("已通过剪贴板粘贴到普通窗口B。".into()),
        ])
        .await;
        let backend = StatefulMockBackend::new(BackendState {
            windows: vec![win_a, win_b],
            uia_snapshots: VecDeque::from(vec![empty_uia, browser_uia]),
            mutate_on_action: false,
            ..Default::default()
        });
        let engine = make_engine(backend.clone(), url, true);
        let out = engine.run("向普通窗口B粘贴文本").await;
        assert_eq!(out.steps, vec!["paste_text"]);
        let actions = backend.st.lock().unwrap().actions.clone();
        assert!(
            actions.iter().any(|a| a == "paste:200:ordinary text"),
            "window B must use clipboard paste, NOT inherit window A's visual_only literal_keys: {actions:?}"
        );
        let reqs = rec.lock().unwrap();
        let receipt: serde_json::Value = serde_json::from_str(
            reqs.last()
                .unwrap()
                .body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["role"] == "tool")
                .unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(receipt["input_method"], json!("clipboard"));
    }
}

#[tokio::test]
async fn e2e_noop_modifier_shortcut_reports_visual_changed_false_and_streams_kv_metrics() {
    use base64::Engine as _;
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let mut buf = Vec::new();
    RgbImage::from_pixel(320, 200, Rgb([42, 48, 60]))
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .unwrap();
    let static_png = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    );

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "sc1".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "h", "mods": ["ctrl"]}]}),
        )]),
        MockReply::Content("快捷键未生效，已转为直接检查界面控件。".into()),
    ])
    .await;

    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Document Editor".into(),
        bounds: "0,0,1280,720".into(),
        truncated: false,
        elements: vec![],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Document Editor")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        capture_frames: VecDeque::from(vec![
            static_png.clone(),
            static_png.clone(),
            static_png.clone(),
            static_png,
        ]),
        mutate_on_action: false,
        ..Default::default()
    });
    let kv_events = Arc::new(std::sync::Mutex::new(Vec::<kv_core::types::HudKvMetrics>::new()));
    let kv_events_sink = kv_events.clone();
    let engine = make_engine(backend, url, false).with_kv_metrics_sink(Arc::new(move |m| {
        kv_events_sink.lock().unwrap().push(m);
    }));

    let out = engine
        .run("In the current editor window, open Find and Replace with Ctrl+H and replace the target text if the dialog appears.")
        .await;
    assert_eq!(out.steps, vec!["send_keys"]);

    let reqs = rec.lock().unwrap();
    let receipt_str = reqs
        .last()
        .unwrap()
        .body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .expect("missing send_keys tool receipt");
    let receipt: serde_json::Value = serde_json::from_str(receipt_str).unwrap();
    assert_eq!(receipt["ok"], json!(true));
    assert_eq!(receipt["visual_changed"], json!(false));
    let hint = receipt["hint"]
        .as_str()
        .expect("expected actionable hint for zero-visual-change modifier shortcut");
    assert!(hint.contains("inspect_window") && hint.contains("double-click"));

    let streamed = kv_events.lock().unwrap();
    assert!(
        !streamed.is_empty(),
        "expected live HudKvMetrics events streamed on LLM calls"
    );
    assert!(
        streamed.last().unwrap().kv_hit_pct.is_some(),
        "expected non-None kv_hit_pct in live HUD metrics: {:?}",
        *streamed
    );
}

#[tokio::test]
async fn e2e_subgoal_progressing_32_step_task_extends_and_succeeds() {
    let dir = std::env::temp_dir().join(format!("kvdive-e2e-32step-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let mut replies: Vec<MockReply> = Vec::with_capacity(33);
    for i in 0..32 {
        let fpath = dir.join(format!("step_{:02}.txt", i));
        replies.push(MockReply::ToolCalls(vec![(
            format!("w_{}", i),
            "write_file".into(),
            json!({
                "path": fpath.to_string_lossy().to_string(),
                "content": format!("milestone {}", i)
            }),
        )]));
    }
    replies.push(MockReply::Content("全部 32 步跨应用任务已完成。".into()));

    let (url, _rec) = spawn_mock_kvmem(replies).await;
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Workspace Hub")],
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.fast_route_mode = FastRouteMode::Direct;
    cfg.fast_enabled = false;
    cfg.shell_actions = true;
    cfg.worker = None;
    cfg.max_extended_steps = 48;

    let engine = DesktopEngine::new(backend, cfg);
    let out = engine.run("依次写出 32 个阶段文件并确认完成").await;

    assert_eq!(out.steps.len(), 32, "all 32 tool steps must execute");
    assert!(
        out.extended_steps_used >= 5,
        "expected >= 5 extended iterations beyond base 28, got {}",
        out.extended_steps_used
    );
    assert!(
        out.reply.contains("全部 32 步"),
        "unexpected reply: {}",
        out.reply
    );
    assert!(dir.join("step_31.txt").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_subgoal_stagnant_looping_task_terminates_without_burning_extension() {
    let mut replies: Vec<MockReply> = Vec::with_capacity(32);
    for i in 0..30 {
        replies.push(MockReply::ToolCalls(vec![(
            format!("k_{}", i),
            "send_keys".into(),
            json!({"chords": [{"key": "f2"}]}),
        )]));
    }
    replies.push(MockReply::Content("状态未变化，已停止。".into()));

    let (url, _rec) = spawn_mock_kvmem(replies).await;
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Static Screen")],
        mutate_on_action: false,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.fast_route_mode = FastRouteMode::Direct;
    cfg.fast_enabled = false;
    cfg.verify_enabled = true;
    cfg.max_extended_steps = 48;

    let engine = DesktopEngine::new(backend, cfg);
    let out = engine.run("持续按 F2 直到页面刷新").await;

    assert_eq!(
        out.extended_steps_used, 0,
        "stagnant looping task must never burn extended step budget"
    );
    assert!(
        out.steps.len() <= 10,
        "stagnant loop must terminate early, executed {} steps",
        out.steps.len()
    );
}

#[tokio::test]
async fn e2e_recovery_zero_change_shortcut_triggers_strategy_switch_hint() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "k1".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "f2"}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "k2".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "f2"}]}),
        )]),
        MockReply::Content("检测到快捷键无响应，改用其他方式。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Editor View")],
        mutate_on_action: false,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.fast_route_mode = FastRouteMode::Direct;
    cfg.fast_enabled = false;
    cfg.verify_enabled = true;

    let engine = DesktopEngine::new(backend, cfg);
    let out = engine.run("按 F2 重命名当前项").await;

    assert!(
        out.recovery_interventions >= 1,
        "expected >= 1 recovery intervention, got {}",
        out.recovery_interventions
    );
    let reqs = rec.lock().unwrap();
    let saw_strategy_switch = reqs.iter().any(|r| {
        r.body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| {
                m["content"].as_str().is_some_and(|s| {
                    s.contains("[RECOVERY — STRATEGY SWITCH]") && s.contains("double-click")
                })
            })
    });
    assert!(
        saw_strategy_switch,
        "expected [RECOVERY — STRATEGY SWITCH] cue in planner context"
    );
}

#[tokio::test]
async fn e2e_recovery_modal_focus_steal_triggers_dialog_recovery_hint() {
    let mut main_win = browser_win("Main Workspace");
    main_win.id = "100".into();
    main_win.bounds = Some("0,0,1280,800".into());

    let mut small_modal = browser_win("Unexpected Alert");
    small_modal.id = "900".into();
    small_modal.active = true;
    small_modal.bounds = Some("440,300,820,480".into());

    let empty_modal_uia = UiaTreeSnapshot {
        window_id: "900".into(),
        title: "Unexpected Alert".into(),
        bounds: "440,300,820,480".into(),
        truncated: false,
        elements: vec![],
    };

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "p1".into(),
            "paste_text".into(),
            json!({"window_id": "100", "text": "hello", "submit": false}),
        )]),
        MockReply::Content("检测到弹窗抢占焦点，先处理弹窗。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![main_win],
        uia_snapshots: VecDeque::from(vec![
            UiaTreeSnapshot {
                window_id: "100".into(),
                title: "Main Workspace".into(),
                bounds: "0,0,1280,800".into(),
                truncated: false,
                elements: vec![
                    UiaElement {
                        key: "0/1".into(),
                        kind: "Edit".into(),
                        name: "Body".into(),
                        enabled: true,
                        value_writable: true,
                        inside_doc: true,
                        bounds: Some([100, 100, 600, 200]),
                        ..Default::default()
                    },
                    UiaElement {
                        key: "0/2".into(),
                        kind: "Button".into(),
                        name: "Apply".into(),
                        enabled: true,
                        invoke_pattern: true,
                        inside_doc: true,
                        bounds: Some([100, 220, 200, 260]),
                        ..Default::default()
                    },
                    UiaElement {
                        key: "0/3".into(),
                        kind: "Button".into(),
                        name: "Reset".into(),
                        enabled: true,
                        invoke_pattern: true,
                        inside_doc: true,
                        bounds: Some([220, 220, 320, 260]),
                        ..Default::default()
                    },
                ],
            },
            empty_modal_uia,
        ]),
        switch_active_window_on_paste: Some(small_modal),
        mutate_on_action: false,
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.fast_route_mode = FastRouteMode::Direct;
    cfg.fast_enabled = false;

    let engine = DesktopEngine::new(backend, cfg);
    let out = engine.run("在正文里输入 hello").await;

    assert!(
        out.recovery_interventions >= 1,
        "expected modal focus-steal recovery intervention"
    );
    let reqs = rec.lock().unwrap();
    let saw_modal_cue = reqs.iter().any(|r| {
        r.body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| {
                m["content"].as_str().is_some_and(|s| {
                    s.contains("[RECOVERY — MODAL/FOCUS]")
                        && s.contains("Unexpected Alert")
                        && s.contains("Escape")
                })
            })
    });
    assert!(
        saw_modal_cue,
        "expected [RECOVERY — MODAL/FOCUS] cue naming the stealing dialog"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn e2e_worker_artifact_manifest_surfaces_verified_paths_and_sizes() {
    let dir = std::env::temp_dir().join(format!("kvdive-e2e-wmanifest-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "dw1".into(),
            "delegate_worker".into(),
            json!({
                "task": "generate deliverables",
                "workdir": dir.to_string_lossy().to_string(),
                "open_output": false
            }),
        )]),
        MockReply::Content("已确认产物清单并完成。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Workspace")],
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = false;
    cfg.fast_route_mode = FastRouteMode::Direct;
    cfg.fast_enabled = false;
    cfg.worker = Some(WorkerConfig {
        cmd: "sh".into(),
        args: vec![
            "-c".into(),
            "mkdir -p sub && printf 'hello manifest' > summary.md && printf 'k,v\\n1,2\\n' > sub/metrics.csv && echo done".into(),
        ],
        workdir: Some(dir.to_string_lossy().to_string()),
        timeout_sec: 30,
        ..Default::default()
    });

    let engine = DesktopEngine::new(backend, cfg);
    let out = engine.run("让后台助手生成汇总文件并核对结果").await;
    assert_eq!(out.steps, vec!["delegate_worker"]);

    let reqs = rec.lock().unwrap();
    let saw_manifest = reqs.iter().any(|r| {
        r.body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| {
                m["content"].as_str().is_some_and(|s| {
                    s.contains("[WORKER ARTIFACTS")
                        && s.contains("summary.md (14 B)")
                        && s.contains("sub/metrics.csv (8 B)")
                })
            })
    });
    assert!(
        saw_manifest,
        "expected [WORKER ARTIFACTS] manifest with verified relative paths and byte sizes"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_tiered_dual_endpoint_routes_escalates_and_deescalates() {
    let dir = std::env::temp_dir().join(format!("kvdive-e2e-tiered-dual-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let missing_file = dir.join("does_not_exist.txt");
    let out1 = dir.join("ok1.txt");
    let out2 = dir.join("ok2.txt");

    // Fast endpoint handles step 0 (triggers tool error) and step 3 (after de-escalation!).
    let (fast_url, fast_rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "r0".into(),
            "read_file".into(),
            json!({"path": missing_file.to_string_lossy().to_string()}),
        )]),
        MockReply::Content("双层路由恢复并已降级回快速层完成。".into()),
    ])
    .await;

    // Strong endpoint handles step 1 (error escalation) and step 2 (hysteresis verification).
    let (strong_url, strong_rec) = spawn_mock_kvmem(vec![
        MockReply::ToolCalls(vec![(
            "w1".into(),
            "write_file".into(),
            json!({"path": out1.to_string_lossy().to_string(), "content": "one"}),
        )]),
        MockReply::ToolCalls(vec![(
            "w2".into(),
            "write_file".into(),
            json!({"path": out2.to_string_lossy().to_string(), "content": "two"}),
        )]),
    ])
    .await;

    let normal_uia = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Workspace".into(),
        bounds: "0,0,1280,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "0/1".into(),
                kind: "Edit".into(),
                name: "Draft".into(),
                enabled: true,
                value_writable: true,
                inside_doc: true,
                bounds: Some([80, 80, 600, 140]),
                ..Default::default()
            },
            UiaElement {
                key: "0/2".into(),
                kind: "Button".into(),
                name: "Check".into(),
                enabled: true,
                invoke_pattern: true,
                inside_doc: true,
                bounds: Some([80, 160, 180, 200]),
                ..Default::default()
            },
            UiaElement {
                key: "0/3".into(),
                kind: "Button".into(),
                name: "Done".into(),
                enabled: true,
                invoke_pattern: true,
                inside_doc: true,
                bounds: Some([200, 160, 300, 200]),
                ..Default::default()
            },
        ],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Workspace")],
        uia_snapshots: VecDeque::from(vec![normal_uia]),
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = strong_url;
    cfg.model = "strong-35b".into();
    cfg.kvcache_enabled = false;
    cfg.fast_route_mode = FastRouteMode::Direct;
    cfg.fast_enabled = false;
    cfg.shell_actions = true;
    cfg.worker = None;
    cfg.tiered = TieredRoutingConfig {
        fast_model: Some("fast-7b".into()),
        fast_url: Some(fast_url),
        ..Default::default()
    };

    let engine = DesktopEngine::new(backend, cfg);
    let out = engine.run("检查草稿").await;

    assert_eq!(out.tier_fast_calls, 2);
    assert_eq!(out.tier_strong_calls, 2);
    assert_eq!(out.tier_escalations, 1);

    let f_reqs = fast_rec.lock().unwrap();
    let s_reqs = strong_rec.lock().unwrap();
    assert_eq!(f_reqs.len(), 2);
    assert_eq!(s_reqs.len(), 2);
    assert!(f_reqs.iter().all(|r| r.body["model"] == json!("fast-7b")));
    assert!(s_reqs.iter().all(|r| r.body["model"] == json!("strong-35b")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_tiered_single_server_adaptive_thinking_budget() {
    let dir = std::env::temp_dir().join(format!("kvdive-e2e-tiered-think-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let missing_file = dir.join("missing.txt");
    let out1 = dir.join("a.txt");
    let out2 = dir.join("b.txt");

    let (url, rec) = spawn_mock_kvmem(vec![
        // Step 0 (Fast -> low budget 32)
        MockReply::ToolCalls(vec![(
            "r0".into(),
            "read_file".into(),
            json!({"path": missing_file.to_string_lossy().to_string()}),
        )]),
        // Step 1 (Escalated on error -> high budget 384)
        MockReply::ToolCalls(vec![(
            "w1".into(),
            "write_file".into(),
            json!({"path": out1.to_string_lossy().to_string(), "content": "a"}),
        )]),
        // Step 2 (Strong hysteresis -> high budget 384)
        MockReply::ToolCalls(vec![(
            "w2".into(),
            "write_file".into(),
            json!({"path": out2.to_string_lossy().to_string(), "content": "b"}),
        )]),
        // Step 3 (De-escalated back to Fast -> low budget 32)
        MockReply::Content("单机分层思考预算切换验证通过。".into()),
    ])
    .await;

    let normal_uia = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Workspace".into(),
        bounds: "0,0,1280,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "0/1".into(),
                kind: "Edit".into(),
                name: "Input".into(),
                enabled: true,
                value_writable: true,
                inside_doc: true,
                bounds: Some([80, 80, 600, 140]),
                ..Default::default()
            },
            UiaElement {
                key: "0/2".into(),
                kind: "Button".into(),
                name: "Run".into(),
                enabled: true,
                invoke_pattern: true,
                inside_doc: true,
                bounds: Some([80, 160, 180, 200]),
                ..Default::default()
            },
            UiaElement {
                key: "0/3".into(),
                kind: "Button".into(),
                name: "Close".into(),
                enabled: true,
                invoke_pattern: true,
                inside_doc: true,
                bounds: Some([200, 160, 300, 200]),
                ..Default::default()
            },
        ],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Workspace")],
        uia_snapshots: VecDeque::from(vec![normal_uia]),
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.model = "qwen4-35b-a3b".into();
    cfg.kvcache_enabled = false;
    cfg.fast_route_mode = FastRouteMode::Direct;
    cfg.fast_enabled = false;
    cfg.shell_actions = true;
    cfg.worker = None;
    cfg.tiered = TieredRoutingConfig {
        tiered_thinking: true,
        tiered_think_low: Some(32),
        tiered_think_high: Some(384),
        ..Default::default()
    };

    let engine = DesktopEngine::new(backend, cfg);
    let out = engine.run("查看状态").await;

    assert_eq!(out.tier_fast_calls, 2);
    assert_eq!(out.tier_strong_calls, 2);
    assert_eq!(out.tier_escalations, 1);

    let reqs = rec.lock().unwrap();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[0].body["reasoning_budget_tokens"], json!(32));
    assert_eq!(reqs[1].body["reasoning_budget_tokens"], json!(384));
    assert_eq!(reqs[2].body["reasoning_budget_tokens"], json!(384));
    assert_eq!(reqs[3].body["reasoning_budget_tokens"], json!(32));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn e2e_click_point_aborts_compound_typing_and_blocks_blind_write_on_target_mismatch() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "screenshot".into(), json!({}))]),
        // Click aims at cell B4 with inline text="6399", but OS accessibility reports landed on B2
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "click_point".into(),
            json!({"x": 300, "y": 240, "target": "cell B4", "text": "6399", "press_enter": true, "refine": false}),
        )]),
        // Blind follow-up text write without moving focus must be blocked by the universal guard
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "send_keys".into(),
            json!({"text": "6399"}),
        )]),
        // Moving focus with arrow keys clears the mismatch so subsequent typing succeeds
        MockReply::ToolCalls(vec![(
            "tc3".into(),
            "send_keys".into(),
            json!({"chords": [{"key": "down", "repeat": 2}]}),
        )]),
        MockReply::ToolCalls(vec![(
            "tc4".into(),
            "send_keys".into(),
            json!({"text": "6399", "chords": [{"key": "enter"}]}),
        )]),
        MockReply::Content("已修正焦点并写入 6399。".into()),
    ])
    .await;

    let mut win = browser_win("Budget Table");
    win.control = Some("ControlType.DataItem \"B2\"".into());
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![win],
        mutate_on_action: true,
        control_at_point_seq: VecDeque::from(vec![Some("DataItem \"B2\"".into())]),
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("在表格 B4 写入 6399").await;
    assert_eq!(out.route, "delegate->agent");

    // Verify tc1 NEVER dispatched compound send_keys, tc2 was blocked, tc3 sent Down x2, tc4 sent 6399
    let actions = backend.st.lock().unwrap().actions.clone();
    let send_keys_actions: Vec<&String> = actions
        .iter()
        .filter(|a| a.starts_with("keys:"))
        .collect();
    assert_eq!(
        send_keys_actions.len(),
        2,
        "expected only arrow nav + post-nav write, never premature/wrong-target writes: {actions:?}"
    );
    assert!(
        send_keys_actions[0].contains("down"),
        "first keys must be arrow nav: {:?}",
        send_keys_actions
    );
    assert!(
        send_keys_actions[1].contains("6399"),
        "second keys must be post-nav write: {:?}",
        send_keys_actions
    );

    // Verify tc1 receipt reported target_mismatch=true, typed_ok=false, focused_control, and Down x2 hint
    let reqs = rec.lock().unwrap();
    let agent_reqs: Vec<&RecordedRequest> = reqs
        .iter()
        .filter(|r| r.body.get("tools").is_some())
        .collect();
    let tc1_tool = agent_reqs[2].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let tc1_val: Value = serde_json::from_str(tc1_tool).unwrap();
    assert_eq!(tc1_val["target_mismatch"], json!(true));
    assert_eq!(tc1_val["typed_ok"], json!(false));
    assert_eq!(tc1_val["focused_control"], json!("ControlType.DataItem \"B2\""));
    assert!(
        tc1_val["hint"]
            .as_str()
            .is_some_and(|h| h.contains("Down x2") && h.contains("ABORTED")),
        "expected mismatch abort + Down x2 hint: {tc1_tool}"
    );

    // Verify tc2 returned blocked error before dispatch
    let tc2_tool = agent_reqs[3].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        tc2_tool.contains("BLOCKED blind text entry after click mismatch"),
        "expected universal mismatch pre-write block, got: {tc2_tool}"
    );
}

#[tokio::test]
async fn e2e_act_control_falls_back_to_coords_when_uia_ipc_busy() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "inspect_window".into(), json!({}))]),
        MockReply::ToolCalls(vec![(
            "tc1".into(),
            "act_control".into(),
            json!({"key": "apply_btn", "action": "invoke"}),
        )]),
        MockReply::Content("已点击应用按钮。".into()),
    ])
    .await;

    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Dialog".into(),
        bounds: "0,0,1600,1000".into(),
        truncated: false,
        elements: vec![UiaElement {
            key: "apply_btn".into(),
            kind: "Button".into(),
            name: "Apply".into(),
            enabled: true,
            invoke_pattern: true,
            bounds: Some([760, 480, 840, 520]), // center = (800, 500) -> norm (500, 500)
            ..Default::default()
        }],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Dialog")],
        uia_snapshots: VecDeque::from(vec![snap]),
        uia_busy_error: true,
        mutate_on_action: true,
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("点击应用按钮").await;
    assert_eq!(out.route, "delegate->agent");
    assert_eq!(out.steps, vec!["inspect_window", "act_control"]);

    let actions = backend.st.lock().unwrap().actions.clone();
    assert!(
        actions.iter().any(|a| a == "click_rel:100:500,500"),
        "expected coordinate fallback click at (500,500) when UIA worker is busy: {actions:?}"
    );
    let reqs = rec.lock().unwrap();
    let last_msgs = reqs.last().unwrap().body["messages"].as_array().unwrap();
    let act_receipt = last_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let val: Value = serde_json::from_str(act_receipt).unwrap();
    assert_eq!(val["ok"], json!(true));
    assert_eq!(val["coords_fallback"], json!([500, 500]));
}

#[tokio::test]
async fn e2e_click_point_snaps_to_unique_nearby_uia_control() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![("tc0".into(), "inspect_window".into(), json!({}))]),
        MockReply::ToolCalls(vec![("tc1".into(), "screenshot".into(), json!({}))]),
        // Visual guess (505, 535) is 35 norm units off from Submit button @(500, 500)
        MockReply::ToolCalls(vec![(
            "tc2".into(),
            "click_point".into(),
            json!({"x": 505, "y": 535, "target": "Submit button"}),
        )]),
        MockReply::Content("已准确点击提交。".into()),
    ])
    .await;

    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Form".into(),
        bounds: "0,0,1600,1000".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "b_sub".into(),
                kind: "Button".into(),
                name: "Submit".into(),
                enabled: true,
                invoke_pattern: true,
                bounds: Some([760, 480, 840, 520]), // norm (500, 500)
                ..Default::default()
            },
            UiaElement {
                key: "b_can".into(),
                kind: "Button".into(),
                name: "Cancel".into(),
                enabled: true,
                invoke_pattern: true,
                bounds: Some([760, 520, 840, 560]), // norm (500, 540)
                ..Default::default()
            },
        ],
    };
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Form")],
        uia_snapshots: VecDeque::from(vec![snap]),
        mutate_on_action: true,
        control_at_point_seq: VecDeque::from(vec![Some("Button \"Submit\"".into())]),
        ..Default::default()
    });
    let engine = make_engine(backend.clone(), url, false);
    let out = engine.run("点击提交按钮").await;
    assert_eq!(out.route, "delegate->agent");

    let actions = backend.st.lock().unwrap().actions.clone();
    assert!(
        actions.iter().any(|a| a == "click_rel:100:500,500"),
        "expected click_point to snap to Submit @(500,500), got: {actions:?}"
    );
    let reqs = rec.lock().unwrap();
    let last_msgs = reqs.last().unwrap().body["messages"].as_array().unwrap();
    let click_receipt = last_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let val: Value = serde_json::from_str(click_receipt).unwrap();
    assert_eq!(val["snapped_to_control"]["to"], json!([500, 500]));
    assert!(val.get("target_mismatch").is_none());
}

#[tokio::test]
async fn e2e_screenshot_observe_ms_attaches_motion_trajectory_frames() {
    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc_obs".into(),
            "screenshot".into(),
            json!({"observe_ms": 400}),
        )]),
        MockReply::Content("已完整观察动态卡片变化。".into()),
    ])
    .await;

    let make_rgb = |box_x: Option<u32>| -> (u32, u32, Vec<u8>) {
        let (w, h) = (320u32, 240u32);
        let mut buf = vec![240u8; (w * h * 3) as usize];
        if let Some(x0) = box_x {
            for y in 60..160 {
                for x in x0..(x0 + 90).min(w) {
                    let idx = ((y * w + x) * 3) as usize;
                    buf[idx] = 20;
                    buf[idx + 1] = 40;
                    buf[idx + 2] = 200;
                }
            }
        }
        (w, h, buf)
    };
    let make_jpeg_url = |box_x: Option<u32>| -> String {
        let (w, h, raw) = make_rgb(box_x);
        let img = image::RgbImage::from_raw(w, h, raw).unwrap();
        let mut out = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80);
        enc.encode_image(&img).unwrap();
        format!(
            "data:image/jpeg;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, out)
        )
    };

    let empty_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Dynamic Stage".into(),
        bounds: "0,0,1280,720".into(),
        truncated: false,
        elements: vec![],
    };
    // Opening baseline (blank) -> flash card left -> flash card right -> final blank frame
    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Dynamic Stage")],
        uia_snapshots: VecDeque::from(vec![empty_snap]),
        capture_frames: VecDeque::from(vec![make_jpeg_url(None), make_jpeg_url(None)]),
        capture_rgb_frames: VecDeque::from(vec![
            make_rgb(None),
            make_rgb(Some(20)),
            make_rgb(Some(180)),
            make_rgb(None),
        ]),
        ..Default::default()
    });
    let engine = make_engine(backend, url, false);
    let out = engine.run("观察舞台上闪现的卡片并总结").await;
    assert_eq!(out.route, "delegate->agent");
    assert!(out.reply.contains("观察"));

    let reqs = rec.lock().unwrap();
    let last_msgs = reqs.last().unwrap().body["messages"].as_array().unwrap();
    let tool_receipt = last_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let rval: Value = serde_json::from_str(tool_receipt).unwrap();
    assert_eq!(rval["observed_ms"], json!(400));
    assert!(
        rval["motion_changes"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 motion change recorded, receipt={}",
        tool_receipt
    );

    let img_user_msg = last_msgs
        .iter()
        .rev()
        .find(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|p| p["type"] == "image_url"))
        })
        .expect("expected multimodal screenshot message");
    let parts = img_user_msg["content"].as_array().unwrap();
    let img_count = parts.iter().filter(|p| p["type"] == "image_url").count();
    let text_joined: String = parts
        .iter()
        .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        img_count >= 2,
        "expected >= 1 [MOTION FRAME] + 1 [LIVE SCREENSHOT], got {} images; text={}",
        img_count,
        text_joined
    );
    assert!(
        text_joined.contains("[MOTION FRAME 1/"),
        "expected [MOTION FRAME caption, got: {}",
        text_joined
    );
    assert!(
        text_joined.contains("[LIVE SCREENSHOT #"),
        "expected final [LIVE SCREENSHOT caption, got: {}",
        text_joined
    );
}

#[tokio::test]
async fn e2e_fast_dsl_streams_actions_and_escalates_cleanly() {
    let make_rgb = |val: u8| -> (u32, u32, Vec<u8>) { (320, 240, vec![val; 320 * 240 * 3]) };
    let empty_snap = || UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Canvas Arena".into(),
        bounds: "0,0,1280,800".into(),
        truncated: false,
        elements: vec![],
    };

    // 1) Pure-visual canvas task completes directly on `fast_dsl` with zero `tools` schema
    let (url1, rec1) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::Content("click 500 720\ndrag 300 400 180 200\n".into()),
        MockReply::Content("done \"已完成画布拖拽。\"".into()),
    ])
    .await;
    let backend1 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Arena")],
        uia_snapshots: VecDeque::from(vec![empty_snap(), empty_snap()]),
        capture_rgb_frames: VecDeque::from(vec![make_rgb(240), make_rgb(200), make_rgb(160)]),
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg1 = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg1.kvmem_url = url1;
    cfg1.kvcache_enabled = true;
    cfg1.compact_enabled = false;
    cfg1.shell_actions = false;
    cfg1.folder_actions = false;
    cfg1.fast_dsl_mode = FastDslMode::Auto;
    let engine1 = DesktopEngine::new(backend1.clone(), cfg1);
    let out1 = engine1.run("把太阳拖到左上角").await;
    assert_eq!(out1.route, "fast_dsl");
    assert!(out1.reply.contains("画布拖拽"), "reply={}", out1.reply);
    let actions1 = backend1.st.lock().unwrap().actions.clone();
    assert!(
        actions1.iter().any(|a| a == "click_rel:100:500,720"),
        "expected DSL click, got {actions1:?}"
    );
    assert!(
        actions1.iter().any(|a| a == "drag_rel:100:300,400->180,200"),
        "expected DSL drag, got {actions1:?}"
    );
    {
        let reqs1 = rec1.lock().unwrap();
        let dsl_req = reqs1
            .iter()
            .find(|r| r.body["prompt_cache_key"] == "dive-dsl")
            .expect("expected request on dive-dsl lane");
        assert!(
            dsl_req.body.get("tools").is_none(),
            "fast_dsl request must omit JSON tools schema"
        );
    }

    // 2) Explicit `escalate` hands off seamlessly to structured `AgentSession` in same turn
    let (url2, _rec2) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::Content("click 500 500\nescalate \"need structured inspector\"\n".into()),
        MockReply::ToolCalls(vec![("tc1".into(), "list_windows".into(), json!({}))]),
        MockReply::Content("已由完整代理接手完成。".into()),
    ])
    .await;
    let backend2 = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Canvas Arena")],
        uia_snapshots: VecDeque::from(vec![empty_snap(), empty_snap()]),
        capture_rgb_frames: VecDeque::from(vec![make_rgb(240), make_rgb(190)]),
        mutate_on_action: true,
        ..Default::default()
    });
    let mut cfg2 = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg2.kvmem_url = url2;
    cfg2.kvcache_enabled = true;
    cfg2.compact_enabled = false;
    cfg2.shell_actions = false;
    cfg2.folder_actions = false;
    cfg2.fast_dsl_mode = FastDslMode::Auto;
    let engine2 = DesktopEngine::new(backend2, cfg2);
    let out2 = engine2.run("检查窗口并继续完成任务").await;
    assert_eq!(out2.route, "fast_dsl->agent");
    assert!(out2.reply.contains("接手完成"), "reply={}", out2.reply);
}

#[tokio::test]
async fn e2e_system_audio_passive_transcript_and_listen_tool() {
    use kv_core::types::{SystemAudioListenResult, SystemAudioProvider, SystemAudioTranscript};

    struct MockSysAudio {
        segments: std::sync::Mutex<Vec<SystemAudioTranscript>>,
        listen_calls: std::sync::Mutex<Vec<(u64, u64)>>,
    }

    #[async_trait]
    impl SystemAudioProvider for MockSysAudio {
        fn is_active(&self) -> bool {
            true
        }
        fn backend_name(&self) -> &str {
            "mock-loopback+sensevoice"
        }
        fn poll_transcripts_since(&self, last_seq: u64) -> Vec<SystemAudioTranscript> {
            self.segments
                .lock()
                .unwrap()
                .iter()
                .filter(|s| s.seq > last_seq)
                .cloned()
                .collect()
        }
        async fn listen(
            &self,
            duration_ms: u64,
            recall_secs: u64,
            _include_wav: bool,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> anyhow::Result<SystemAudioListenResult> {
            self.listen_calls
                .lock()
                .unwrap()
                .push((duration_ms, recall_secs));
            let mut g = self.segments.lock().unwrap();
            if g.len() < 2 {
                g.push(SystemAudioTranscript {
                    seq: 2,
                    age_ms: 400,
                    duration_ms: 1400,
                    text: "请把第三季度预算改成十五万".into(),
                });
            }
            Ok(SystemAudioListenResult {
                active: true,
                backend: "mock-loopback+sensevoice".into(),
                is_playing: false,
                listened_ms: duration_ms.min(50),
                peak_rms: 0.18,
                segments: g.clone(),
                wav_base64: None,
            })
        }
    }

    let sa = Arc::new(MockSysAudio {
        segments: std::sync::Mutex::new(vec![SystemAudioTranscript {
            seq: 1,
            age_ms: 1200,
            duration_ms: 1100,
            text: "欢迎进入会前改周报".into(),
        }]),
        listen_calls: std::sync::Mutex::new(Vec::new()),
    });

    let (url, rec) = spawn_mock_kvmem(vec![
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc_listen".into(),
            "listen_system_audio".into(),
            json!({"duration_ms": 2000, "recall_secs": 15}),
        )]),
        MockReply::Content("已听到系统语音要求将第三季度预算改为 15 万。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Weekly Report Sheet")],
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = true;
    cfg.compact_enabled = false;
    cfg.system_audio_enabled = true;
    let engine = DesktopEngine::new(backend, cfg).with_system_audio(sa.clone());
    let out = engine.run("听一下网页语音指令并总结").await;
    assert_eq!(out.route, "delegate->agent");
    assert!(out.reply.contains("15 万"), "reply={}", out.reply);
    assert_eq!(*sa.listen_calls.lock().unwrap(), vec![(2000, 15)]);

    let reqs = rec.lock().unwrap();
    let agent_req = reqs
        .iter()
        .find(|r| {
            r.body["tools"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|t| t["function"]["name"] == "listen_system_audio"))
        })
        .expect("listen_system_audio must be exposed in tools schema when system_audio enabled");
    let msgs_str = serde_json::to_string(&agent_req.body["messages"]).unwrap();
    assert!(
        msgs_str.contains("[SYSTEM AUDIO (speaker loopback)]")
            && msgs_str.contains("欢迎进入会前改周报"),
        "expected passive initial system audio transcript on turn 1, got: {}",
        msgs_str
    );
    let last_msgs_str = serde_json::to_string(&reqs.last().unwrap().body["messages"]).unwrap();
    assert!(
        last_msgs_str.contains("请把第三季度预算改成十五万"),
        "expected listen_system_audio transcript in tool receipt"
    );
}

#[tokio::test]
async fn e2e_recall_screen_and_highlight_screen_zero_click() {
    use kv_core::types::HaloStyle;

    let (url, rec) = spawn_mock_kvmem(vec![
        // Turn 1: capture screenshot of Dashboard window (recorded into screen_memory)
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![(
            "tc_shot".into(),
            "screenshot".into(),
            json!({}),
        )]),
        MockReply::Content("已查看监控面板。".into()),
        // Turn 2 (after switching to Notes): recall_screen + zero-click highlight_screen
        MockReply::Content(r#"{"multi":true,"op":"delegate"}"#.into()),
        MockReply::ToolCalls(vec![
            (
                "tc_recall".into(),
                "recall_screen".into(),
                json!({"minutes_ago": 10, "query": "Release Dashboard"}),
            ),
            (
                "tc_hl".into(),
                "highlight_screen".into(),
                json!({"x1": 700, "y1": 100, "x2": 900, "y2": 200, "label": "导出按钮"}),
            ),
        ]),
        MockReply::Content("已调出之前的监控面板截图并在屏幕上圈出导出按钮。".into()),
    ])
    .await;

    let backend = StatefulMockBackend::new(BackendState {
        windows: vec![browser_win("Release Dashboard v0.7")],
        ..Default::default()
    });
    let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
    cfg.kvmem_url = url;
    cfg.kvcache_enabled = true;
    cfg.compact_enabled = false;
    cfg.visual_enabled = true;
    let engine = DesktopEngine::new(backend.clone(), cfg);

    let out1 = engine.run("先看一眼当前页面").await;
    assert_eq!(out1.route, "delegate->agent");

    // Switch foreground window to a different app before Turn 2.
    {
        let mut st = backend.st.lock().unwrap();
        st.windows = vec![WindowInfo {
            id: "w_notes".into(),
            pid: 99,
            exe: "notes.exe".into(),
            name: "Notes".into(),
            title: "Meeting Notes".into(),
            active: true,
            bounds: Some("100,50,1100,1050".into()),
            ..Default::default()
        }];
    }

    let out2 = engine.run("帮我回忆一下刚才监控面板，顺便把右上角导出按钮圈出来别点").await;
    assert_eq!(out2.route, "delegate->agent");
    assert!(out2.reply.contains("导出按钮"), "reply={}", out2.reply);

    // Zero clicks/keys injected (only read-only screenshot captures), exact Annotate halo emitted at (900, 200)
    let st = backend.st.lock().unwrap();
    assert!(
        st.actions
            .iter()
            .all(|a| a.starts_with("cap_win:") || a.starts_with("uia:"))
            && st.screen_clicks.is_empty(),
        "highlight_screen must be strictly zero-click, got actions={:?}",
        st.actions
    );
    let hl = st
        .halos
        .iter()
        .find(|h| h.style == HaloStyle::Annotate)
        .expect("expected HaloStyle::Annotate emitted by highlight_screen");
    assert_eq!((hl.x, hl.y), (900, 200));
    assert_eq!(hl.width, Some(200));
    assert_eq!(hl.height, Some(100));
    assert_eq!(hl.label, "导出按钮");

    // Verify recall_screen returned the historical frame and marked it as RECALLED (not LIVE)
    let reqs = rec.lock().unwrap();
    let last_msgs_str = serde_json::to_string(&reqs.last().unwrap().body["messages"]).unwrap();
    assert!(
        last_msgs_str.contains("Release Dashboard v0.7")
            && last_msgs_str.contains("[RECALLED HISTORICAL SCREENSHOT"),
        "expected recalled historical screenshot caption in Turn 2 messages"
    );
}
