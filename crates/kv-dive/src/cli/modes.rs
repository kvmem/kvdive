//! Runtime modes (`--mic`, `--chat`, `--mcp`, `--check`, `--test-audio`) and HUD/worker bridges.

use anyhow::Result;
use kv_audio::asr::{find_sensevoice_assets, has_qwen_asr_assets};
use kv_audio::capture::list_inputs;
use kv_audio::vad::{find_sherpa_lib, SherpaLib};
use kv_audio::{VoiceEvent, VoicePipeline};
use kv_client::KvMemClient;
use kv_core::mcp::McpServer;
use kv_core::runtime::engine::{DesktopEngine, PreviewAction};
use kv_core::runtime::intent::{TurnMode, TurnTracker};
use kv_core::types::{DesktopBackend, EngineConfig, HudEvent, WorkerHudStatus};
#[cfg(target_os = "linux")]
use kv_linux::{HudHandle, HudSignal};
#[cfg(not(target_os = "linux"))]
use kv_win::{HudHandle, HudSignal};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

pub fn find_audio_dir() -> PathBuf {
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

#[cfg(target_os = "linux")]
pub fn emergency_release_os_inputs() {
    let _ = kv_linux::cancel_and_release_inputs_now();
}

#[cfg(not(target_os = "linux"))]
pub fn emergency_release_os_inputs() {}

#[cfg(target_os = "linux")]
pub fn clear_os_input_cancel() {
    kv_linux::clear_input_cancel();
}

#[cfg(not(target_os = "linux"))]
pub fn clear_os_input_cancel() {}

pub fn hud_state(hud: &HudHandle, state: &str, label: &str, detail: &str) {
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

pub async fn run_test_audio(wav_path: &PathBuf) -> Result<()> {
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

pub async fn run_check(cfg: &EngineConfig) -> Result<()> {
    let audio_dir = find_audio_dir();
    let kv = KvMemClient::new(&cfg.kvmem_url, true, false);
    let kv_ok = kv.is_idle(Duration::from_secs(3)).await.is_ok();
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

pub async fn run_chat_mode(
    engine: Arc<DesktopEngine>,
    hud: HudHandle,
    mut sig_rx: mpsc::UnboundedReceiver<HudSignal>,
) -> Result<()> {
    hud_state(&hud, "transcribing", "KV-Dive 启动中", "正在预热模型…");
    let warm_ms = engine.warm().await;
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
    hud_state(&hud, "ready", "KV-Dive 就绪", "等待指令…");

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

pub async fn run_mic_mode(
    engine: Arc<DesktopEngine>,
    hud: HudHandle,
    mut sig_rx: mpsc::UnboundedReceiver<HudSignal>,
    input_device: Option<String>,
) -> Result<()> {
    let audio_dir = find_audio_dir();
    hud_state(
        &hud,
        "transcribing",
        "KV-Dive 启动中",
        "正在预热模型与语音识别…",
    );
    println!("KV-Dive Rust 原生语音助手启动中…");

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<VoiceEvent>();
    let warm_fut = engine.warm();
    let voice_fut = VoicePipeline::start(audio_dir, input_device, ev_tx);
    let (warm_ms, voice_res) = tokio::join!(warm_fut, voice_fut);
    let voice = voice_res?;

    let caps = engine.capabilities().await;
    let proxy_info = engine
        .worker_proxy_url()
        .await
        .map(|u| format!("，慢脑让路代理={}", u))
        .unwrap_or_default();
    println!(
        "就绪（预热 {}ms，ASR={}，KVMem 协同={}{}）！直接说话即可控制电脑；按 Alt+Shift+M 或输入 m 回车静音；Alt+Shift+S 紧急停止；右键系统托盘可切换胶囊/取消后台；直接按回车退出。",
        warm_ms,
        voice.backend_name(),
        if caps.has_codesign() { "ON" } else { "STOCK" },
        proxy_info
    );
    hud_state(&hud, "ready", "KV-Dive 就绪", "等待语音指令…");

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

    loop {
        tokio::select! {
            Some(line) = stdin_rx.recv() => {
                if line.is_empty() {
                    break;
                }
                if line.eq_ignore_ascii_case("m") || line.eq_ignore_ascii_case("mute") {
                    let next = !voice.is_muted();
                    voice.set_muted(next);
                    if next {
                        println!("[状态] 已静音（再次输入 m 或按 Alt+Shift+M 恢复）");
                        hud_state(&hud, "muted", "KV-Dive 已静音", "按 Alt+Shift+M 恢复监听");
                    } else {
                        println!("[状态] 已恢复监听");
                        hud_state(&hud, "ready", "KV-Dive 就绪", "等待语音指令…");
                    }
                } else {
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
                        let next = !voice.is_muted();
                        voice.set_muted(next);
                        if next {
                            println!("[快捷键] 已静音（Alt+Shift+M 恢复）");
                            hud_state(&hud, "muted", "KV-Dive 已静音", "按 Alt+Shift+M 恢复监听");
                        } else {
                            println!("[快捷键] 已恢复监听");
                            hud_state(&hud, "ready", "KV-Dive 就绪", "等待语音指令…");
                        }
                    }
                    HudSignal::ToggleSound => {
                        let next = !kv_audio::is_sound_enabled();
                        kv_audio::set_sound_enabled(next);
                        hud.set_sound_enabled(next);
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
                        println!("[电源唤醒] 检测到系统从休眠恢复，正在重新连接麦克风与 KVMem…");
                        hud_state(&hud, "transcribing", "唤醒重连中", "正在恢复麦克风与本地推理…");
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                        voice.restart_capture();
                        let kv_ok = engine.kv().is_idle(Duration::from_secs(3)).await.is_ok();
                        if kv_ok {
                            let _ = engine.capabilities().await;
                            if voice.is_muted() {
                                hud_state(&hud, "muted", "KV-Dive 已静音", "按 Alt+Shift+M 恢复监听");
                            } else {
                                hud_state(&hud, "ready", "KV-Dive 就绪", "唤醒重连完成，等待指令…");
                            }
                        } else {
                            hud_state(&hud, "error", "KVMem 未就绪", "请检查本地推理服务");
                        }
                    }
                    HudSignal::Quit => {
                        println!("[托盘] 正在退出 KV-Dive…");
                        break;
                    }
                }
            }
            Some(ev) = ev_rx.recv() => {
                match ev {
                    VoiceEvent::MicReady(name) => {
                        println!("[麦克风] 已连接：{}", name);
                    }
                    VoiceEvent::SpeechStart => {
                        let is_busy = active_task
                            .as_ref()
                            .map(|h| !h.is_finished())
                            .unwrap_or(false);
                        if !is_busy {
                            let _ = engine.on_speech_start().await;
                            if !voice.is_muted() {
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
                            hud_state(&hud, "ready", "KV-Dive 就绪", "等待语音指令…");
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
    voice.close().await;
    hud.close();
    Ok(())
}

pub async fn run_mcp_mode(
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

pub async fn wire_worker_completion_sink(engine: &Arc<DesktopEngine>, hud: HudHandle) {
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
            let opened_artifacts: Vec<String> = ev.outcome.opened_file.iter().cloned().collect();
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

pub fn worker_terminal_env_override() -> Option<bool> {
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

pub fn make_activity_sink(hud: HudHandle) -> kv_core::types::ActivitySink {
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
