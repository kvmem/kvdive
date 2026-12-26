use anyhow::Result;
use kv_audio::asr::{find_sensevoice_assets, has_qwen_asr_assets};
use kv_audio::capture::list_inputs;
use kv_audio::vad::{find_sherpa_lib, SherpaLib};
use kv_audio::{VoiceEvent, VoicePipeline};
use kv_client::KvMemClient;
use kv_core::hud_hub::{HudSettingsPatch, HudSettingsState};
use kv_core::mcp::McpServer;
use kv_core::prefs::{
    default_settings_write_path, load_preferences, save_preferences_patch, Preferences,
    PreferencesPatch,
};
use kv_core::runtime::engine::{DesktopEngine, PreviewAction};
use kv_core::runtime::intent::{
    is_backchannel_text, is_fast_cancel_text, is_steer_prefix_text, TurnMode, TurnTracker,
};
use kv_core::types::{
    AppEntry, ConfirmDecision, ConfirmRequest, CropCapture, DesktopBackend, EngineConfig, FolderOp,
    HaloTarget, HudEvent, MouseButton, OverlayClickResult, ScreenCapture, ShellCommandResult,
    UiaTreeSnapshot, WindowAction, WindowInfo, WorkerHudStatus,
};
#[cfg(target_os = "linux")]
use kv_linux::{HudHandle, HudSignal, LinuxDesktopBackend as PlatformBackend};
#[cfg(not(target_os = "linux"))]
use kv_win::{HudHandle, HudSignal, WinDesktopBackend as PlatformBackend};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[derive(Default)]
struct EvalConfirmState {
    mode: Option<ConfirmDecision>,
    requests: Vec<ConfirmRequest>,
}

struct EvalBackendWrapper {
    inner: PlatformBackend,
    confirm: Arc<Mutex<EvalConfirmState>>,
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

fn find_audio_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("DIVE_AUDIO_DIR") {
        let p = PathBuf::from(env_dir);
        if p.is_dir() {
            return p;
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let p = cwd.join("audio");
        if p.is_dir() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().skip(1).take(4) {
            let p = anc.join("audio");
            if p.is_dir() {
                return p;
            }
        }
    }
    PathBuf::from("audio")
}

fn hud_state(hud: &HudHandle, state: &str, label: &str, detail: &str) {
    let clean: String = detail
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(140)
        .collect();
    hud.update(&HudEvent {
        state: state.into(),
        label: label.into(),
        detail: clean,
        sound: false,
        tts: String::new(),
    });
}

async fn run_test_audio(wav_path: &PathBuf) -> Result<()> {
    let audio_dir = find_audio_dir();
    let bytes = std::fs::read(wav_path)?;
    let data_pos = bytes
        .windows(4)
        .position(|w| w == b"data")
        .ok_or_else(|| anyhow::anyhow!("Invalid WAV file: no data chunk"))?;
    let data_len = u32::from_le_bytes([
        bytes[data_pos + 4],
        bytes[data_pos + 5],
        bytes[data_pos + 6],
        bytes[data_pos + 7],
    ]) as usize;
    let pcm = &bytes[data_pos + 8..(data_pos + 8 + data_len).min(bytes.len())];

    let lib_path = find_sherpa_lib(&audio_dir).ok_or_else(|| {
        anyhow::anyhow!(
            "sherpa-onnx C-API shared library not found under {}",
            audio_dir.display()
        )
    })?;
    let sherpa_lib = SherpaLib::load(&lib_path)?;
    let mut det =
        kv_audio::vad::UtteranceDetector::from_sherpa_lib(sherpa_lib.clone(), &audio_dir)?;
    let mut padded = vec![0u8; 16000];
    padded.extend_from_slice(pcm);
    padded.extend_from_slice(&vec![0u8; 48000]);

    let mut finals = Vec::new();
    let mut candidates = 0usize;
    for chunk in padded.chunks(1024) {
        for ev in det.feed(chunk) {
            match ev {
                kv_audio::vad::VadOutput::Candidate(_) => candidates += 1,
                kv_audio::vad::VadOutput::Final(seg) => finals.push(seg),
                _ => {}
            }
        }
    }
    println!(
        "VAD OK: candidates={} finals={} first_ms={}",
        candidates,
        finals.len(),
        finals.first().map(|s| s.len() / 32).unwrap_or(0)
    );
    let seg = finals
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("VAD produced 0 final segments"))?;

    let asr = kv_audio::asr::AsrServer::from_audio_dir(audio_dir, Some(sherpa_lib));
    let load_ms = asr.ensure_started(false).await?;
    let res = asr
        .transcribe(&seg, false, tokio_util::sync::CancellationToken::new())
        .await?;
    println!(
        "ASR OK ({}): load_ms={} infer_ms={} audio_ms={} text={}",
        asr.backend_name(),
        load_ms,
        res.ms,
        res.audio_ms,
        res.text
    );
    asr.shutdown().await;
    Ok(())
}

async fn run_check(cfg: &EngineConfig) -> Result<()> {
    let audio_dir = find_audio_dir();
    let kv = KvMemClient::new(&cfg.kvmem_url, true, false).with_api_key(cfg.api_key.clone());
    let kv_ok = kv.probe_health(Duration::from_secs(3)).await.unwrap_or(false);
    let caps = if kv_ok {
        kv.probe_capabilities().await
    } else {
        Default::default()
    };
    let silero_ok = audio_dir.join("silero_vad.onnx").is_file();
    let lib_path = find_sherpa_lib(&audio_dir);
    let sherpa_ver = lib_path
        .as_deref()
        .and_then(|p| SherpaLib::load(p).ok())
        .map(|l| l.version().to_string());
    let sv_ok = find_sensevoice_assets(&audio_dir).is_some();
    let qwen_ok = has_qwen_asr_assets(&audio_dir);
    let inputs = list_inputs().unwrap_or_default();

    println!("KV-Dive Rust Engine Check (v{})", env!("CARGO_PKG_VERSION"));
    #[cfg(target_os = "linux")]
    println!(
        "  Platform: Linux (X11: {})",
        if kv_linux::x11_available() {
            "OK"
        } else {
            "UNAVAILABLE"
        }
    );
    #[cfg(windows)]
    println!("  Platform: Windows (Win32/COM/UIA)");
    println!(
        "  KVMem ({}): {}",
        cfg.kvmem_url,
        if kv_ok { "OK" } else { "UNREACHABLE" }
    );
    println!(
        "  KVMem Co-Design: {}",
        if caps.has_codesign() {
            format!(
                "ACTIVE (v{}, prefill_only={}, interrupt={}, priority={}, vision_preencode={})",
                caps.codesign_version,
                caps.prefill_only,
                caps.server_interrupt,
                caps.priority_preempt,
                caps.vision_preencode
            )
        } else {
            "STOCK (standard OpenAI fallback)".to_string()
        }
    );
    println!(
        "  Vision Encoder: {}",
        match caps.vision_available {
            Some(true) => "ENABLED (multimodal screenshots active)",
            Some(false) => "DISABLED (text-only fallback; configure --vision-worker + --mmproj)",
            None => "UNKNOWN (assuming multimodal enabled)",
        }
    );
    println!("  Audio dir: {}", audio_dir.display());
    println!(
        "  Silero VAD model: {}",
        if silero_ok { "OK" } else { "MISSING" }
    );
    println!(
        "  Sherpa C-API lib: {}",
        match (&lib_path, &sherpa_ver) {
            (Some(_), Some(v)) if !v.is_empty() => format!("OK (v{})", v),
            (Some(_), _) => "OK".to_string(),
            (None, _) => "MISSING".to_string(),
        }
    );
    println!(
        "  SenseVoice-Small ONNX: {}",
        if sv_ok { "OK" } else { "MISSING" }
    );
    println!(
        "  Qwen3-ASR GGUF + llama-server: {}",
        if qwen_ok { "OK" } else { "MISSING" }
    );
    println!("  Audio input devices: {}", inputs.len());
    println!(
        "  Guarded Local Shell: {}",
        if cfg.shell_actions {
            "ENABLED (DIVE_SHELL=1)"
        } else {
            "DISABLED"
        }
    );
    println!(
        "  Slow-Brain Worker: {}",
        match &cfg.worker {
            Some(w) => format!(
                "ENABLED ({}, timeout={}s, showTerminal={}, proxyPort={})",
                w.cmd,
                w.timeout_sec,
                w.show_terminal,
                w.proxy_port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "auto".into())
            ),
            None => "DISABLED (configure \"worker\" in settings.json)".to_string(),
        }
    );
    println!(
        "  Permissions: allowDesktopApps={} allowSystemInput={}",
        cfg.allow_apps, cfg.allow_system_input
    );

    if !kv_ok {
        std::process::exit(1);
    }
    Ok(())
}

