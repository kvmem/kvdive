pub mod asr_repair;
pub mod audit;
pub mod config;
pub mod folder;
pub mod grounding;
pub mod hud_hub;
pub mod mcp;
pub mod planner;
pub mod policy;
pub mod prefs;
pub mod routine;
pub mod runtime;
pub mod shell_guard;
pub mod types;

pub use kv_client;
pub use kv_client as kvmem;

// Convenience re-exports preserving flat module paths for downstream callers and tests.
pub use grounding::{overlay, resolve, surface};
pub use planner::{agent, fast, loop_engine, verify};
pub use runtime::{engine, intent};

#[cfg(test)]
mod integration_tests {
    use crate::engine::DesktopEngine;
    use crate::types::*;
    use anyhow::Result;
    use async_trait::async_trait;
    use regex::Regex;
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct MockBackend {
        title: Mutex<String>,
        pasted: Mutex<Vec<String>>,
    }

    impl MockBackend {
        fn new(title: &str) -> Self {
            Self {
                title: Mutex::new(title.to_string()),
                pasted: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl DesktopBackend for MockBackend {
        async fn list_windows(
            &self,
            _foreground_only: bool,
            with_frame: bool,
        ) -> Result<Vec<WindowInfo>> {
            let t = self.title.lock().unwrap().clone();
            let frame = if with_frame {
                let fill = if t.contains("Result") { 200u8 } else { 80u8 };
                Some(base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    vec![fill; crate::verify::GRID_LEN],
                ))
            } else {
                None
            };
            Ok(vec![WindowInfo {
                id: "100".into(),
                pid: 42,
                start: "999".into(),
                exe: "C:\\Program\\Browser.exe".into(),
                name: "Browser".into(),
                title: t,
                active: true,
                min: false,
                bounds: Some("0,0,1280,800".into()),
                frame,
                ..Default::default()
            }])
        }
        async fn window_action(&self, _target: &WindowInfo, _action: WindowAction) -> Result<bool> {
            Ok(true)
        }
        async fn send_keys(
            &self,
            _target: &WindowInfo,
            chords: &[(String, Vec<String>)],
        ) -> Result<bool> {
            if chords.iter().any(|(k, _)| k == "enter") {
                *self.title.lock().unwrap() = "DemoQuery - Site Result".into();
            }
            Ok(true)
        }
        async fn paste_text(&self, _target: &WindowInfo, text: &str) -> Result<bool> {
            self.pasted.lock().unwrap().push(text.to_string());
            Ok(true)
        }
        async fn scroll_window(&self, _target: &WindowInfo, _delta_lines: i32) -> Result<bool> {
            *self.title.lock().unwrap() = "Home - Scrolled Result".into();
            Ok(true)
        }
        async fn click_window_relative(&self, _: &WindowInfo, _: i32, _: i32) -> Result<bool> {
            Ok(true)
        }
        async fn read_uia(
            &self,
            target: &WindowInfo,
            _: usize,
            _: usize,
            _: bool,
        ) -> Result<UiaTreeSnapshot> {
            Ok(UiaTreeSnapshot {
                window_id: target.id.clone(),
                title: self.title.lock().unwrap().clone(),
                bounds: "0,0,1280,800".into(),
                truncated: false,
                elements: vec![UiaElement {
                    key: "1/2/3".into(),
                    kind: "Edit".into(),
                    name: "Search box".into(),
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
                    bounds: Some([100, 100, 500, 140]),
                }],
            })
        }
        async fn invoke_uia(&self, _: &WindowInfo, _: &str, _: bool) -> Result<bool> {
            Ok(true)
        }
        async fn set_value_uia(&self, _: &WindowInfo, _: &str, text: &str) -> Result<bool> {
            self.pasted.lock().unwrap().push(text.to_string());
            Ok(true)
        }
        async fn click_uia(&self, _: &WindowInfo, _: &str) -> Result<bool> {
            Ok(true)
        }
        async fn capture_window(&self, _: &WindowInfo, _: u32) -> Result<String> {
            Ok("data:image/png;base64,AA==".into())
        }
        async fn capture_screen(&self, _: u32) -> Result<ScreenCapture> {
            Ok(ScreenCapture {
                screen: Rect {
                    left: 0,
                    top: 0,
                    right: 1280,
                    bottom: 800,
                },
                protected: vec![],
                overlays: vec![],
                image_data_url: "data:image/png;base64,AA==".into(),
            })
        }
        async fn crop_screen(&self, _: i32, _: i32, _: u32) -> Result<CropCapture> {
            Ok(CropCapture {
                crop_bounds: [0, 0, 520, 520],
                image_data_url: "data:image/png;base64,AA==".into(),
            })
        }
        async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult> {
            Ok(OverlayClickResult {
                dispatched: true,
                blocked: None,
                x,
                y,
                changed: true,
                changed_cells: 40,
                max_delta: 90,
                window_gone: true,
            })
        }
        async fn list_apps(&self) -> Result<Vec<AppEntry>> {
            Ok(vec![])
        }
        async fn launch_app(&self, _: &str, _: Option<&str>) -> Result<Option<WindowInfo>> {
            Ok(None)
        }
        async fn apply_folder(&self, _: &str, _: &FolderOp) -> Result<String> {
            Ok("已完成。".into())
        }
    }

    async fn spawn_mock_kvmem(replies: Vec<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(replies)));
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let q = queue.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32768];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    if req.starts_with("GET /metrics") {
                        let body = r#"{"live":{"state":"idle","queued":0}}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    if req.starts_with("GET /health") || req.starts_with("GET /v1/kv/capabilities")
                    {
                        let resp = "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let next = q
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| r#"{"op":"cancel"}"#.into());
                    let is_stream = req.contains(r#""stream":true"#);
                    if is_stream {
                        let chunk = serde_json::json!({
                            "choices": [{"delta": {"content": next}}]
                        })
                        .to_string();
                        let sse = format!("data: {}\n\ndata: [DONE]\n\n", chunk);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let body = serde_json::json!({
                            "choices": [{"message": {"content": next}}],
                            "usage": {"prompt_tokens": 100, "completion_tokens": 10}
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
    async fn engine_executes_fast_to_compact_final_end_to_end() {
        let base = spawn_mock_kvmem(vec![
            r#"{"op":"controls","ref":"w0"}"#.into(),
            r#"{"fill":1,"text":"DemoQuery","submit":true,"final":true}"#.into(),
        ])
        .await;
        let backend = Arc::new(MockBackend::new("Portal Home"));
        let mut cfg = EngineConfig::from_env_and_prefs(HashMap::new(), true, true);
        cfg.kvmem_url = base;
        cfg.kvcache_enabled = false;
        cfg.fast_route_mode = crate::types::FastRouteMode::Full;
        cfg.fast_enabled = true;
        let engine = DesktopEngine::new(backend.clone(), cfg);
        let out = engine.run("在当前页面搜索 DemoQuery").await;
        assert_eq!(out.route, "controls");
        assert_eq!(out.compact_calls, 1);
        assert_eq!(out.compact_final_hits, 1);
        assert_eq!(backend.pasted.lock().unwrap().as_slice(), &["DemoQuery"]);
        assert!(out.reply.contains("DemoQuery - Site Result"));
    }

    #[test]
    fn no_hardcoded_app_or_site_names_in_runtime_sources() {
        let forbidden = Regex::new(
            r"(?i)\b(?:excel|winword|powerpnt|chrome|bilibili|arxiv|office\.mjs|playwright|youtube)\b",
        )
        .unwrap();
        let crates_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut stack: Vec<std::path::PathBuf> = std::fs::read_dir(crates_root)
            .unwrap()
            .flatten()
            .map(|e| e.path().join("src"))
            .filter(|p| p.is_dir())
            .collect();
        let mut checked_files = 0usize;
        while let Some(path) = stack.pop() {
            if path.is_dir() {
                for e in std::fs::read_dir(&path).unwrap().flatten() {
                    stack.push(e.path());
                }
                continue;
            }
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with('.'))
                .unwrap_or(false)
            {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            checked_files += 1;
            let text = std::fs::read_to_string(&path).unwrap();
            let prod_part = text.split("#[cfg(test)]").next().unwrap_or(&text);
            assert!(
                !forbidden.is_match(prod_part),
                "Forbidden hardcoded app/site name in {}",
                path.display()
            );
        }
        assert!(
            checked_files >= 20,
            "Expected recursive src scan, only checked {checked_files}"
        );
    }

    #[test]
    fn no_personal_paths_or_secrets_in_repository_sources() {
        let forbidden = Regex::new(
            r"(?i)(?:[A-Za-z]:\\+Users\\+[^\s\\]+|/Users/[^\s/]+|sk-[A-Za-z0-9]{16,}|ghp_[A-Za-z0-9]{20,}|gho_[A-Za-z0-9]{20,}|[0-9]{7,}@qq\.com)",
        )
        .unwrap();
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let scan_dirs = ["crates", "scripts", "docs", "benchmarks", "integrations"];
        let mut stack: Vec<std::path::PathBuf> = scan_dirs
            .iter()
            .map(|d| repo_root.join(d))
            .filter(|p| p.is_dir())
            .collect();
        for root_file in [
            "README.md",
            "SECURITY.md",
            "THIRD_PARTY_NOTICES.md",
            "KV-Dive.cmd",
        ] {
            let p = repo_root.join(root_file);
            if p.is_file() {
                stack.push(p);
            }
        }
        while let Some(path) = stack.pop() {
            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if matches!(
                    name,
                    "target" | "node_modules" | ".git" | "audio" | "runs" | "results"
                ) {
                    continue;
                }
                if let Ok(rd) = std::fs::read_dir(&path) {
                    for e in rd.flatten() {
                        stack.push(e.path());
                    }
                }
                continue;
            }
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with('.'))
                .unwrap_or(false)
            {
                continue;
            }
            if path.file_name().and_then(|n| n.to_str()) == Some("lib.rs")
                && path.ends_with("crates/kv-core/src/lib.rs")
            {
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if !matches!(
                ext,
                "rs" | "py" | "md" | "ps1" | "sh" | "mjs" | "cmd" | "toml" | "json"
            ) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                assert!(
                    !forbidden.is_match(&text),
                    "Forbidden personal path, email, or secret pattern in {}",
                    path.display()
                );
            }
        }
    }
}
