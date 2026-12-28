//! First-run onboarding (`kv-dive init`) and full environment diagnostics (`kv-dive doctor`).

use anyhow::Result;
use kv_audio::asr::{find_sensevoice_assets, has_qwen_asr_assets};
use kv_audio::capture::list_inputs;
use kv_audio::vad::{find_sherpa_lib, SherpaLib};
use kv_client::KvMemClient;
use kv_core::config::RuntimeConfigSnapshot;
use kv_core::prefs::{default_user_settings_path, load_preferences, write_default_settings};
use kv_core::runtime::trace::resolve_trace_path;
use kv_core::types::EngineConfig;
use serde::Serialize;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    pub id: String,
    pub status: String, // "ok" | "warn" | "fail"
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub version: String,
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
    pub config: RuntimeConfigSnapshot,
}

pub async fn run_init(
    yes: bool,
    force: bool,
    custom_path: Option<PathBuf>,
    audio_dir: &Path,
    cfg: &EngineConfig,
) -> Result<()> {
    let settings_path = custom_path.unwrap_or_else(default_user_settings_path);
    println!("KV-Dive v{} — First-Run Setup Wizard", env!("CARGO_PKG_VERSION"));
    println!("  Settings path : {}", settings_path.display());

    let should_write = if settings_path.is_file() && !force {
        println!("  [OK] Settings file already exists (pass --force to overwrite).");
        false
    } else if yes {
        true
    } else {
        print!("  Create settings file with desktop automation enabled? [Y/n]: ");
        io::stdout().flush()?;
        let mut ans = String::new();
        io::stdin().read_line(&mut ans)?;
        let t = ans.trim().to_ascii_lowercase();
        t.is_empty() || t == "y" || t == "yes"
    };

    if should_write {
        write_default_settings(&settings_path, true, true)?;
        println!("  [CREATED] {}", settings_path.display());
    }

    // Ensure default workspace directory exists
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let ws = PathBuf::from(home).join("KV-Dive-Workspace");
        if !ws.exists() {
            let _ = std::fs::create_dir_all(&ws);
            println!("  [CREATED] Workspace directory: {}", ws.display());
        } else {
            println!("  [OK] Workspace directory: {}", ws.display());
        }
    }

    // Probe LLM endpoint
    let kv = KvMemClient::new_with_api_mode(&cfg.kvmem_url, true, false, cfg.api_mode)
        .with_api_key(cfg.api_key.clone());
    if kv.probe_health(Duration::from_secs(2)).await.unwrap_or(false) {
        let caps = kv.probe_capabilities().await;
        if caps.has_codesign() {
            println!(
                "  [OK] LLM endpoint ({}) reachable — KVMem Full-Duplex Co-Design v{} active!",
                cfg.kvmem_url, caps.codesign_version
            );
        } else {
            println!(
                "  [OK] LLM endpoint ({}) reachable ({} mode).",
                cfg.kvmem_url,
                cfg.api_mode.display_label()
            );
        }
    } else {
        println!(
            "  [WARN] LLM endpoint ({} · {}) is not reachable yet.",
            cfg.kvmem_url,
            cfg.api_mode.display_label()
        );
        println!("         Start local KVMem or configure DIVE_KVMEM_URL / KVMEM_URL + DIVE_API_MODE (openai_compatible / openai_responses / anthropic_messages).");
    }

    // Check optional local voice assets
    let silero_ok = audio_dir.join("silero_vad.onnx").is_file();
    let sherpa_ok = find_sherpa_lib(audio_dir).is_some();
    let sv_ok = find_sensevoice_assets(audio_dir).is_some();
    let qwen_ok = has_qwen_asr_assets(audio_dir);
    if silero_ok && sherpa_ok && (sv_ok || qwen_ok) {
        println!(
            "  [OK] Voice assets ready under {} — run `kv-dive --mic` to start voice mode!",
            audio_dir.display()
        );
    } else {
        println!(
            "  [INFO] Optional voice assets not yet complete under {}:",
            audio_dir.display()
        );
        println!("         - Text chat works immediately:  kv-dive --chat");
        println!("         - MCP server works immediately: kv-dive --mcp");
        #[cfg(windows)]
        println!("         - For voice (`--mic`), run: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\\setup-win.ps1 (add -UseMirror in CN)");
        #[cfg(not(windows))]
        println!("         - For voice (`--mic`), place silero_vad.onnx, sherpa-onnx C-API, and SenseVoice-Small ONNX in {}", audio_dir.display());
    }
    println!("\nNext step: run `kv-dive doctor` to inspect all runtime checks.");
    Ok(())
}

