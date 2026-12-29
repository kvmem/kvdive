use anyhow::Result;
use async_trait::async_trait;
use kv_core::engine::DesktopEngine;
use kv_core::mcp::McpServer;
use kv_core::types::*;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Default)]
struct MockMcpState {
    windows: Vec<WindowInfo>,
    uia_snapshots: VecDeque<UiaTreeSnapshot>,
    spawn_modal_on_close: Option<WindowInfo>,
    actions: Vec<String>,
    halos: Vec<HaloTarget>,
    halo_cleared: usize,
    confirm_decision: Option<ConfirmDecision>,
    control_at_point_seq: VecDeque<Option<String>>,
    control_at_point_queries: Vec<(i32, i32)>,
    window_image_url: Option<String>,
    input_error: Option<String>,
}

struct MockMcpBackend {
    st: Mutex<MockMcpState>,
}

impl MockMcpBackend {
    fn new(st: MockMcpState) -> Arc<Self> {
        Arc::new(Self { st: Mutex::new(st) })
    }
}

#[async_trait]
impl DesktopBackend for MockMcpBackend {
    async fn list_windows(&self, foreground_only: bool, _: bool) -> Result<Vec<WindowInfo>> {
        let st = self.st.lock().unwrap();
        Ok(st
            .windows
            .iter()
            .filter(|w| !foreground_only || w.active)
            .cloned()
            .collect())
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
            WindowAction::Focus => {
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
        st.actions
            .push(format!("keys:{}:{}", target.id, chords.len()));
        if let Some(ref msg) = st.input_error {
            return Err(anyhow::anyhow!(msg.clone()));
        }
        Ok(true)
    }

    async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("paste:{}:{}", target.id, text));
        if let Some(ref msg) = st.input_error {
            return Err(anyhow::anyhow!(msg.clone()));
        }
        Ok(true)
    }

    async fn scroll_window(&self, target: &WindowInfo, delta: i32) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("scroll:{}:{}", target.id, delta));
        if let Some(ref msg) = st.input_error {
            return Err(anyhow::anyhow!(msg.clone()));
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
        st.actions
            .push(format!("click_rel:{}:{:?}:{},{}", target.id, button, x, y));
        if let Some(ref msg) = st.input_error {
            return Err(anyhow::anyhow!(msg.clone()));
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
        st.actions
            .push(format!("drag:{}:{},{}->{},{}", target.id, fx, fy, tx, ty));
        if let Some(ref msg) = st.input_error {
            return Err(anyhow::anyhow!(msg.clone()));
        }
        Ok(true)
    }

    async fn stroke_paths(&self, target: &WindowInfo, strokes: &[Vec<[i32; 2]>]) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions
            .push(format!("stroke_paths:{}:{}", target.id, strokes.len()));
        if let Some(ref msg) = st.input_error {
            return Err(anyhow::anyhow!(msg.clone()));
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

    async fn invoke_uia(&self, target: &WindowInfo, key: &str, sel: bool) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions
            .push(format!("invoke:{}:{}:sel={}", target.id, key, sel));
        Ok(true)
    }

    async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions
            .push(format!("setval:{}:{}:{}", target.id, key, text));
        Ok(true)
    }

    async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("click_uia:{}:{}", target.id, key));
        Ok(true)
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

    async fn capture_window(&self, _: &WindowInfo, _: u32) -> Result<String> {
        let custom = self.st.lock().unwrap().window_image_url.clone();
        Ok(custom.unwrap_or_else(|| "data:image/jpeg;base64,/9j/4AAQ".into()))
    }

    async fn capture_screen(&self, _: u32) -> Result<ScreenCapture> {
        Ok(ScreenCapture {
            screen: Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            protected: vec![],
            overlays: vec![],
            image_data_url: "data:image/jpeg;base64,/9j/4AAQ".into(),
        })
    }

    async fn crop_screen(&self, x: i32, y: i32, sz: u32) -> Result<CropCapture> {
        let h = (sz / 2) as i32;
        Ok(CropCapture {
            crop_bounds: [x - h, y - h, x + h, y + h],
            image_data_url: "data:image/jpeg;base64,/9j/4AAQ".into(),
        })
    }

    async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("click_screen:{},{}", x, y));
        Ok(OverlayClickResult {
            dispatched: true,
            blocked: None,
            x,
            y,
            changed: true,
            changed_cells: 12,
            max_delta: 60,
            window_gone: false,
        })
    }

    async fn list_apps(&self) -> Result<Vec<AppEntry>> {
        Ok(vec![])
    }

    async fn launch_app(&self, query: &str, _: Option<&str>) -> Result<Option<WindowInfo>> {
        let mut st = self.st.lock().unwrap();
        st.actions.push(format!("launch:{}", query));
        Ok(Some(WindowInfo {
            id: "900".into(),
            pid: 9000,
            name: query.into(),
            title: format!("{} - Window", query),
            active: true,
            bounds: Some("0,0,1200,800".into()),
            ..Default::default()
        }))
    }

    async fn apply_folder(&self, _: &str, _: &FolderOp) -> Result<String> {
        Ok("ok".into())
    }

    fn emit_halo(&self, halo: &HaloTarget) {
        self.st.lock().unwrap().halos.push(halo.clone());
    }

    fn clear_halo(&self) {
        self.st.lock().unwrap().halo_cleared += 1;
    }

    async fn request_confirmation(&self, _: &ConfirmRequest) -> ConfirmDecision {
        self.st
            .lock()
            .unwrap()
            .confirm_decision
            .unwrap_or(ConfirmDecision::Cancelled)
    }
}