async fn run_eval_server(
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

async fn drain_or_abort(mut handle: tokio::task::JoinHandle<()>, wait_ms: u64) {
    if tokio::time::timeout(Duration::from_millis(wait_ms), &mut handle)
        .await
        .is_err()
    {
        handle.abort();
    }
}

fn format_turn_banner(res: &kv_core::runtime::engine::TurnOutcome) -> String {
    let hit = if res.prompt_tokens > 0 {
        format!(
            " | kv={}%",
            (res.cached_tokens * 100) / res.prompt_tokens.max(1)
        )
    } else {
        String::new()
    };
    let spec = if res.speculative_hit {
        " | spec-hit"
    } else {
        ""
    };
    format!(
        "[完成 {} {:.2}s | ttfa={}ms{}{}] {}",
        res.route,
        res.elapsed_ms as f64 / 1000.0,
        res.ttfa_ms,
        hit,
        spec,
        res.reply
    )
}

#[cfg(windows)]
fn platform_autostart_supported() -> bool {
    true
}
#[cfg(not(windows))]
fn platform_autostart_supported() -> bool {
    false
}

#[cfg(windows)]
fn platform_is_autostart_enabled() -> bool {
    kv_win::is_autostart_enabled()
}
#[cfg(not(windows))]
fn platform_is_autostart_enabled() -> bool {
    false
}

#[cfg(windows)]
fn platform_set_autostart_enabled(enabled: bool) -> Result<()> {
    kv_win::set_autostart_enabled(enabled)
}
#[cfg(not(windows))]
fn platform_set_autostart_enabled(_enabled: bool) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
fn platform_protect_secret(plain: &str) -> Result<String> {
    kv_win::protect_secret_dpapi(plain)
}
#[cfg(not(windows))]
fn platform_protect_secret(plain: &str) -> Result<String> {
    Ok(plain.trim().to_string())
}

#[cfg(windows)]
fn platform_unprotect_secret(stored: &str) -> Option<String> {
    kv_win::unprotect_secret_dpapi(stored)
}
#[cfg(not(windows))]
fn platform_unprotect_secret(stored: &str) -> Option<String> {
    let t = stored.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn env_is_set(keys: &[&str]) -> bool {
    keys.iter().any(|k| {
        std::env::var(k)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
    })
}

fn apply_prefs_to_config(mut cfg: EngineConfig, prefs: &Preferences) -> EngineConfig {
    if !env_is_set(&["KVMEM_URL", "DIVE_KVMEM_URL"]) {
        if let Some(ref url) = prefs.kvmem_url {
            cfg.kvmem_url = url.clone();
        }
    }
    if !env_is_set(&["KVMEM_MODEL", "DIVE_MODEL"]) {
        if let Some(ref model) = prefs.model {
            cfg.model = model.clone();
        }
    }
    if !env_is_set(&["KVMEM_API_KEY", "OPENAI_API_KEY"]) {
        if let Some(ref raw_key) = prefs.api_key {
            if let Some(plain) = platform_unprotect_secret(raw_key) {
                cfg.api_key = Some(plain);
            }
        }
    }
    if !env_is_set(&["DIVE_CONFIRM_GATE"]) {
        if let Some(confirm) = prefs.confirm_destructive {
            cfg.confirm_destructive = confirm;
        }
    }
    cfg
}

struct RuntimeSettingsCtx {
    settings_path: PathBuf,
    voice_available: bool,
    voice_backend: String,
    voice_mode: String,
    input_device: Option<String>,
    active_mic_name: String,
    available_mics: Vec<String>,
    endpoint_ok: bool,
    endpoint_detail: String,
}

impl RuntimeSettingsCtx {
    fn new(prefs: &Preferences) -> Self {
        let mics = list_inputs()
            .unwrap_or_default()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let voice_mode = prefs
            .voice_mode
            .clone()
            .filter(|m| m == "ptt" || m == "continuous")
            .unwrap_or_else(|| "continuous".into());
        Self {
            settings_path: default_settings_write_path(prefs.source_path.as_deref()),
            voice_available: false,
            voice_backend: "文字模式".into(),
            voice_mode,
            input_device: prefs.input_device.clone(),
            active_mic_name: String::new(),
            available_mics: mics,
            endpoint_ok: false,
            endpoint_detail: "检测中…".into(),
        }
    }

    fn refresh_mics(&mut self) {
        if let Ok(list) = list_inputs() {
            self.available_mics = list.into_iter().map(|(name, _)| name).collect();
        }
    }

    async fn probe_endpoint(&mut self, engine: &DesktopEngine) -> bool {
        match engine.kv().probe_health(Duration::from_secs(3)).await {
            Ok(true) => {
                let caps = engine.capabilities().await;
                self.endpoint_ok = true;
                self.endpoint_detail = if caps.has_codesign() {
                    if caps.vision_supported() {
                        "已连接 · KVMem 全双工协同".into()
                    } else {
                        "已连接 · KVMem 协同（纯文本）".into()
                    }
                } else if caps.vision_supported() {
                    "已连接 · 标准多模态端点".into()
                } else {
                    "已连接 · 纯文本模式".into()
                };
                true
            }
            Ok(false) => {
                self.endpoint_ok = false;
                self.endpoint_detail = "端点无响应（点开 ⚙ 可重连或切换远端）".into();
                false
            }
            Err(e) => {
                self.endpoint_ok = false;
                let msg = e.to_string();
                if msg.contains("401") || msg.contains("403") {
                    self.endpoint_detail = "API Key 无效或无权限（请在 ⚙ 中检查）".into();
                } else {
                    self.endpoint_detail = "未连接（请启动本地推理或在 ⚙ 中配置端点）".into();
                }
                false
            }
        }
    }

    fn to_hud_state(&self, engine: &DesktopEngine) -> HudSettingsState {
        HudSettingsState {
            kvmem_url: engine.current_kvmem_url(),
            model: engine.current_model(),
            has_api_key: engine.has_api_key(),
            endpoint_ok: self.endpoint_ok,
            endpoint_detail: self.endpoint_detail.clone(),
            voice_available: self.voice_available,
            voice_backend: self.voice_backend.clone(),
            voice_mode: self.voice_mode.clone(),
            ptt_shortcut: "Alt+V".into(),
            input_device: self.input_device.clone().unwrap_or_default(),
            active_mic_name: self.active_mic_name.clone(),
            available_mics: self.available_mics.clone(),
            confirm_destructive: engine.confirm_destructive(),
            sound_enabled: kv_audio::is_sound_enabled(),
            autostart_supported: platform_autostart_supported(),
            autostart_enabled: platform_is_autostart_enabled(),
        }
    }

    fn sync_to_hud(&self, engine: &DesktopEngine, hud: &HudHandle) {
        hud.set_settings(self.to_hud_state(engine));
    }

    fn ready_detail(&self) -> String {
        if !self.voice_available {
            "按 Alt+Space 输入指令（文字模式）".into()
        } else if self.voice_mode == "ptt" {
            "按住 Alt+V 说话 · Alt+Space 文字输入".into()
        } else {
            "等待语音指令…".into()
        }
    }

    async fn apply_patch(
        &mut self,
        patch: HudSettingsPatch,
        engine: &Arc<DesktopEngine>,
        hud: &HudHandle,
        voice: Option<&VoicePipeline>,
    ) {
        let mut pref_patch = PreferencesPatch::default();

        if let Some(ref vm) = patch.voice_mode {
            let norm = if vm.eq_ignore_ascii_case("ptt") {
                "ptt".to_string()
            } else {
                "continuous".to_string()
            };
            self.voice_mode = norm.clone();
            let is_ptt = norm == "ptt";
            if let Some(v) = voice {
                v.set_ptt_mode(is_ptt);
            }
            hud.set_ptt_mode(is_ptt && self.voice_available);
            pref_patch.voice_mode = Some(norm);
        }

        if let Some(ref dev) = patch.input_device {
            let cleaned = dev.trim().to_string();
            let next_dev = if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            };
            self.input_device = next_dev.clone();
            if let Some(v) = voice {
                v.set_input_device(next_dev.clone());
            }
            pref_patch.input_device = Some(next_dev);
        }

        if let Some(confirm) = patch.confirm_destructive {
            engine.set_confirm_destructive(confirm);
            pref_patch.confirm_destructive = Some(confirm);
        }

        if let Some(sound) = patch.sound_enabled {
            kv_audio::set_sound_enabled(sound);
            hud.set_sound_enabled(sound);
            pref_patch.sound_enabled = Some(sound);
        }

        if let Some(auto_en) = patch.autostart_enabled {
            if let Err(e) = platform_set_autostart_enabled(auto_en) {
                eprintln!("[设置] 更新开机自启失败：{}", e);
            }
        }

        let mut endpoint_changed = false;
        let next_url = patch
            .kvmem_url
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        let next_model = patch
            .model
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let next_key_opt: Option<Option<String>> = match patch.api_key {
            Some(ref raw) => {
                let t = raw.trim();
                if t.is_empty() {
                    Some(None)
                } else {
                    Some(Some(t.to_string()))
                }
            }
            None => None,
        };

        if next_url.is_some() || next_model.is_some() || next_key_opt.is_some() {
            endpoint_changed = true;
            if let Some(ref u) = next_url {
                pref_patch.kvmem_url = Some(u.clone());
            }
            if let Some(ref m) = next_model {
                pref_patch.model = Some(m.clone());
            }
            if let Some(ref k_opt) = next_key_opt {
                match k_opt {
                    Some(plain) => match platform_protect_secret(plain) {
                        Ok(enc) => pref_patch.api_key = Some(Some(enc)),
                        Err(e) => {
                            eprintln!("[设置] DPAPI 加密 API Key 失败：{}", e);
                        }
                    },
                    None => {
                        pref_patch.api_key = Some(None);
                    }
                }
            }
            engine
                .reconfigure_endpoint(next_url, next_model, next_key_opt)
                .await;
        }

        if let Err(e) = save_preferences_patch(&self.settings_path, &pref_patch) {
            eprintln!("[设置] 写入 {} 失败：{}", self.settings_path.display(), e);
        }

        if endpoint_changed {
            self.endpoint_detail = "正在重连…".into();
            self.sync_to_hud(engine, hud);
            let ok = self.probe_endpoint(engine).await;
            if ok {
                let eng_bg = engine.clone();
                tokio::spawn(async move {
                    let _ = eng_bg.warm().await;
                });
                if !voice.is_some_and(|v| v.is_muted()) {
                    hud_state(hud, "ready", "KV-Dive 就绪", &self.ready_detail());
                }
            } else {
                hud_state(hud, "error", "模型端点未连接", &self.endpoint_detail);
            }
        }
        self.sync_to_hud(engine, hud);
    }
}

/// Interactive non-blocking full-duplex terminal mode (`--chat`): works on Linux & Windows
/// even without a microphone; supports live mid-flight barge-in ("停"/"stop"), steer, and `:prewarm`.
async fn run_chat_mode(
    engine: Arc<DesktopEngine>,
    hud: HudHandle,
    mut sig_rx: mpsc::UnboundedReceiver<HudSignal>,
    prefs: Preferences,
) -> Result<()> {
    let mut settings_ctx = RuntimeSettingsCtx::new(&prefs);
    hud_state(&hud, "transcribing", "KV-Dive 启动中", "正在预热模型…");
    settings_ctx.sync_to_hud(&engine, &hud);
    let warm_ms = engine.warm().await;
    let ep_ok = settings_ctx.probe_endpoint(&engine).await;
    settings_ctx.sync_to_hud(&engine, &hud);
    let caps = engine.capabilities().await;
    let proxy_info = engine
        .worker_proxy_url()
        .await
        .map(|u| format!("，慢脑让路代理={}", u))
        .unwrap_or_default();
    println!(
        "KV-Dive 全双工终端模式就绪（预热 {}ms，KVMem 协同={}{}）",
        warm_ms,
        if caps.has_codesign() { "ON" } else { "STOCK" },
        proxy_info
    );
    println!("直接输入指令回车执行；执行中输入「停」立即打断或输入新指令中途改口；输入 :prewarm 预填当前屏幕；空行退出。");
    if ep_ok {
        hud_state(&hud, "ready", "KV-Dive 就绪", "等待指令…");
    } else {
        hud_state(&hud, "error", "模型端点未连接", &settings_ctx.endpoint_detail);
    }

    let worker_poller = spawn_worker_hud_poller(engine.clone(), hud.clone());

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
    let stdin_tx_bg = stdin_tx.clone();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut line = String::new();
        while stdin.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            let trimmed = line.trim().to_string();
            let _ = stdin_tx_bg.send(trimmed);
            line.clear();
        }
    });

    let mut active_task: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        tokio::select! {
            Some(line) = stdin_rx.recv() => {
                if line.is_empty() {
                    break;
                }
                if line == ":prewarm" {
                    let ok = engine.on_speech_start().await;
                    let hit = if ok { engine.await_speech_prefill().await } else { false };
                    println!("[预热] screen_prefill={}", hit);
                    continue;
                }
                if matches!(line.as_str(), "停" | "停止" | "别动" | "stop" | "cancel") {
                    let had_fg = active_task
                        .as_ref()
                        .map(|h| !h.is_finished())
                        .unwrap_or(false);
                    if had_fg {
                        let stop_ms = engine.stop_and_reset("chat_barge_in").await;
                        if let Some(h) = active_task.take() {
                            drain_or_abort(h, 150).await;
                        }
                        println!("[打断 {}ms] 已停止当前操作", stop_ms);
                    } else if engine.running_workers_count().await > 0 {
                        let ids = engine.cancel_workers(None).await;
                        println!("[已取消后台任务] {:?}", ids);
                    } else {
                        println!("[已停止] 当前无进行中任务");
                    }
                    hud_state(&hud, "ready", "已停止", "等待下一条指令");
                    continue;
                }
                if let Some(h) = active_task.take() {
                    let stop_ms = engine.interrupt("chat_steer").await;
                    drain_or_abort(h, 200).await;
                    println!("[改口 {}ms] 保留进度并切换至新指令：{}", stop_ms, line);
                }
                let eng = engine.clone();
                let hud_c = hud.clone();
                clear_os_input_cancel();
                active_task = Some(tokio::spawn(async move {
                    hud_c.begin_turn(&line);
                    let res = eng.run(&line).await;
                    println!("{}", format_turn_banner(&res));
                    if res.cancelled {
                        hud_c.finish_turn("ready", "已停止", "", res.elapsed_ms);
                    } else {
                        hud_c.finish_turn("ready", "已完成", &res.reply, res.elapsed_ms);
                        kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                    }
                }));
            }
            Some(sig) = sig_rx.recv() => {
                match sig {
                    HudSignal::Stop => {
                        emergency_release_os_inputs();
                        let stop_ms = engine.stop_and_reset_all("hotkey_stop").await;
                        if let Some(h) = active_task.take() {
                            drain_or_abort(h, 150).await;
                        }
                        println!("[紧急停止 {}ms] 已中断前后台所有操作并释放按键", stop_ms);
                        hud_state(&hud, "ready", "已停止", "等待下一条指令");
                    }
                    HudSignal::Takeover => {
                        if active_task.as_ref().map(|h| !h.is_finished()).unwrap_or(false) {
                            emergency_release_os_inputs();
                            let stop_ms = engine.interrupt("manual_takeover").await;
                            if let Some(h) = active_task.take() {
                                drain_or_abort(h, 150).await;
                            }
                            println!("[接管 {}ms] 检测到手动鼠标操作，已暂停助手并释放按键", stop_ms);
                            hud_state(&hud, "takeover", "已暂停", "检测到手动操作");
                        }
                    }
                    HudSignal::Mute => {}
                    HudSignal::ToggleSound => {
                        let next = !kv_audio::is_sound_enabled();
                        kv_audio::set_sound_enabled(next);
                        hud.set_sound_enabled(next);
                        let _ = save_preferences_patch(
                            &settings_ctx.settings_path,
                            &PreferencesPatch {
                                sound_enabled: Some(next),
                                ..Default::default()
                            },
                        );
                        settings_ctx.sync_to_hud(&engine, &hud);
                    }
                    HudSignal::CancelWorkers => {
                        let ids = engine.cancel_workers(None).await;
                        if !ids.is_empty() {
                            println!("[托盘/HUD] 已取消后台慢脑任务 {:?}", ids);
                            hud.set_worker_status(None);
                            hud_state(&hud, "ready", "后台已取消", "慢脑任务已停止");
                        }
                    }
                    HudSignal::OpenWorkspace => {
                        let _ = kv_core::planner::worker::open_worker_workspace(
                            engine.config().worker.as_ref(),
                        );
                    }
                    HudSignal::OpenFile(path) => {
                        let _ = kv_core::planner::worker::open_workspace_file(
                            engine.config().worker.as_ref(),
                            &path,
                        );
                    }
                    HudSignal::SubmitPrompt(text) => {
                        let _ = stdin_tx.send(text);
                    }
                    HudSignal::PttState(_) => {}
                    HudSignal::ToggleAutostart => {
                        let next = !platform_is_autostart_enabled();
                        if let Err(e) = platform_set_autostart_enabled(next) {
                            eprintln!("[托盘] 更新开机自启失败：{}", e);
                        }
                        settings_ctx.sync_to_hud(&engine, &hud);
                    }
                    HudSignal::UpdateSettings(patch) => {
                        settings_ctx.apply_patch(patch, &engine, &hud, None).await;
                    }
                    HudSignal::ProbeHealth => {
                        engine.kv().reset_capabilities().await;
                        let ok = settings_ctx.probe_endpoint(&engine).await;
                        settings_ctx.sync_to_hud(&engine, &hud);
                        if ok {
                            let eng_bg = engine.clone();
                            tokio::spawn(async move {
                                let _ = eng_bg.warm().await;
                            });
                            hud_state(&hud, "ready", "KV-Dive 就绪", "等待指令…");
                        } else {
                            hud_state(
                                &hud,
                                "error",
                                "模型端点未连接",
                                &settings_ctx.endpoint_detail,
                            );
                        }
                    }
                    HudSignal::PowerResume => {}
                    HudSignal::Quit => {
                        println!("[托盘] 正在退出 KV-Dive…");
                        break;
                    }
                }
            }
        }
    }
    worker_poller.abort();
    let _ = engine.stop_and_reset_all("chat_exit").await;
    hud.close();
    Ok(())
}

