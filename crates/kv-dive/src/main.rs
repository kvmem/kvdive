//! `kv-dive` binary entrypoint: fast zero-runtime flag paths, `clap` CLI dispatch,
//! Linux single-instance guard, and mode orchestration.

mod cli;
#[cfg(target_os = "macos")]
mod mac;

use anyhow::Result;
use clap::Parser;
use cli::audit::{run_audit, run_undo, AuditViewOptions, UndoOptions};
use cli::eval::{run_eval_server, EvalBackendWrapper, EvalConfirmState};
use cli::modes::{
    apply_prefs_to_config, env_is_set, find_audio_dir, make_activity_sink, make_kv_metrics_sink,
    run_chat_mode, run_check, run_mcp_mode, run_mic_mode, run_replay_wav, run_test_audio,
    wire_worker_completion_sink, worker_terminal_env_override,
};
use cli::omni_duplex::{run_omni_duplex_mode, run_omni_duplex_wav_probe};
use cli::replay::{run_replay, ReplayOptions};
use cli::routine::run_routine_command;
use cli::setup::{
    run_browser_bridge, run_bugreport, run_doctor, run_init, run_mcp_config, run_update_check,
    BrowserBridgeOptions, BugreportOptions, InitOptions, McpConfigOptions, UpdateCheckOptions,
};
use cli::{CliArgs, CliCommand};
use kv_audio::capture::list_inputs;
use kv_core::config::RuntimeConfigSnapshot;
use kv_core::prefs::load_preferences;
use kv_core::runtime::engine::DesktopEngine;
use kv_core::types::{DesktopBackend, EngineConfig};
#[cfg(target_os = "linux")]
use kv_linux::{HudHandle, HudSignal, LinuxDesktopBackend as PlatformBackend};
#[cfg(target_os = "windows")]
use kv_win::{HudHandle, HudSignal, WinDesktopBackend as PlatformBackend};
#[cfg(target_os = "macos")]
use mac::{HudHandle, HudSignal, MacDesktopBackend as PlatformBackend};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

fn main() -> Result<()> {
    #[cfg(windows)]
    kv_win::init_process_dpi_awareness();

    // Instant zero-runtime helper path (~1ms cold start, zero Tokio/audio/KVMem init).
    #[cfg(target_os = "linux")]
    if std::env::args().skip(1).any(|a| a == "--input-reaper") {
        return kv_linux::run_input_reaper_stdin_loop();
    }

    let args = CliArgs::parse();

    #[cfg(windows)]
    if let Some(force_hide) = cli::should_hide_windows_console(&args) {
        let _ = kv_win::hide_console_if_standalone(force_hide);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async_main(args))
}