fn sample_window(id: &str, pid: u32, title: &str, active: bool) -> WindowInfo {
    WindowInfo {
        id: id.into(),
        pid,
        name: "DemoApp".into(),
        title: title.into(),
        active,
        bounds: Some("0,0,1920,1080".into()),
        ..Default::default()
    }
}

fn make_server(backend: Arc<MockMcpBackend>, kvmem_url: String, confirm: bool) -> McpServer {
    let cfg = EngineConfig {
        model: "qwen-test".into(),
        kvmem_url,
        allow_apps: true,
        allow_system_input: true,
        fast_enabled: true,
        fast_route_mode: FastRouteMode::Full,
        compact_enabled: true,
        verify_enabled: false,
        confirm_destructive: confirm,
        ..Default::default()
    };
    let b: Arc<dyn DesktopBackend> = backend;
    let engine = Arc::new(DesktopEngine::new(b.clone(), cfg.clone()));
    McpServer::new(engine, b, cfg)
}

fn parse_tool_payload(rpc_resp: &Value) -> (Value, bool) {
    let is_err = rpc_resp["result"]["isError"].as_bool().unwrap_or(false);
    let txt = rpc_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("{}");
    (serde_json::from_str(txt).unwrap_or(Value::Null), is_err)
}

async fn spawn_mock_llm(replies: Vec<&'static str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let q = Arc::new(Mutex::new(VecDeque::from(replies)));
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let q = q.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut hdr_end = None;
                let mut cl = 0usize;
                loop {
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if hdr_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            hdr_end = Some(pos + 4);
                            for line in String::from_utf8_lossy(&raw[..pos]).lines() {
                                if let Some(rest) =
                                    line.to_lowercase().strip_prefix("content-length:")
                                {
                                    cl = rest.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                    if let Some(he) = hdr_end {
                        if raw.len() >= he + cl {
                            break;
                        }
                    }
                }
                let head = String::from_utf8_lossy(&raw);
                if head.starts_with("GET /v1/kv/capabilities") || head.starts_with("GET /health") {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                        )
                        .await;
                    return;
                }
                let body_bytes = hdr_end.map(|he| &raw[he..]).unwrap_or(&[]);
                let parsed: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                let is_stream = parsed["stream"].as_bool().unwrap_or(false);
                // Warmup seed requests are non-streaming; route them cleanly without consuming
                // turn-level mock replies regardless of tokio::join! concurrency order.
                let text = if !is_stream {
                    r#"{"ok":true}"#
                } else {
                    q.lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or(r#"{"op":"cancel"}"#)
                };
                if is_stream {
                    let ev = format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({
                            "choices":[{"delta":{"content":text}}],
                            "usage":{"prompt_tokens":100,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":95}}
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
                        "choices":[{"message":{"content":text}}],
                        "usage":{"prompt_tokens":100,"completion_tokens":10}
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });
    format!("http://{}", addr)
}

#[tokio::test]
async fn mcp_handshake_tools_list_and_protocol_errors() {
    let backend = MockMcpBackend::new(MockMcpState {
        windows: vec![sample_window("100", 10, "Editor", true)],
        ..Default::default()
    });
    let srv = make_server(backend, "http://127.0.0.1:1".into(), false);

    // 1. initialize (2025-03-26 negotiation)
    let init = srv
        .handle_rpc_line(
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-03-26", "clientInfo": {"name": "test"}}
            })
            .to_string(),
        )
        .await
        .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "kv-dive");

    // 2. notification emits NO response
    assert!(srv
        .handle_rpc_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await
        .is_none());

    // 3. ping
    let ping = srv
        .handle_rpc_line(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#)
        .await
        .unwrap();
    assert_eq!(ping["id"], 2);
    assert!(ping["result"].is_object());

    // 4. tools/list exposes all 18 fast/full desktop tools
    let list = srv
        .handle_rpc_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#)
        .await
        .unwrap();
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(names.len(), 18);
    for required in [
        "desktop_do",
        "list_windows",
        "inspect_window",
        "act_control",
        "screenshot",
        "click_point",
        "drag_point",
        "send_keys",
        "paste_text",
        "scroll",
        "window_action",
        "launch_app",
        "overlay_annotate",
        "session_status",
        "session_stop",
        "session_resume",
    ] {
        assert!(names.contains(&required), "missing MCP tool {}", required);
    }

    // 5. Parse error & unknown method
    let parse_err = srv.handle_rpc_line("{not valid json").await.unwrap();
    assert_eq!(parse_err["error"]["code"], -32700);
    let unknown_method = srv
        .handle_rpc_line(r#"{"jsonrpc":"2.0","id":4,"method":"no/such"}"#)
        .await
        .unwrap();
    assert_eq!(unknown_method["error"]["code"], -32601);
}

#[tokio::test]
async fn mcp_structured_accessibility_screenshot_and_overlay_primitives() {
    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Toolbar".into(),
        bounds: "0,0,1920,1080".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "0/1".into(),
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
                bounds: Some([400, 260, 412, 272]),
            },
            UiaElement {
                key: "0/2".into(),
                kind: "Text".into(),
                name: "last: S12B04".into(),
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
                bounds: Some([100, 80, 220, 96]),
            },
        ],
    };
    let backend = MockMcpBackend::new(MockMcpState {
        windows: vec![sample_window("100", 10, "Toolbar", true)],
        uia_snapshots: VecDeque::from(vec![snap.clone(), snap]),
        ..Default::default()
    });
    let srv = make_server(backend.clone(), "http://127.0.0.1:1".into(), false);

    // list_windows
    let lw = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"list_windows","arguments":{}}}).to_string(),
        )
        .await
        .unwrap();
    let (lw_json, err) = parse_tool_payload(&lw);
    assert!(!err);
    assert_eq!(lw_json["count"], 1);

    // inspect_window
    let iw = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"inspect_window","arguments":{"window_id":"100"}}}).to_string(),
        )
        .await
        .unwrap();
    let (iw_json, err) = parse_tool_payload(&iw);
    assert!(!err);
    assert!(iw_json["controls"].as_str().unwrap().contains("S12B04"));
    assert_eq!(iw_json["texts"][0], "last: S12B04");

    // act_control
    let ac = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"act_control","arguments":{"key":"[0/1]","action":"invoke"}}}).to_string(),
        )
        .await
        .unwrap();
    let (ac_json, err) = parse_tool_payload(&ac);
    assert!(!err && ac_json["ok"] == true);
    assert!(backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .any(|a| a == "invoke:100:0/1:sel=false"));

    // screenshot (window + region crop returns native MCP image block)
    let sc = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"screenshot","arguments":{"region":[500,400,300]}}}).to_string(),
        )
        .await
        .unwrap();
    assert_eq!(sc["result"]["content"][1]["type"], "image");
    assert_eq!(sc["result"]["content"][1]["mimeType"], "image/jpeg");
    assert_eq!(sc["result"]["content"][1]["data"], "/9j/4AAQ");

    // overlay_annotate + clear
    let _ = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"overlay_annotate","arguments":{"x":300,"y":200,"label":"Target"}}}).to_string(),
        )
        .await
        .unwrap();
    let _ = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"overlay_annotate","arguments":{"clear":true}}}).to_string(),
        )
        .await
        .unwrap();
    assert_eq!(backend.st.lock().unwrap().halos.len(), 1);
    assert_eq!(backend.st.lock().unwrap().halo_cleared, 1);
}