async fn run_mic_mode(
    engine: Arc<DesktopEngine>,
    hud: HudHandle,
    mut sig_rx: mpsc::UnboundedReceiver<HudSignal>,
    prefs: Preferences,
) -> Result<()> {
    let audio_dir = find_audio_dir();
    let mut settings_ctx = RuntimeSettingsCtx::new(&prefs);
    hud_state(
        &hud,
        "transcribing",
        "KV-Dive 启动中",
        "正在预热模型与语音识别…",
    );
    settings_ctx.sync_to_hud(&engine, &hud);
    println!("KV-Dive Rust 原生语音助手启动中…");

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<VoiceEvent>();
    let warm_fut = engine.warm();
    let voice_fut = VoicePipeline::start(audio_dir, prefs.input_device.clone(), ev_tx);
    let (warm_ms, voice_res) = tokio::join!(warm_fut, voice_fut);
    let voice: Option<VoicePipeline> = match voice_res {
        Ok(v) => {
            settings_ctx.voice_available = true;
            settings_ctx.voice_backend = v.backend_name().to_string();
            let ptt_on = settings_ctx.voice_mode == "ptt";
            v.set_ptt_mode(ptt_on);
            hud.set_ptt_mode(ptt_on);
            Some(v)
        }
        Err(e) => {
            settings_ctx.voice_available = false;
            settings_ctx.voice_backend = "仅文字模式".into();
            hud.set_ptt_mode(false);
            eprintln!(
                "[提示] 本地语音未启用（{}），已自动切换为文字快捷模式：按 Alt+Space 呼出指令栏，或运行 scripts\\setup-win.ps1 安装语音模型。",
                e
            );
            None
        }
    };

    let ep_ok = settings_ctx.probe_endpoint(&engine).await;
    settings_ctx.sync_to_hud(&engine, &hud);
    let caps = engine.capabilities().await;
    let proxy_info = engine
        .worker_proxy_url()
        .await
        .map(|u| format!("，慢脑让路代理={}", u))
        .unwrap_or_default();
    if let Some(ref v) = voice {
        println!(
            "就绪（预热 {}ms，ASR={}，模式={}，KVMem 协同={}{}）！{}；Alt+Space 快捷指令栏；Alt+Shift+M 静音；Alt+Shift+S 紧急停止；右键系统托盘可切换自启/胶囊；直接按回车退出。",
            warm_ms,
            v.backend_name(),
            settings_ctx.voice_mode,
            if caps.has_codesign() { "ON" } else { "STOCK" },
            proxy_info,
            if settings_ctx.voice_mode == "ptt" {
                "按住 Alt+V 说话"
            } else {
                "直接说话即可控制电脑"
            }
        );
    } else {
        println!(
            "就绪（预热 {}ms，仅文字模式，KVMem 协同={}{}）！按 Alt+Space 呼出快捷指令栏或直接在此输入指令；Alt+Shift+S 紧急停止；直接按回车退出。",
            warm_ms,
            if caps.has_codesign() { "ON" } else { "STOCK" },
            proxy_info
        );
    }
    if ep_ok {
        hud_state(&hud, "ready", "KV-Dive 就绪", &settings_ctx.ready_detail());
    } else {
        hud_state(
            &hud,
            "error",
            "模型端点未连接",
            &settings_ctx.endpoint_detail,
        );
    }

    let worker_poller = spawn_worker_hud_poller(engine.clone(), hud.clone());

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut line = String::new();
        while stdin.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            let trimmed = line.trim().to_string();
            let _ = stdin_tx.send(trimmed);
            line.clear();
        }
    });

    let mut active_task: Option<tokio::task::JoinHandle<()>> = None;
    let voice_ev_open = voice.is_some();

    loop {
        tokio::select! {
            Some(line) = stdin_rx.recv() => {
                if line.is_empty() {
                    break;
                }
                if line.eq_ignore_ascii_case("m") || line.eq_ignore_ascii_case("mute") {
                    if let Some(ref v) = voice {
                        let next = !v.is_muted();
                        v.set_muted(next);
                        if next {
                            println!("[状态] 已静音（再次输入 m 或按 Alt+Shift+M 恢复）");
                            hud_state(&hud, "muted", "KV-Dive 已静音", "按 Alt+Shift+M 恢复监听");
                        } else {
                            println!("[状态] 已恢复监听");
                            hud_state(&hud, "ready", "KV-Dive 就绪", &settings_ctx.ready_detail());
                        }
                    } else {
                        println!("[状态] 当前为文字模式（未加载本地语音），按 Alt+Space 呼出指令栏");
                    }
                } else {
                    // Direct typed command fallback
                    if let Some(h) = active_task.take() {
                        let _ = engine.interrupt("typed_steer").await;
                        drain_or_abort(h, 200).await;
                    }
                    let eng = engine.clone();
                    let hud_c = hud.clone();
                    clear_os_input_cancel();
                    active_task = Some(tokio::spawn(async move {
                        println!("[指令] {}", line);
                        hud_c.begin_turn(&line);
                        let res = eng.run(&line).await;
                        println!("{}", format_turn_banner(&res));
                        if res.cancelled {
                            hud_c.finish_turn("ready", "已停止", "", res.elapsed_ms);
                        } else {
                            hud_c.finish_turn("ready", "已完成", &res.reply, res.elapsed_ms);
                            kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                        }
                    }));
                }
            }
            Some(sig) = sig_rx.recv() => {
                match sig {
                    HudSignal::Stop => {
                        emergency_release_os_inputs();
                        let stop_ms = engine.stop_and_reset_all("hotkey_stop").await;
                        if let Some(h) = active_task.take() {
                            drain_or_abort(h, 150).await;
                        }
                        println!("[紧急停止 {}ms] 已中断前后台所有操作并释放按键", stop_ms);
                        hud_state(&hud, "ready", "已停止", "等待下一条指令");
                    }
                    HudSignal::Mute => {
                        if let Some(ref v) = voice {
                            let next = !v.is_muted();
                            v.set_muted(next);
                            if next {
                                println!("[快捷键] 已静音（Alt+Shift+M 恢复）");
                                hud_state(&hud, "muted", "KV-Dive 已静音", "按 Alt+Shift+M 恢复监听");
                            } else {
                                println!("[快捷键] 已恢复监听");
                                hud_state(&hud, "ready", "KV-Dive 就绪", &settings_ctx.ready_detail());
                            }
                        } else {
                            hud_state(&hud, "ready", "文字模式", "按 Alt+Space 输入指令");
                        }
                    }
                    HudSignal::ToggleSound => {
                        let next = !kv_audio::is_sound_enabled();
                        kv_audio::set_sound_enabled(next);
                        hud.set_sound_enabled(next);
                        let _ = save_preferences_patch(
                            &settings_ctx.settings_path,
                            &PreferencesPatch {
                                sound_enabled: Some(next),
                                ..Default::default()
                            },
                        );
                        settings_ctx.sync_to_hud(&engine, &hud);
                    }
                    HudSignal::PttState(active) => {
                        if let Some(ref v) = voice {
                            v.set_ptt_active(active);
                            let is_busy = active_task
                                .as_ref()
                                .map(|h| !h.is_finished())
                                .unwrap_or(false);
                            if active && !v.is_muted() && !is_busy {
                                let _ = engine.on_speech_start().await;
                                kv_audio::play_chime_async(kv_audio::ChimeKind::ListenStart);
                                hud_state(&hud, "listening", "按住说话中…", "松开 Alt+V 开始执行");
                            }
                        }
                    }
                    HudSignal::ToggleAutostart => {
                        let next = !platform_is_autostart_enabled();
                        if let Err(e) = platform_set_autostart_enabled(next) {
                            eprintln!("[托盘] 更新开机自启失败：{}", e);
                        } else {
                            println!(
                                "[托盘] 开机自启已{}",
                                if next { "开启" } else { "关闭" }
                            );
                        }
                        settings_ctx.sync_to_hud(&engine, &hud);
                    }
                    HudSignal::UpdateSettings(patch) => {
                        settings_ctx
                            .apply_patch(patch, &engine, &hud, voice.as_ref())
                            .await;
                    }
                    HudSignal::ProbeHealth => {
                        settings_ctx.refresh_mics();
                        engine.kv().reset_capabilities().await;
                        let ok = settings_ctx.probe_endpoint(&engine).await;
                        settings_ctx.sync_to_hud(&engine, &hud);
                        if ok {
                            let eng_bg = engine.clone();
                            tokio::spawn(async move {
                                let _ = eng_bg.warm().await;
                            });
                            if !voice.as_ref().is_some_and(|v| v.is_muted()) {
                                hud_state(&hud, "ready", "KV-Dive 就绪", &settings_ctx.ready_detail());
                            }
                        } else {
                            hud_state(
                                &hud,
                                "error",
                                "模型端点未连接",
                                &settings_ctx.endpoint_detail,
                            );
                        }
                    }
                    HudSignal::Takeover => {
                        if active_task.as_ref().map(|h| !h.is_finished()).unwrap_or(false) {
                            emergency_release_os_inputs();
                            let stop_ms = engine.interrupt("manual_takeover").await;
                            if let Some(h) = active_task.take() {
                                drain_or_abort(h, 150).await;
                            }
                            println!("[接管 {}ms] 检测到手动键鼠操作，已暂停助手并释放按键", stop_ms);
                            hud_state(&hud, "takeover", "已暂停", "检测到手动操作");
                        }
                    }
                    HudSignal::CancelWorkers => {
                        let ids = engine.cancel_workers(None).await;
                        if !ids.is_empty() {
                            println!("[托盘/HUD] 已取消后台慢脑任务 {:?}", ids);
                            hud.set_worker_status(None);
                            hud_state(&hud, "ready", "后台已取消", "慢脑任务已停止");
                        }
                    }
                    HudSignal::OpenWorkspace => {
                        let _ = kv_core::planner::worker::open_worker_workspace(
                            engine.config().worker.as_ref(),
                        );
                    }
                    HudSignal::OpenFile(path) => {
                        let _ = kv_core::planner::worker::open_workspace_file(
                            engine.config().worker.as_ref(),
                            &path,
                        );
                    }
                    HudSignal::SubmitPrompt(text) => {
                        let trimmed = text.trim().to_string();
                        if !trimmed.is_empty() {
                            if matches!(trimmed.as_str(), "停" | "停止" | "别动" | "stop" | "cancel") {
                                emergency_release_os_inputs();
                                let _ = engine.stop_and_reset("hud_text_stop").await;
                                if let Some(h) = active_task.take() {
                                    drain_or_abort(h, 150).await;
                                }
                                hud_state(&hud, "ready", "已停止", "等待下一条指令");
                            } else {
                                if let Some(h) = active_task.take() {
                                    let _ = engine.interrupt("hud_text_steer").await;
                                    drain_or_abort(h, 200).await;
                                }
                                let eng = engine.clone();
                                let hud_c = hud.clone();
                                clear_os_input_cancel();
                                active_task = Some(tokio::spawn(async move {
                                    println!("[HUD指令] {}", trimmed);
                                    hud_c.begin_turn(&trimmed);
                                    let res = eng.run(&trimmed).await;
                                    println!("{}", format_turn_banner(&res));
                                    if res.cancelled {
                                        hud_c.finish_turn("ready", "已停止", "", res.elapsed_ms);
                                    } else {
                                        hud_c.finish_turn("ready", "已完成", &res.reply, res.elapsed_ms);
                                        kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                                    }
                                }));
                            }
                        }
                    }
                    HudSignal::PowerResume => {
                        println!("[电源唤醒] 检测到系统从休眠恢复，正在重新连接麦克风与模型端点…");
                        hud_state(&hud, "transcribing", "唤醒重连中", "正在恢复麦克风与推理连接…");
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                        if let Some(ref v) = voice {
                            v.restart_capture();
                        }
                        settings_ctx.refresh_mics();
                        engine.kv().reset_capabilities().await;
                        let kv_ok = settings_ctx.probe_endpoint(&engine).await;
                        settings_ctx.sync_to_hud(&engine, &hud);
                        if kv_ok {
                            if voice.as_ref().is_some_and(|v| v.is_muted()) {
                                hud_state(&hud, "muted", "KV-Dive 已静音", "按 Alt+Shift+M 恢复监听");
                            } else {
                                hud_state(&hud, "ready", "KV-Dive 就绪", "唤醒重连完成，等待指令…");
                            }
                        } else {
                            hud_state(&hud, "error", "模型端点未连接", &settings_ctx.endpoint_detail);
                        }
                    }
                    HudSignal::Quit => {
                        println!("[托盘] 正在退出 KV-Dive…");
                        break;
                    }
                }
            }
            Some(ev) = ev_rx.recv(), if voice_ev_open => {
                match ev {
                    VoiceEvent::MicReady(name) => {
                        println!("[麦克风] 已连接：{}", name);
                        settings_ctx.active_mic_name = name;
                        settings_ctx.refresh_mics();
                        settings_ctx.sync_to_hud(&engine, &hud);
                    }
                    VoiceEvent::SpeechStart => {
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if !is_busy {
                            // Idle: prefill the focused window while the user speaks.
                            // While busy, wait for PreviewText/Transcript to confirm actual
                            // stop words or a real command before interrupting (prevents
                            // ambient noise or speaker leak from killing running tasks).
                            let _ = engine.on_speech_start().await;
                            let is_ptt = voice.as_ref().is_some_and(|v| v.is_ptt_mode());
                            if !is_ptt && !voice.as_ref().is_some_and(|v| v.is_muted()) {
                                kv_audio::play_chime_async(kv_audio::ChimeKind::ListenStart);
                            }
                            hud_state(&hud, "listening", "正在聆听…", "请说出你的指令");
                        }
                    }
                    VoiceEvent::AudioLevel(level) => {
                        hud.set_audio_level(level);
                    }
                    VoiceEvent::PreviewText(txt) => {
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if is_busy {
                            match engine.on_preview_text(&txt).await {
                                PreviewAction::Cancel => {
                                    let _ = engine.stop_and_reset("preview_cancel").await;
                                    if let Some(h) = active_task.take() {
                                        drain_or_abort(h, 150).await;
                                    }
                                    println!("[语音急停] {}", txt);
                                    hud_state(&hud, "ready", "已停止", "等待下一条指令");
                                }
                                PreviewAction::SoftHold => {
                                    hud_state(&hud, "listening", "等待确认", &txt);
                                }
                                PreviewAction::Resume | PreviewAction::Ignore => {}
                            }
                        } else {
                            hud_state(&hud, "preview", "识别预览", &txt);
                        }
                    }
                    VoiceEvent::Transcribing => {
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if !is_busy {
                            hud_state(&hud, "transcribing", "正在转写…", "本地语音识别中…");
                        }
                    }
                    VoiceEvent::SpeechEmpty => {
                        engine.clear_speech_active();
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if is_busy {
                            engine.set_soft_hold(false);
                        } else {
                            hud_state(&hud, "ready", "KV-Dive 就绪", &settings_ctx.ready_detail());
                        }
                    }
                    VoiceEvent::Error(e) => {
                        println!("[语音错误] {}", e);
                        hud_state(&hud, "error", "语音识别异常", &e);
                    }
                    VoiceEvent::Transcript { text, asr_ms, reused } => {
                        let mode = TurnTracker::new(0).classify(&text).mode;
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if is_busy && mode == TurnMode::Backchannel {
                            // Ignore brief filler ("嗯"/"好"/"ok") while a task is running.
                            engine.set_soft_hold(false);
                            continue;
                        }
                        println!(
                            "[听见 asr={}ms{}] {}",
                            asr_ms,
                            if reused { " preview-hit" } else { "" },
                            text
                        );
                        if is_busy {
                            if mode == TurnMode::Cancel {
                                let stop_ms = engine.stop_and_reset("voice_cancel").await;
                                if let Some(h) = active_task.take() {
                                    drain_or_abort(h, 150).await;
                                }
                                println!("[已停止 {}ms]", stop_ms);
                                hud_state(&hud, "ready", "已停止", "等待下一条指令");
                                continue;
                            }
                            let _stop_ms = engine.interrupt("voice_steer").await;
                            if let Some(h) = active_task.take() {
                                drain_or_abort(h, 200).await;
                            }
                        } else {
                            let _ = active_task.take();
                            if mode == TurnMode::Cancel && engine.running_workers_count().await > 0 {
                                let ids = engine.cancel_workers(None).await;
                                println!("[已取消后台任务] {:?}", ids);
                                hud_state(&hud, "ready", "后台已取消", "等待下一条指令");
                                continue;
                            }
                        }
                        let eng = engine.clone();
                        let hud_c = hud.clone();
                        clear_os_input_cancel();
                        active_task = Some(tokio::spawn(async move {
                            hud_c.begin_turn(&text);
                            let res = eng.run(&text).await;
                            if !res.reply.is_empty() {
                                println!("{}", format_turn_banner(&res));
                                if res.cancelled {
                                    hud_c.finish_turn("ready", "已停止", "", res.elapsed_ms);
                                } else {
                                    hud_c.finish_turn("ready", "已完成", &res.reply, res.elapsed_ms);
                                    kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                                }
                            } else {
                                hud_c.finish_turn("ready", "KV-Dive 就绪", "", res.elapsed_ms);
                            }
                        }));
                    }
                }
            }
        }
    }

    worker_poller.abort();
    let _ = engine.stop_and_reset_all("mic_exit").await;
    if let Some(ref v) = voice {
        v.close().await;
    }
    hud.close();
    Ok(())
}