async fn async_main(args: CliArgs) -> Result<()> {
    kv_audio::init_sound_from_env();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(io::stderr)
        .init();

    if args.list_inputs {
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
    let mut cfg = apply_prefs_to_config(
        EngineConfig::from_env_and_prefs(
            prefs.defaults.clone(),
            prefs.allow_apps,
            prefs.allow_system_input,
        )
        .with_worker(prefs.worker.clone()),
        &prefs,
    );
    if args.fast_dsl && !cfg.fast_dsl_mode.is_enabled() {
        cfg.fast_dsl_mode = kv_core::types::FastDslMode::Auto;
    }
    if args.system_audio {
        cfg.system_audio_enabled = true;
    }

    if args.dump_config {
        let snap = RuntimeConfigSnapshot::from_engine_config(&cfg);
        println!("{}", serde_json::to_string_pretty(&snap)?);
        return Ok(());
    }

    if let Some(sub) = args.command {
        let audio_dir = find_audio_dir();
        return match sub {
            CliCommand::Init {
                yes,
                force,
                settings_path,
                preset,
                url,
                model,
                api_mode,
                api_key,
                worker,
                asr_preset,
                asr_api_key,
            } => {
                run_init(
                    InitOptions {
                        yes,
                        force,
                        settings_path,
                        preset,
                        url,
                        model,
                        api_mode,
                        api_key,
                        worker,
                        asr_preset,
                        asr_api_key,
                    },
                    &audio_dir,
                    &cfg,
                )
                .await
            }
            CliCommand::McpConfig {
                client,
                install,
                dry_run,
                config_path,
            } => run_mcp_config(
                McpConfigOptions {
                    client,
                    install,
                    dry_run,
                    config_path,
                },
                &cfg,
            ),
            CliCommand::Routine { action } => run_routine_command(action, &cfg).await,
            CliCommand::Undo {
                list,
                id,
                dry_run,
                yes: _,
                json,
                snapshot_dir,
            } => run_undo(UndoOptions {
                list,
                id,
                dry_run,
                json,
                snapshot_dir,
            }),
            CliCommand::Audit { tail, json, file } => {
                run_audit(AuditViewOptions { tail, json, file })
            }
            CliCommand::BrowserBridge {
                launch,
                url,
                port,
                json,
            } => {
                run_browser_bridge(BrowserBridgeOptions {
                    launch,
                    url,
                    port,
                    json,
                })
                .await
            }
            CliCommand::Doctor { json } => run_doctor(&cfg, &audio_dir, json).await,
            CliCommand::Update { check: _, json } => {
                run_update_check(UpdateCheckOptions { json }).await
            }
            CliCommand::Bugreport { last, out } => {
                run_bugreport(BugreportOptions { last, out }, &cfg, &audio_dir).await
            }
            CliCommand::Replay {
                last,
                file,
                slowest,
                anomalies,
                json,
                export_fixture,
            } => run_replay(ReplayOptions {
                last,
                file,
                slowest,
                anomalies_only: anomalies,
                json,
                export_fixture,
            }),
        };
    }

    if args.check {
        return run_check(&cfg).await;
    }

    if let Some(raw_wav) = args.test_audio {
        let wav_path = if raw_wav.trim().is_empty() {
            find_audio_dir().join("probe-zh.wav")
        } else {
            PathBuf::from(raw_wav)
        };
        return run_test_audio(&wav_path).await;
    }

    if let Some(wav_path) = args.replay_wav {
        return run_replay_wav(&wav_path, args.context_vocab.as_deref()).await;
    }

    if let Some(probe_secs) = args.system_audio_probe {
        let secs = probe_secs.clamp(1, 10);
        let mon = kv_audio::SystemAudioMonitor::start(
            kv_audio::SystemAudioConfig::from_audio_dir(find_audio_dir()),
        );
        // Give WASAPI/Pulse loopback a brief moment to initialize stream before listening.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let snap = mon
            .listen(
                secs * 1000,
                secs.max(5),
                false,
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        let now = std::time::Instant::now();
        let out = serde_json::json!({
            "active": snap.active,
            "backend": snap.backend,
            "is_playing": snap.is_playing,
            "listened_ms": snap.listened_ms,
            "peak_rms": ((snap.peak_rms as f64) * 1000.0).round() / 1000.0,
            "transcripts": snap.segments.iter().map(|s| serde_json::json!({
                "seq": s.seq,
                "age_ms": now.saturating_duration_since(s.ended_at).as_millis() as u64,
                "duration_ms": s.duration_ms,
                "rms": ((s.rms as f64) * 1000.0).round() / 1000.0,
                "text": s.text,
            })).collect::<Vec<_>>(),
        });
        mon.shutdown();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if let Some(spoken) = args.run {
        kv_core::grounding::browser_bridge::ensure_started();
        let backend = Arc::new(PlatformBackend::new(None));
        let (engine, sys_audio_guard) = attach_system_audio(DesktopEngine::new(backend, cfg.clone()), &cfg);
        let engine = Arc::new(engine);
        if args.warm {
            let _ = engine.warm().await;
        }
        let outcome = engine.run(&spoken).await;
        if let Some(m) = sys_audio_guard {
            m.shutdown();
        }
        if outcome.error.is_none() && !outcome.cancelled && !outcome.steps.is_empty() {
            let rec = kv_core::routine::LastRunRecord {
                spoken: spoken.clone(),
                reply: outcome.reply.clone(),
                steps: outcome.steps.clone(),
                touched_files: Vec::new(),
                urls: Vec::new(),
                ok: true,
            };
            let _ = kv_core::routine::save_last_run(&rec);
        }
        println!("{}", serde_json::to_string_pretty(&outcome)?);
        if outcome.error.is_some() {
            std::process::exit(1);
        }
        return Ok(());
    }

    if args.mcp {
        kv_core::grounding::browser_bridge::ensure_started();
        #[cfg(target_os = "linux")]
        let _reaper = spawn_linux_reaper();
        let mcp_cfg = configure_automation_mode(cfg);
        let headless = std::env::var("DIVE_HUD").as_deref() == Ok("0") || args.headless;
        let takeover = std::env::var("DIVE_TAKEOVER").as_deref() != Ok("0");
        let (sig_tx, sig_rx) = mpsc::unbounded_channel();
        let hud = HudHandle::start(headless, takeover, sig_tx);
        hud.set_sound_enabled(kv_audio::is_sound_enabled());
        let backend: Arc<dyn DesktopBackend> = Arc::new(PlatformBackend::new(Some(hud.clone())));
        let (engine, _sys_audio_guard) =
            attach_system_audio(DesktopEngine::new(backend.clone(), mcp_cfg.clone()), &mcp_cfg);
        let engine = Arc::new(engine);
        return run_mcp_mode(engine, backend, mcp_cfg, hud, sig_rx).await;
    }

    if args.eval_server {
        kv_core::grounding::browser_bridge::ensure_started();
        let eval_cfg = configure_automation_mode(cfg);
        let confirm_state = Arc::new(Mutex::new(EvalConfirmState::default()));
        let want_hud = std::env::var("DIVE_HUD").as_deref() == Ok("1") || args.hud;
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
        let (engine, sys_audio_guard) =
            attach_system_audio(DesktopEngine::new(backend, eval_cfg.clone()), &eval_cfg);
        let engine = Arc::new(engine);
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
        if let Some(m) = sys_audio_guard {
            m.shutdown();
        }
        if let Some(t) = sig_task {
            t.abort();
        }
        if let Some(h) = hud_opt {
            h.close();
        }
        return res;
    }

    if let Some(wav_path) = args.omni_duplex_wav {
        let backend: Option<Arc<dyn DesktopBackend>> = if args.headless {
            None
        } else {
            Some(Arc::new(PlatformBackend::new(None)))
        };
        let barge_after = std::env::var("DIVE_OMNI_BARGE_AFTER_UNIT")
            .ok()
            .and_then(|v| v.parse::<usize>().ok());
        let report = run_omni_duplex_wav_probe(&wav_path, backend, args.headless, barge_after).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if args.omni_duplex {
        kv_core::grounding::browser_bridge::ensure_started();
        #[cfg(target_os = "linux")]
        let _reaper = spawn_linux_reaper();
        let headless = std::env::var("DIVE_HUD").as_deref() == Ok("0") || args.headless;
        let cfg = configure_interactive_mode(cfg);
        let backend: Arc<dyn DesktopBackend> = Arc::new(PlatformBackend::new(None));
        let engine = Arc::new(DesktopEngine::new(backend.clone(), cfg));
        return run_omni_duplex_mode(engine, backend, headless, prefs.input_device.clone()).await;
    }

    if args.chat {
        kv_core::grounding::browser_bridge::ensure_started();
        #[cfg(target_os = "linux")]
        let _reaper = spawn_linux_reaper();
        let headless = std::env::var("DIVE_HUD").as_deref() == Ok("0") || args.headless;
        let takeover = std::env::var("DIVE_TAKEOVER").as_deref() != Ok("0");
        let cfg = configure_interactive_mode(cfg);
        let (sig_tx, sig_rx) = mpsc::unbounded_channel();
        let hud = HudHandle::start(headless, takeover, sig_tx);
        hud.set_sound_enabled(kv_audio::is_sound_enabled());
        let backend = Arc::new(PlatformBackend::new(Some(hud.clone())));
        let sink = make_activity_sink(hud.clone());
        let kv_sink = make_kv_metrics_sink(hud.clone());
        let (engine, _sys_audio_guard) = attach_system_audio(
            DesktopEngine::new(backend, cfg.clone())
                .with_activity_sink(sink)
                .with_kv_metrics_sink(kv_sink),
            &cfg,
        );
        let engine = Arc::new(engine);
        wire_worker_completion_sink(&engine, hud.clone()).await;
        return run_chat_mode(engine, hud, sig_rx, prefs).await;
    }

    // Default interactive full-duplex voice mode (`--mic`), falling back cleanly to
    // Spotlight text-only mode if local voice assets or microphones are absent.
    kv_core::grounding::browser_bridge::ensure_started();
    let _instance_lock = if std::env::var("DIVE_NO_LOCK").as_deref() != Ok("1") {
        #[cfg(target_os = "linux")]
        {
            Some(kv_linux::InstanceLock::acquire_default()?)
        }
        #[cfg(target_os = "macos")]
        {
            Some(mac::InstanceLock::acquire_default()?)
        }
        #[cfg(target_os = "windows")]
        {
            Some(kv_win::InstanceLock::acquire_default()?)
        }
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let _reaper = spawn_linux_reaper();
    let headless = std::env::var("DIVE_HUD").as_deref() == Ok("0") || args.headless;
    let takeover = std::env::var("DIVE_TAKEOVER").as_deref() != Ok("0");
    let cfg = configure_interactive_mode(cfg);
    let (sig_tx, sig_rx) = mpsc::unbounded_channel();
    let hud = HudHandle::start(headless, takeover, sig_tx);
    hud.set_sound_enabled(kv_audio::is_sound_enabled());
    let backend = Arc::new(PlatformBackend::new(Some(hud.clone())));
    let sink = make_activity_sink(hud.clone());
    let kv_sink = make_kv_metrics_sink(hud.clone());
    let (engine, _sys_audio_guard) = attach_system_audio(
        DesktopEngine::new(backend, cfg.clone())
            .with_activity_sink(sink)
            .with_kv_metrics_sink(kv_sink),
        &cfg,
    );
    let engine = Arc::new(engine);
    wire_worker_completion_sink(&engine, hud.clone()).await;

    run_mic_mode(engine, hud, sig_rx, prefs).await
}

struct KvSystemAudioAdapter {
    monitor: Arc<kv_audio::SystemAudioMonitor>,
}

#[async_trait::async_trait]
impl kv_core::types::SystemAudioProvider for KvSystemAudioAdapter {
    fn is_active(&self) -> bool {
        self.monitor.is_active()
    }

    fn backend_name(&self) -> &str {
        self.monitor.backend_name()
    }

    fn poll_transcripts_since(&self, last_seq: u64) -> Vec<kv_core::types::SystemAudioTranscript> {
        let now = std::time::Instant::now();
        self.monitor
            .poll_transcripts_since(last_seq)
            .into_iter()
            .map(|s| kv_core::types::SystemAudioTranscript {
                seq: s.seq,
                age_ms: now.saturating_duration_since(s.ended_at).as_millis() as u64,
                duration_ms: s.duration_ms,
                text: s.text,
            })
            .collect()
    }

    async fn listen(
        &self,
        duration_ms: u64,
        recall_secs: u64,
        include_wav: bool,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<kv_core::types::SystemAudioListenResult> {
        let snap = self
            .monitor
            .listen(duration_ms, recall_secs, include_wav, cancel)
            .await;
        let now = std::time::Instant::now();
        Ok(kv_core::types::SystemAudioListenResult {
            active: snap.active,
            backend: snap.backend,
            is_playing: snap.is_playing,
            listened_ms: snap.listened_ms,
            peak_rms: snap.peak_rms,
            segments: snap
                .segments
                .into_iter()
                .map(|s| kv_core::types::SystemAudioTranscript {
                    seq: s.seq,
                    age_ms: now.saturating_duration_since(s.ended_at).as_millis() as u64,
                    duration_ms: s.duration_ms,
                    text: s.text,
                })
                .collect(),
            wav_base64: snap.wav_base64,
        })
    }
}

fn attach_system_audio(
    engine: DesktopEngine,
    cfg: &EngineConfig,
) -> (DesktopEngine, Option<Arc<kv_audio::SystemAudioMonitor>>) {
    if !cfg.system_audio_enabled {
        return (engine, None);
    }
    let mon = kv_audio::SystemAudioMonitor::start(kv_audio::SystemAudioConfig::from_audio_dir(
        find_audio_dir(),
    ));
    let adapter: Arc<dyn kv_core::types::SystemAudioProvider> = Arc::new(KvSystemAudioAdapter {
        monitor: mon.clone(),
    });
    (engine.with_system_audio(adapter), Some(mon))
}

#[cfg(target_os = "linux")]
fn spawn_linux_reaper() -> Option<kv_linux::InputReaperGuard> {
    if std::env::var("DIVE_NO_REAPER").as_deref() != Ok("1") {
        kv_linux::InputReaperGuard::spawn_current_exe().ok()
    } else {
        None
    }
}

fn configure_automation_mode(mut cfg: EngineConfig) -> EngineConfig {
    cfg.allow_apps = true;
    cfg.allow_system_input = true;
    let env_not_zero = |k: &str| std::env::var(k).map(|v| v != "0").unwrap_or(true);
    cfg.folder_actions = env_not_zero("DIVE_FILES");
    cfg.overlay_actions = env_not_zero("DIVE_OVERLAY");
    cfg.shell_actions = env_not_zero("DIVE_SHELL");
    let worker_on = std::env::var("DIVE_WORKER").as_deref() == Ok("1");
    let worker_off = std::env::var("DIVE_WORKER").as_deref() == Ok("0");
    if worker_off || (!cfg.shell_actions && !worker_on) {
        cfg.worker = None;
    }
    cfg.confirm_destructive = std::env::var("DIVE_CONFIRM_GATE")
        .map(|v| v == "1")
        .unwrap_or(false);
    cfg
}

fn configure_interactive_mode(cfg: EngineConfig) -> EngineConfig {
    let async_w = std::env::var("DIVE_ASYNC_WORKER")
        .map(|v| v != "0")
        .unwrap_or(true);
    let mut cfg = cfg.with_async_worker(async_w);
    if let Some(show_term) = worker_terminal_env_override() {
        cfg = cfg.with_worker_terminal(show_term);
    }
    cfg
}