#[tokio::test]
async fn mcp_session_stop_pauses_mutations_releases_inputs_and_resume_restores() {
    let backend = MockMcpBackend::new(MockMcpState {
        windows: vec![sample_window("100", 10, "App", true)],
        ..Default::default()
    });
    let release_hits = Arc::new(AtomicUsize::new(0));
    let clear_hits = Arc::new(AtomicUsize::new(0));
    let r_c = release_hits.clone();
    let c_c = clear_hits.clone();
    let srv = make_server(backend.clone(), "http://127.0.0.1:1".into(), false).with_input_hooks(
        Arc::new(move || {
            r_c.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(move || {
            c_c.fetch_add(1, Ordering::SeqCst);
        }),
    );

    // Stop pauses session and invokes OS release hook immediately
    let stop = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"session_stop","arguments":{"reason":"user_esc"}}}).to_string(),
        )
        .await
        .unwrap();
    let (stop_json, err) = parse_tool_payload(&stop);
    assert!(!err && stop_json["paused"] == true);
    assert_eq!(release_hits.load(Ordering::SeqCst), 1);

    // Mutating tool MUST be blocked while paused
    let blocked = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"click_point","arguments":{"x":500,"y":500}}}).to_string(),
        )
        .await
        .unwrap();
    let (blk_json, err) = parse_tool_payload(&blocked);
    assert!(err && blk_json["paused"] == true);
    assert!(backend.st.lock().unwrap().actions.is_empty());

    // Read-only session_status still succeeds while paused
    let st = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":22,"method":"tools/call","params":{"name":"session_status","arguments":{}}}).to_string(),
        )
        .await
        .unwrap();
    let (st_json, err) = parse_tool_payload(&st);
    assert!(!err && st_json["state"] == "paused");

    // Resume unblocks mutations
    let res = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":23,"method":"tools/call","params":{"name":"session_resume","arguments":{}}}).to_string(),
        )
        .await
        .unwrap();
    let (res_json, err) = parse_tool_payload(&res);
    assert!(!err && res_json["paused"] == false);
    assert!(clear_hits.load(Ordering::SeqCst) >= 1);

    let ok_click = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":24,"method":"tools/call","params":{"name":"click_point","arguments":{"x":500,"y":500,"coord_mode":"screen"}}}).to_string(),
        )
        .await
        .unwrap();
    let (clk_json, err) = parse_tool_payload(&ok_click);
    assert!(!err && clk_json["ok"] == true);
    assert!(backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .any(|a| a == "click_screen:500,500"));
}