fn print_usage() {
    println!(
        "kv-dive {} — Native Rust local voice & MCP desktop agent\n\
         \n\
         USAGE:\n\
           kv-dive [OPTIONS]\n\
         \n\
         OPTIONS:\n\
           --mic                  Start full-duplex local voice assistant (default)\n\
           --chat                 Start interactive non-blocking terminal chat mode\n\
           --mcp                  Start stdio JSON-RPC 2.0 MCP server (16 fast/full desktop tools)\n\
           --run <TASK> [--warm]  Execute a single natural-language desktop command\n\
           --eval-server          Start line-delimited JSON evaluation server\n\
           --check                Verify KVMem endpoint, display, and local audio assets\n\
           --list-inputs          List available microphone input devices\n\
           --test-audio [WAV]     Run local VAD + ASR probe on a WAV file\n\
           --headless             Disable desktop HUD overlay\n\
           --version, -V          Print version and exit immediately\n\
           --help, -h             Print this help and exit immediately",
        env!("CARGO_PKG_VERSION")
    );
}

#[cfg(target_os = "linux")]
fn emergency_release_os_inputs() {
    let _ = kv_linux::cancel_and_release_inputs_now();
}

#[cfg(not(target_os = "linux"))]
fn emergency_release_os_inputs() {}