pub async fn run_doctor(cfg: &EngineConfig, audio_dir: &Path, json_out: bool) -> Result<()> {
    let mut checks = Vec::new();
    let prefs = load_preferences(None);
    let snap = RuntimeConfigSnapshot::from_engine_config(cfg);

    // 1. Platform display
    #[cfg(target_os = "linux")]
    {
        if kv_linux::x11_available() {
            checks.push(DoctorCheck {
                id: "display".into(),
                status: "ok".into(),
                summary: format!(
                    "Linux X11 display reachable (DISPLAY={})",
                    std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into())
                ),
                fix: None,
            });
        } else {
            checks.push(DoctorCheck {
                id: "display".into(),
                status: "fail".into(),
                summary: "Linux X11 display unreachable".into(),
                fix: Some("Export DISPLAY (e.g. `export DISPLAY=:1` or `:0`) and valid XAUTHORITY inside an X11 session".into()),
            });
        }
    }
    #[cfg(windows)]
    {
        checks.push(DoctorCheck {
            id: "display".into(),
            status: "ok".into(),
            summary: "Windows Win32/COM/UIA backend available".into(),
            fix: None,
        });
    }

    // 2. Permissions & settings.json
    if let Some((ref bad_path, ref err)) = prefs.parse_error {
        checks.push(DoctorCheck {
            id: "permissions".into(),
            status: "fail".into(),
            summary: format!(
                "Settings file {} failed to parse as JSON: {}",
                bad_path.display(),
                err
            ),
            fix: Some(format!(
                "Fix the JSON syntax error in {} or run `kv-dive init --yes --force` to regenerate defaults",
                bad_path.display()
            )),
        });
    } else if prefs.source_path.is_some() && cfg.allow_apps && cfg.allow_system_input {
        checks.push(DoctorCheck {
            id: "permissions".into(),
            status: "ok".into(),
            summary: format!(
                "allowDesktopApps=true, allowSystemInput=true ({})",
                prefs.source_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
            ),
            fix: None,
        });
    } else {
        checks.push(DoctorCheck {
            id: "permissions".into(),
            status: "warn".into(),
            summary: format!(
                "allowDesktopApps={}, allowSystemInput={} (source={:?})",
                cfg.allow_apps, cfg.allow_system_input, prefs.source_path
            ),
            fix: Some("Run `kv-dive init --yes` to generate settings.json with desktop automation permissions".into()),
        });
    }

    // 3. LLM endpoint & vision
    let kv = KvMemClient::new_with_api_mode(&cfg.kvmem_url, true, false, cfg.api_mode)
        .with_api_key(cfg.api_key.clone());
    if kv.probe_health(Duration::from_secs(3)).await.unwrap_or(false) {
        let caps = kv.probe_capabilities().await;
        let vis_ok = caps.vision_supported();
        checks.push(DoctorCheck {
            id: "llm_endpoint".into(),
            status: if vis_ok { "ok".into() } else { "warn".into() },
            summary: format!(
                "{} reachable (api_mode={}, codesign=v{}, prefill_only={}, interrupt={}, vision_preencode={}, vision={})",
                cfg.kvmem_url,
                cfg.api_mode.as_str(),
                caps.codesign_version,
                caps.prefill_only,
                caps.server_interrupt,
                caps.vision_preencode,
                vis_ok
            ),
            fix: if vis_ok {
                None
            } else {
                Some("Enable multimodal vision (--vision-worker + --mmproj) for visual/canvas grounding".into())
            },
        });
    } else {
        checks.push(DoctorCheck {
            id: "llm_endpoint".into(),
            status: "fail".into(),
            summary: format!(
                "LLM endpoint {} unreachable (api_mode={})",
                cfg.kvmem_url,
                cfg.api_mode.as_str()
            ),
            fix: Some("Start local KVMem on 127.0.0.1:18200 or configure DIVE_KVMEM_URL / KVMEM_URL, DIVE_API_MODE, and API key".into()),
        });
    }

    // 4. Audio / VAD / ASR
    let silero_ok = audio_dir.join("silero_vad.onnx").is_file();
    let lib_path = find_sherpa_lib(audio_dir);
    let sherpa_ver = lib_path
        .as_deref()
        .and_then(|p| SherpaLib::load(p).ok())
        .map(|l| l.version().to_string())
        .unwrap_or_default();
    let sv_ok = find_sensevoice_assets(audio_dir).is_some();
    let qwen_ok = has_qwen_asr_assets(audio_dir);
    let inputs_cnt = list_inputs().map(|v| v.len()).unwrap_or(0);
    if silero_ok && lib_path.is_some() && (sv_ok || qwen_ok) {
        checks.push(DoctorCheck {
            id: "audio_pipeline".into(),
            status: "ok".into(),
            summary: format!(
                "VAD=OK, sherpa-onnx={}, sensevoice={}, qwen3={}, mic_inputs={}",
                if sherpa_ver.is_empty() { "OK" } else { sherpa_ver.as_str() },
                sv_ok,
                qwen_ok,
                inputs_cnt
            ),
            fix: None,
        });
    } else {
        checks.push(DoctorCheck {
            id: "audio_pipeline".into(),
            status: "warn".into(),
            summary: format!(
                "Incomplete voice assets in {} (silero={}, sherpa={}, sensevoice={}, qwen3={}, mic_inputs={})",
                audio_dir.display(),
                silero_ok,
                lib_path.is_some(),
                sv_ok,
                qwen_ok,
                inputs_cnt
            ),
            fix: Some("Place silero_vad.onnx, sherpa-onnx C-API, and SenseVoice-Small ONNX in DIVE_AUDIO_DIR (optional for --chat/--mcp)".into()),
        });
    }

    // 5. Trace storage
    if let Some(tp) = resolve_trace_path() {
        let bytes = std::fs::metadata(&tp).map(|m| m.len()).unwrap_or(0);
        checks.push(DoctorCheck {
            id: "trace_log".into(),
            status: "ok".into(),
            summary: format!("JSONL trace active at {} ({} bytes)", tp.display(), bytes),
            fix: None,
        });
    } else {
        checks.push(DoctorCheck {
            id: "trace_log".into(),
            status: "ok".into(),
            summary: "JSONL trace disabled (DIVE_TRACE=0)".into(),
            fix: None,
        });
    }

    // 6. Slow-brain worker
    if let Some(ref w) = cfg.worker {
        let expanded = if let Some(rest) = w.cmd.strip_prefix("~/").or_else(|| w.cmd.strip_prefix("~\\")) {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(rest))
                .unwrap_or_else(|| PathBuf::from(&w.cmd))
        } else {
            PathBuf::from(&w.cmd)
        };
        let exists = expanded.is_file() || !w.cmd.contains(std::path::MAIN_SEPARATOR);
        checks.push(DoctorCheck {
            id: "slow_brain_worker".into(),
            status: if exists { "ok".into() } else { "warn".into() },
            summary: format!("Configured: {} (timeout={}s, proxy_port={:?})", w.cmd, w.timeout_sec, w.proxy_port),
            fix: if exists {
                None
            } else {
                Some(format!("Verify worker binary path '{}' in settings.json", w.cmd))
            },
        });
    } else {
        checks.push(DoctorCheck {
            id: "slow_brain_worker".into(),
            status: "ok".into(),
            summary: "Not configured (optional; fast-brain & local tools handle desktop tasks)".into(),
            fix: None,
        });
    }

    // 7. Config validation warnings
    if snap.warnings.is_empty() {
        checks.push(DoctorCheck {
            id: "config_validation".into(),
            status: "ok".into(),
            summary: "All environment variables & bounds valid".into(),
            fix: None,
        });
    } else {
        checks.push(DoctorCheck {
            id: "config_validation".into(),
            status: "warn".into(),
            summary: snap.warnings.join("; "),
            fix: Some("Inspect `kv-dive --dump-config` and adjust out-of-range environment variables".into()),
        });
    }

    let overall_ok = checks.iter().all(|c| c.status != "fail");
    let report = DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        ok: overall_ok,
        checks,
        config: snap,
    };

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("KV-Dive Doctor (v{})", report.version);
        for c in &report.checks {
            let tag = match c.status.as_str() {
                "ok" => "OK  ",
                "warn" => "WARN",
                _ => "FAIL",
            };
            println!("  [{}] {:18} {}", tag, c.id, c.summary);
            if let Some(ref fix) = c.fix {
                println!("         -> Fix: {}", fix);
            }
        }
        println!(
            "\nOverall: {}",
            if report.ok {
                "READY"
            } else {
                "ACTION REQUIRED (fix FAIL items above)"
            }
        );
    }
    if !report.ok {
        std::process::exit(1);
    }
    Ok(())
}