#[tokio::test]
async fn mcp_window_close_surfaces_unsaved_modal_and_desktop_do_runs_fast_lane() {
    let url = spawn_mock_llm(vec![
        // desktop_do turn: fast -> controls -> single invoke
        r#"{"op":"controls","ref":"w0"}"#,
        r#"{"note":"click Run","invoke":1,"final":true}"#,
    ])
    .await;

    let mut modal = sample_window("201", 77, "", true);
    modal.name = "Editor".into();
    let editor_snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Editor".into(),
        bounds: "0,0,1920,1080".into(),
        truncated: false,
        elements: vec![UiaElement {
            key: "btn_run".into(),
            kind: "Button".into(),
            name: "Run".into(),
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
            bounds: Some([100, 100, 180, 130]),
        }],
    };
    let modal_snap = UiaTreeSnapshot {
        window_id: "201".into(),
        title: String::new(),
        bounds: "300,300,700,450".into(),
        truncated: false,
        elements: vec![UiaElement {
            key: "0/1".into(),
            kind: "Button".into(),
            name: "Close without Saving".into(),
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
            bounds: Some([340, 400, 500, 435]),
        }],
    };
    let mut after_run_snap = editor_snap.clone();
    after_run_snap.elements[0].focused = true;

    let backend = MockMcpBackend::new(MockMcpState {
        windows: vec![sample_window("100", 77, "*Draft - Editor", true)],
        spawn_modal_on_close: Some(modal),
        uia_snapshots: VecDeque::from(vec![editor_snap, after_run_snap, modal_snap]),
        ..Default::default()
    });
    let srv = make_server(backend.clone(), url, false);

    // 1. desktop_do executes autonomously on controls fast-lane
    let dd = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":30,"method":"tools/call","params":{"name":"desktop_do","arguments":{"task":"Click Run"}}}).to_string(),
        )
        .await
        .unwrap();
    let (dd_json, err) = parse_tool_payload(&dd);
    assert!(!err && dd_json["ok"] == true);
    assert_eq!(dd_json["route"], "controls");
    assert!(backend
        .st
        .lock()
        .unwrap()
        .actions
        .iter()
        .any(|a| a.contains("btn_run")));

    // 2. window_action(close) on unsaved editor surfaces modal_window_id + dialog_controls
    let wc = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":31,"method":"tools/call","params":{"name":"window_action","arguments":{"action":"close","window_id":"100"}}}).to_string(),
        )
        .await
        .unwrap();
    let (wc_json, err) = parse_tool_payload(&wc);
    assert!(!err);
    assert_eq!(wc_json["still_open"], true);
    assert_eq!(wc_json["closed"], false);
    assert_eq!(wc_json["modal_window_id"], "201");
    assert!(wc_json["dialog_controls"]
        .to_string()
        .contains("Close without Saving"));
}