#[cfg(target_os = "linux")]
fn clear_os_input_cancel() {
    kv_linux::clear_input_cancel();
}

#[cfg(not(target_os = "linux"))]
fn clear_os_input_cancel() {}

async fn run_mcp_mode(
    engine: Arc<DesktopEngine>,
    backend: Arc<dyn DesktopBackend>,
    cfg: EngineConfig,
    hud: HudHandle,
    mut sig_rx: mpsc::UnboundedReceiver<HudSignal>,
) -> Result<()> {
    let server = Arc::new(McpServer::new(engine, backend, cfg).with_input_hooks(
        Arc::new(emergency_release_os_inputs),
        Arc::new(clear_os_input_cancel),
    ));

    let srv_sig = server.clone();
    let hud_sig = hud.clone();
    let sig_task = tokio::spawn(async move {
        while let Some(sig) = sig_rx.recv().await {
            match sig {
                HudSignal::Stop => {
                    let _ = srv_sig.pause_external("hotkey_or_double_escape_stop").await;
                    hud_state(&hud_sig, "ready", "MCP 已急停", "已释放按键并暂停操作");
                }
                HudSignal::Takeover => {
                    let _ = srv_sig.pause_external("physical_takeover").await;
                    hud_state(&hud_sig, "takeover", "MCP 已暂停", "检测到物理键鼠接管");
                }
                HudSignal::OpenWorkspace => {
                    let _ = kv_core::planner::worker::open_worker_workspace(None);
                }
                HudSignal::OpenFile(path) => {
                    let _ = kv_core::planner::worker::open_workspace_file(None, &path);
                }
                HudSignal::SubmitPrompt(_)
                | HudSignal::Mute
                | HudSignal::ToggleSound
                | HudSignal::PttState(_)
                | HudSignal::ToggleAutostart
                | HudSignal::UpdateSettings(_)
                | HudSignal::ProbeHealth
                | HudSignal::CancelWorkers
                | HudSignal::PowerResume
                | HudSignal::Quit => {}
            }
        }
    });

    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut line = String::new();
        while stdin.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            let _ = line_tx.send(std::mem::take(&mut line));
        }
    });

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    while let Some(line) = line_rx.recv().await {
        if let Some(resp) = server.handle_rpc_line(&line).await {
            writeln!(out, "{}", resp)?;
            out.flush()?;
        }
    }
    sig_task.abort();
    hud.close();
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Instant zero-runtime CLI paths (~1-2ms cold start, zero Tokio/audio/KVMem init).
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("kv-dive {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if args.iter().any(|a| a == "--input-reaper") {
        return kv_linux::run_input_reaper_stdin_loop();
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async_main(args))
}