#[tokio::test]
async fn mcp_click_point_reports_clicked_control_for_window_and_screen_modes() {
    let backend = MockMcpBackend::new(MockMcpState {
        windows: vec![sample_window("100", 10, "Painter", true)],
        control_at_point_seq: VecDeque::from(vec![
            Some("Button \"Brush\" [selected]".into()),
            Some("CheckBox \"Grid\" [on]".into()),
            None,
        ]),
        ..Default::default()
    });
    let srv = make_server(backend.clone(), "http://127.0.0.1:1".into(), false);

    // 1. Window mode maps normalized 0..1000 via window bounds (0,0,1920,1080) -> (960, 270)
    let w_resp = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":40,"method":"tools/call","params":{"name":"click_point","arguments":{"window_id":"100","x":500,"y":250}}}).to_string(),
        )
        .await
        .unwrap();
    let (w_json, err) = parse_tool_payload(&w_resp);
    assert!(!err && w_json["ok"] == true);
    assert_eq!(w_json["clicked_control"], "Button \"Brush\" [selected]");

    // 2. Screen mode queries hit-tested control directly at screen (x, y)
    let s_resp = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":41,"method":"tools/call","params":{"name":"click_point","arguments":{"coord_mode":"screen","x":420,"y":180}}}).to_string(),
        )
        .await
        .unwrap();
    let (s_json, err) = parse_tool_payload(&s_resp);
    assert!(!err && s_json["ok"] == true);
    assert_eq!(s_json["clicked_control"], "CheckBox \"Grid\" [on]");

    // 3. When control_at_point returns None (non-Windows / canvas), omit clicked_control cleanly
    let none_resp = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"click_point","arguments":{"window_id":"100","x":500,"y":500}}}).to_string(),
        )
        .await
        .unwrap();
    let (none_json, err) = parse_tool_payload(&none_resp);
    assert!(!err && none_json["ok"] == true);
    assert!(none_json.get("clicked_control").is_none());

    assert_eq!(
        backend.st.lock().unwrap().control_at_point_queries,
        vec![(960, 270), (420, 180), (960, 540)]
    );
}

#[tokio::test]
async fn mcp_screenshot_save_path_exports_clean_image_and_blocks_traversal() {
    use base64::Engine as _;
    use std::io::Cursor;

    let mut img = image::RgbaImage::new(4, 3);
    for p in img.pixels_mut() {
        *p = image::Rgba([240, 190, 60, 255]);
    }
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();
    let data_url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png_bytes)
    );

    let backend = MockMcpBackend::new(MockMcpState {
        windows: vec![sample_window("100", 10, "Canvas", true)],
        window_image_url: Some(data_url),
        ..Default::default()
    });
    let srv = make_server(backend, "http://127.0.0.1:1".into(), false);

    let dir = std::env::temp_dir().join(format!("kv-mcp-shot-{}", uuid::Uuid::new_v4()));
    let out_file = dir.join("clean_capture.png");

    // 1. Valid save_path writes raw ruler-free PNG and returns dimensions
    let resp = srv
        .handle_rpc_line(
            &json!({
                "jsonrpc":"2.0","id":50,"method":"tools/call",
                "params":{"name":"screenshot","arguments":{
                    "window_id":"100",
                    "annotate_ruler":true,
                    "save_path": out_file.to_string_lossy()
                }}
            })
            .to_string(),
        )
        .await
        .unwrap();
    let (meta, err) = parse_tool_payload(&resp);
    assert!(!err && meta["ok"] == true, "meta={}", meta);
    assert_eq!(meta["image_width"], 4);
    assert_eq!(meta["image_height"], 3);
    assert!(out_file.is_file(), "expected saved PNG at {:?}", out_file);
    let saved = image::open(&out_file).unwrap();
    assert_eq!((saved.width(), saved.height()), (4, 3));

    // 2. Parent-directory traversal must be rejected
    let bad_resp = srv
        .handle_rpc_line(
            &json!({
                "jsonrpc":"2.0","id":51,"method":"tools/call",
                "params":{"name":"screenshot","arguments":{
                    "window_id":"100",
                    "save_path": "../escape.png"
                }}
            })
            .to_string(),
        )
        .await
        .unwrap();
    let (bad_meta, bad_err) = parse_tool_payload(&bad_resp);
    assert!(bad_err && bad_meta["ok"] == false);

    // 3. Non-image extensions must be rejected
    let ext_resp = srv
        .handle_rpc_line(
            &json!({
                "jsonrpc":"2.0","id":52,"method":"tools/call",
                "params":{"name":"screenshot","arguments":{
                    "window_id":"100",
                    "save_path": dir.join("evil.sh").to_string_lossy()
                }}
            })
            .to_string(),
        )
        .await
        .unwrap();
    let (ext_meta, ext_err) = parse_tool_payload(&ext_resp);
    assert!(ext_err && ext_meta["ok"] == false);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mcp_input_tools_propagate_backend_errors_and_report_accurate_strokes_drawn() {
    let backend = MockMcpBackend::new(MockMcpState {
        windows: vec![sample_window("100", 10, "Painter", true)],
        input_error: Some(
            "blocked by protected HUD/overlay area 'KV-Dive HUD' at norm [850, 40] (screen 1632, 43)"
                .into(),
        ),
        ..Default::default()
    });
    let srv = make_server(backend.clone(), "http://127.0.0.1:1".into(), false);

    for (id, tool, args) in [
        (
            60,
            "click_point",
            json!({"window_id": "100", "x": 850, "y": 40}),
        ),
        (
            61,
            "drag_point",
            json!({"window_id": "100", "from_x": 850, "from_y": 40, "to_x": 500, "to_y": 500}),
        ),
        (
            62,
            "send_keys",
            json!({"window_id": "100", "text": "hello"}),
        ),
        (
            63,
            "scroll",
            json!({"window_id": "100", "direction": "down", "lines": 3}),
        ),
        (
            64,
            "draw_path",
            json!({"window_id": "100", "strokes": [
                {"points": [[850, 40], [880, 60]]},
                {"points": [[400, 400], [500, 500]]}
            ]}),
        ),
    ] {
        let resp = srv
            .handle_rpc_line(
                &json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":args}}).to_string(),
            )
            .await
            .unwrap();
        let (val, is_err) = parse_tool_payload(&resp);
        assert!(is_err, "{tool} must set isError=true on backend Err");
        assert_eq!(val["ok"], json!(false), "{tool} val={val}");
        assert!(
            val["error"]
                .as_str()
                .unwrap_or("")
                .contains("protected HUD/overlay"),
            "{tool} must propagate backend error, got val={val}"
        );
        if tool == "draw_path" {
            assert_eq!(val["strokes"], json!(0));
            assert_eq!(val["strokes_drawn"], json!(0));
            assert_eq!(val["strokes_requested"], json!(2));
        }
        if tool == "send_keys" {
            assert_eq!(val["dispatched"], json!(0));
        }
    }

    // Mid-batch interruption reports exact completed stroke count
    backend.st.lock().unwrap().input_error =
        Some("interrupted by user takeover/stop after 2/3 strokes".into());
    let partial_resp = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":65,"method":"tools/call","params":{"name":"draw_path","arguments":{
                "window_id":"100",
                "strokes":[
                    {"points":[[200,200],[300,200]]},
                    {"points":[[200,260],[300,260]]},
                    {"points":[[200,320],[300,320]]}
                ]
            }}})
            .to_string(),
        )
        .await
        .unwrap();
    let (partial_val, is_err) = parse_tool_payload(&partial_resp);
    assert!(is_err && partial_val["ok"] == json!(false));
    assert_eq!(partial_val["strokes"], json!(2));
    assert_eq!(partial_val["strokes_drawn"], json!(2));
    assert_eq!(partial_val["strokes_requested"], json!(3));
}