async fn async_main(args: Vec<String>) -> Result<()> {
    kv_audio::init_sound_from_env();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(io::stderr)
        .init();

    if args.iter().any(|a| a == "--list-inputs") {
        for (name, id) in list_inputs()? {
            println!("{}\t{}", name, id);
        }
        return Ok(());
    }

    let prefs = load_preferences(None);
    if !env_is_set(&["DIVE_SOUND"]) {
        if let Some(sound) = prefs.sound_enabled {
            kv_audio::set_sound_enabled(sound);
        }
    }
    let cfg = apply_prefs_to_config(
        EngineConfig::from_env_and_prefs(
            prefs.defaults.clone(),
            prefs.allow_apps,
            prefs.allow_system_input,
        )
        .with_worker(prefs.worker.clone()),
        &prefs,
    );

    if args.iter().any(|a| a == "--check") {
        return run_check(&cfg).await;
    }

    if args.iter().any(|a| a == "--mcp") {
        #[cfg(target_os = "linux")]
        let _reaper = if std::env::var("DIVE_NO_REAPER").as_deref() != Ok("1") {
            kv_linux::InputReaperGuard::spawn_current_exe().ok()
        } else {
            None
        };
        let mut mcp_cfg = cfg;
        mcp_cfg.allow_apps = true;
        mcp_cfg.allow_system_input = true;
        let env_not_zero = |k: &str| std::env::var(k).map(|v| v != "0").unwrap_or(true);
        mcp_cfg.folder_actions = env_not_zero("DIVE_FILES");
        mcp_cfg.overlay_actions = env_not_zero("DIVE_OVERLAY");
        mcp_cfg.shell_actions = env_not_zero("DIVE_SHELL");
        let mcp_worker_on = std::env::var("DIVE_WORKER").as_deref() == Ok("1");
        let mcp_worker_off = std::env::var("DIVE_WORKER").as_deref() == Ok("0");
        if mcp_worker_off || (!mcp_cfg.shell_actions && !mcp_worker_on) {
            mcp_cfg.worker = None;
        }
        mcp_cfg.confirm_destructive = std::env::var("DIVE_CONFIRM_GATE")
            .map(|v| v == "1")
            .unwrap_or(false);
        let headless = std::env::var("DIVE_HUD").as_deref() == Ok("0")
            || args.iter().any(|a| a == "--headless");
        let takeover = std::env::var("DIVE_TAKEOVER").as_deref() != Ok("0");
        let (sig_tx, sig_rx) = mpsc::unbounded_channel();
        let hud = HudHandle::start(headless, takeover, sig_tx);
        hud.set_sound_enabled(kv_audio::is_sound_enabled());
        let backend: Arc<dyn DesktopBackend> = Arc::new(PlatformBackend::new(Some(hud.clone())));
        let engine = Arc::new(DesktopEngine::new(backend.clone(), mcp_cfg.clone()));
        return run_mcp_mode(engine, backend, mcp_cfg, hud, sig_rx).await;
    }

    if args.iter().any(|a| a == "--eval-server") {
        // Eval mode pre-authorizes consent-gated actions matching benchmark withConsent(true),
        // while honoring explicit `DIVE_SHELL=0`, `DIVE_FILES=0`, `DIVE_OVERLAY=0`, `DIVE_CONFIRM_GATE=1` overrides.
        let mut eval_cfg = cfg;
        eval_cfg.allow_apps = true;
        eval_cfg.allow_system_input = true;
        let env_not_zero = |k: &str| std::env::var(k).map(|v| v != "0").unwrap_or(true);
        eval_cfg.folder_actions = env_not_zero("DIVE_FILES");
        eval_cfg.overlay_actions = env_not_zero("DIVE_OVERLAY");
        eval_cfg.shell_actions = env_not_zero("DIVE_SHELL");
        let eval_worker_on = std::env::var("DIVE_WORKER").as_deref() == Ok("1");
        let eval_worker_off = std::env::var("DIVE_WORKER").as_deref() == Ok("0");
        if eval_worker_off || (!eval_cfg.shell_actions && !eval_worker_on) {
            eval_cfg.worker = None;
        }
        eval_cfg.confirm_destructive = std::env::var("DIVE_CONFIRM_GATE")
            .map(|v| v == "1")
            .unwrap_or(false);
        let confirm_state = Arc::new(Mutex::new(EvalConfirmState::default()));
        let want_hud = std::env::var("DIVE_HUD").as_deref() == Ok("1")
            || args.iter().any(|a| a == "--hud");
        let (hud_opt, sig_rx_opt) = if want_hud {
            let (sig_tx, sig_rx) = mpsc::unbounded_channel();
            let takeover = std::env::var("DIVE_TAKEOVER").as_deref() == Ok("1");
            (Some(HudHandle::start(false, takeover, sig_tx)), Some(sig_rx))
        } else {
            (None, None)
        };
        let backend = Arc::new(EvalBackendWrapper {
            inner: PlatformBackend::new(hud_opt.clone()),
            confirm: confirm_state.clone(),
        });
        let engine = Arc::new(DesktopEngine::new(backend, eval_cfg));
        let sig_task = sig_rx_opt.map(|mut sig_rx| {
            let eng_s = engine.clone();
            tokio::spawn(async move {
                while let Some(sig) = sig_rx.recv().await {
                    if matches!(sig, HudSignal::Stop | HudSignal::Takeover) {
                        let _ = eng_s.interrupt("hud_stop").await;
                    }
                }
            })
        });
        let res = run_eval_server(engine, confirm_state, hud_opt.clone()).await;
        if let Some(t) = sig_task {
            t.abort();
        }
        if let Some(h) = hud_opt {
            h.close();
        }
        return res;
    }

    if let Some(pos) = args.iter().position(|a| a == "--test-audio") {
        let wav_path = args
            .get(pos + 1)
            .map(PathBuf::from)
            .unwrap_or_else(|| find_audio_dir().join("probe-zh.wav"));
        return run_test_audio(&wav_path).await;
    }

    if let Some(pos) = args.iter().position(|a| a == "--run") {
        let spoken = args.get(pos + 1).cloned().unwrap_or_default();
        let warm = args.iter().any(|a| a == "--warm");
        let backend = Arc::new(PlatformBackend::new(None));
        let engine = Arc::new(DesktopEngine::new(backend, cfg));
        if warm {
            let _ = engine.warm().await;
        }
        let outcome = engine.run(&spoken).await;
        println!("{}", serde_json::to_string_pretty(&outcome)?);
        return Ok(());
    }

    if args.iter().any(|a| a == "--chat") {
        #[cfg(target_os = "linux")]
        let _reaper = if std::env::var("DIVE_NO_REAPER").as_deref() != Ok("1") {
            kv_linux::InputReaperGuard::spawn_current_exe().ok()
        } else {
            None
        };
        let headless = std::env::var("DIVE_HUD").as_deref() == Ok("0")
            || args.iter().any(|a| a == "--headless");
        let takeover = std::env::var("DIVE_TAKEOVER").as_deref() != Ok("0");
        let async_w = std::env::var("DIVE_ASYNC_WORKER")
            .map(|v| v != "0")
            .unwrap_or(true);
        let mut cfg = cfg.with_async_worker(async_w);
        if let Some(show_term) = worker_terminal_env_override() {
            cfg = cfg.with_worker_terminal(show_term);
        }
        let (sig_tx, sig_rx) = mpsc::unbounded_channel();
        let hud = HudHandle::start(headless, takeover, sig_tx);
        hud.set_sound_enabled(kv_audio::is_sound_enabled());
        let backend = Arc::new(PlatformBackend::new(Some(hud.clone())));
        let sink = make_activity_sink(hud.clone());
        let engine = Arc::new(DesktopEngine::new(backend, cfg).with_activity_sink(sink));
        wire_worker_completion_sink(&engine, hud.clone()).await;
        return run_chat_mode(engine, hud, sig_rx, prefs).await;
    }

    #[cfg(target_os = "linux")]
    let _reaper = if std::env::var("DIVE_NO_REAPER").as_deref() != Ok("1") {
        kv_linux::InputReaperGuard::spawn_current_exe().ok()
    } else {
        None
    };
    let headless =
        std::env::var("DIVE_HUD").as_deref() == Ok("0") || args.iter().any(|a| a == "--headless");
    let takeover = std::env::var("DIVE_TAKEOVER").as_deref() != Ok("0");
    let async_w = std::env::var("DIVE_ASYNC_WORKER")
        .map(|v| v != "0")
        .unwrap_or(true);
    let mut cfg = cfg.with_async_worker(async_w);
    if let Some(show_term) = worker_terminal_env_override() {
        cfg = cfg.with_worker_terminal(show_term);
    }
    let (sig_tx, sig_rx) = mpsc::unbounded_channel();
    let hud = HudHandle::start(headless, takeover, sig_tx);
    hud.set_sound_enabled(kv_audio::is_sound_enabled());
    let backend = Arc::new(PlatformBackend::new(Some(hud.clone())));
    let sink = make_activity_sink(hud.clone());
    let engine = Arc::new(DesktopEngine::new(backend, cfg).with_activity_sink(sink));
    wire_worker_completion_sink(&engine, hud.clone()).await;

    run_mic_mode(engine, hud, sig_rx, prefs).await
}