#[tokio::test]
async fn mcp_act_control_fill_validates_targets_fail_closed() {
    let url = spawn_mock_llm(vec![]).await;
    let snap = UiaTreeSnapshot {
        window_id: "100".into(),
        title: "Docs".into(),
        bounds: "0,0,1200,800".into(),
        truncated: false,
        elements: vec![
            UiaElement {
                key: "ro_doc".into(),
                kind: "Document".into(),
                name: "ReadOnly Page".into(),
                enabled: true,
                invoke_pattern: true,
                bounds: Some([0, 80, 1200, 760]),
                ..Default::default()
            },
            UiaElement {
                key: "btn_del".into(),
                kind: "Button".into(),
                name: "Delete all".into(),
                enabled: true,
                invoke_pattern: true,
                bounds: Some([100, 100, 200, 140]),
                ..Default::default()
            },
            UiaElement {
                key: "ed_ok".into(),
                kind: "Edit".into(),
                name: "Query".into(),
                enabled: true,
                value_writable: true,
                bounds: Some([100, 160, 400, 200]),
                ..Default::default()
            },
        ],
    };
    let backend = MockMcpBackend::new(MockMcpState {
        windows: vec![sample_window("100", 12, "Docs", true)],
        uia_snapshots: VecDeque::from(vec![snap]),
        ..Default::default()
    });
    let srv = make_server(backend.clone(), url, false);

    // 1. Read-only Document rejected without mutating
    let r_doc = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":70,"method":"tools/call","params":{"name":"act_control","arguments":{"window_id":"100","key":"ro_doc","action":"fill","text":"hi"}}})
                .to_string(),
        )
        .await
        .unwrap();
    let (v_doc, err_doc) = parse_tool_payload(&r_doc);
    assert!(err_doc && v_doc["ok"] == json!(false));
    assert!(v_doc["error"]
        .as_str()
        .unwrap_or("")
        .contains("read-only Document"));

    // 2. Destructive Button rejected without mutating
    let r_btn = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":71,"method":"tools/call","params":{"name":"act_control","arguments":{"window_id":"100","key":"btn_del","action":"fill","text":"hi"}}})
                .to_string(),
        )
        .await
        .unwrap();
    let (v_btn, err_btn) = parse_tool_payload(&r_btn);
    assert!(err_btn && v_btn["ok"] == json!(false));

    // 3. Missing key fails closed
    let r_miss = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":72,"method":"tools/call","params":{"name":"act_control","arguments":{"window_id":"100","key":"no_such_key","action":"fill","text":"hi"}}})
                .to_string(),
        )
        .await
        .unwrap();
    let (v_miss, err_miss) = parse_tool_payload(&r_miss);
    assert!(err_miss && v_miss["ok"] == json!(false));
    assert!(
        backend.st.lock().unwrap().actions.is_empty(),
        "rejected MCP fill calls must perform zero backend mutations"
    );

    // 4. Legitimate writable Edit succeeds
    let r_ok = srv
        .handle_rpc_line(
            &json!({"jsonrpc":"2.0","id":73,"method":"tools/call","params":{"name":"act_control","arguments":{"window_id":"100","key":"ed_ok","action":"fill","text":"hello"}}})
                .to_string(),
        )
        .await
        .unwrap();
    let (v_ok, err_ok) = parse_tool_payload(&r_ok);
    assert!(!err_ok && v_ok["ok"] == json!(true));
}