async fn wire_worker_completion_sink(engine: &Arc<DesktopEngine>, hud: HudHandle) {
    let eng_weak = Arc::downgrade(engine);
    engine
        .set_worker_completion_sink(Arc::new(move |ev| {
            let secs = ev.outcome.elapsed_ms as f64 / 1000.0;
            let status_tag = if ev.outcome.cancelled {
                "已取消"
            } else if ev.outcome.timed_out {
                "已超时"
            } else if ev.outcome.ok {
                "已完成"
            } else {
                "执行异常"
            };
            let opened = ev
                .outcome
                .opened_file
                .as_deref()
                .map(|p| format!(" | 已打开 {}", p))
                .unwrap_or_default();
            let first_line = ev
                .outcome
                .summary
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            let preview: String = first_line.chars().take(120).collect();
            println!(
                "[后台{} {} {:.1}s{}] {}",
                status_tag, ev.job_id, secs, opened, preview
            );
            let hud_c = hud.clone();
            let eng_opt = eng_weak.upgrade();
            let label = status_tag.to_string();
            let body = if !preview.is_empty() {
                preview.clone()
            } else if !opened.is_empty() {
                opened.trim().to_string()
            } else {
                format!("{}（{:.1}s）", status_tag, secs)
            };
            let full_summary = ev.outcome.summary.trim();
            let hud_reply = if !full_summary.is_empty() {
                let mut s = full_summary.to_string();
                if !opened.is_empty() {
                    s.push_str(&format!("\n{}", opened.trim()));
                }
                s
            } else {
                body.clone()
            };
            let elapsed_ms = ev.outcome.elapsed_ms;
            let was_cancelled = ev.outcome.cancelled;
            let opened_artifacts: Vec<String> = ev
                .outcome
                .opened_file
                .iter()
                .cloned()
                .collect();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    hud_c.notify_balloon(&label, &body);
                    let busy = match eng_opt {
                        Some(e) => e.is_busy().await,
                        None => false,
                    };
                    if !busy {
                        hud_c.finish_turn_with_artifacts(
                            "ready",
                            &label,
                            &hud_reply,
                            elapsed_ms,
                            &opened_artifacts,
                        );
                        if !was_cancelled {
                            kv_audio::play_chime_async(kv_audio::ChimeKind::Done);
                        }
                    }
                });
            }
        }))
        .await;
}

fn worker_terminal_env_override() -> Option<bool> {
    for key in ["DIVE_SHOW_WORKER_TERMINAL", "DIVE_WORKER_TERMINAL"] {
        if let Ok(v) = std::env::var(key) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed != "0" && !trimmed.eq_ignore_ascii_case("false"));
            }
        }
    }
    None
}

fn spawn_worker_hud_poller(
    engine: Arc<DesktopEngine>,
    hud: HudHandle,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            tick.tick().await;
            let jobs = engine.worker_jobs().await;
            let running: Vec<_> = jobs.into_iter().filter(|j| j.status == "running").collect();
            if let Some(first) = running.first() {
                let yielded = engine.is_worker_proxy_yielding().await;
                hud.set_worker_status(Some(WorkerHudStatus {
                    running_count: running.len(),
                    job_id: first.job_id.clone(),
                    task_preview: first.task_preview.clone(),
                    stage: first.live_stage.clone(),
                    elapsed_sec: first.elapsed_ms / 1000,
                    recent_step: first.recent_steps.last().cloned().unwrap_or_default(),
                    recent_steps: first.recent_steps.clone(),
                    yielded_for_fg: yielded,
                }));
            } else {
                hud.set_worker_status(None);
            }
        }
    })
}

fn make_activity_sink(hud: HudHandle) -> kv_core::types::ActivitySink {
    Arc::new(move |ev: kv_core::types::ActivityEvent| {
        let glyph = match ev.kind {
            kv_core::types::ActivityKind::Action => "▸",
            kv_core::types::ActivityKind::Observe => "·",
            kv_core::types::ActivityKind::Thinking => "…",
            kv_core::types::ActivityKind::Done => "✓",
            kv_core::types::ActivityKind::Info => "•",
        };
        println!(
            "  [{:.1}s] {} {}",
            ev.elapsed_ms as f64 / 1000.0,
            glyph,
            ev.summary
        );
        if ev.summary.starts_with("等待本地确认") {
            kv_audio::play_chime_async(kv_audio::ChimeKind::Alert);
        }
        hud.push_activity(&ev);
    })
}
