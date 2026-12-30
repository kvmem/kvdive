//! First-run onboarding (`kv-dive init`) and full environment diagnostics (`kv-dive doctor`).

use anyhow::{anyhow, Result};
use crate::cli::modes::platform_protect_secret;
use kv_audio::asr::{find_sensevoice_assets, has_qwen_asr_assets};
use kv_audio::capture::list_inputs;
use kv_audio::vad::{find_sherpa_lib, SherpaLib};
use kv_client::{
    find_provider_preset, infer_provider_preset, KvMemClient, LlmApiMode, ProviderPreset,
    PROVIDER_PRESETS,
};
use kv_core::config::RuntimeConfigSnapshot;
use kv_core::planner::worker_adapter::{
    detect_installed_workers, probe_local_capabilities, resolve_adapter_kind, worker_preset_config,
};
use kv_core::prefs::{
    default_user_settings_path, load_preferences, save_preferences_patch, write_default_settings,
    PreferencesPatch,
};
use kv_core::runtime::trace::resolve_trace_path;
use kv_core::types::{EngineConfig, WorkerAdapterKind, WorkerConfig};
use serde::Serialize;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct InitOptions {
    pub yes: bool,
    pub force: bool,
    pub settings_path: Option<PathBuf>,
    pub preset: Option<String>,
    pub url: Option<String>,
    pub model: Option<String>,
    pub api_mode: Option<String>,
    pub api_key: Option<String>,
    pub worker: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedInitConfig {
    pub preset_id: Option<&'static str>,
    pub url: String,
    pub api_mode: LlmApiMode,
    pub model: String,
    pub api_key: Option<String>,
    pub worker_preset: Option<WorkerAdapterKind>,
}

pub(crate) fn resolve_init_provider_non_interactive(
    opts: &InitOptions,
    fallback_cfg: &EngineConfig,
) -> Result<ResolvedInitConfig> {
    let preset: Option<&'static ProviderPreset> = match opts.preset.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(find_provider_preset(raw).ok_or_else(|| {
            let valid: Vec<&str> = PROVIDER_PRESETS.iter().map(|p| p.id).collect();
            anyhow!(
                "Unknown provider preset '{}'. Available presets: {}",
                raw,
                valid.join(", ")
            )
        })?),
        _ => None,
    };

    let url = opts
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .or_else(|| preset.map(|p| p.default_url.to_string()))
        .unwrap_or_else(|| fallback_cfg.kvmem_url.clone());

    let api_mode = match opts.api_mode.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => LlmApiMode::parse_strict(raw).ok_or_else(|| {
            anyhow!(
                "Unknown --api-mode '{}'. Expected: openai_compatible, openai_responses, or anthropic_messages",
                raw
            )
        })?,
        None => preset.map(|p| p.api_mode).unwrap_or(fallback_cfg.api_mode),
    };

    let model = opts
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| preset.map(|p| p.default_model.to_string()))
        .unwrap_or_else(|| fallback_cfg.model.clone());

    let explicit_key = opts
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let env_key = preset
        .and_then(|p| p.api_key_env)
        .and_then(|env_k| std::env::var(env_k).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let worker_preset = match opts.worker.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(WorkerAdapterKind::parse_strict(raw).ok_or_else(|| {
            anyhow!(
                "Unknown --worker adapter '{}'. Expected: claude-code, codex, opencode, dsh, or generic",
                raw
            )
        })?),
        None => None,
    };

    Ok(ResolvedInitConfig {
        preset_id: preset.map(|p| p.id),
        url,
        api_mode,
        model,
        api_key: explicit_key.or(env_key),
        worker_preset,
    })
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{}", prompt);
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

pub(crate) fn apply_init_to_settings_file(
    settings_path: &Path,
    resolved: &ResolvedInitConfig,
    force: bool,
    has_provider_override: bool,
) -> Result<bool> {
    let existed = settings_path.is_file();
    if !existed || force {
        write_default_settings(settings_path, true, true)?;
    } else if !has_provider_override {
        return Ok(false);
    }

    let protected_key = match resolved.api_key.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(Some(platform_protect_secret(raw)?)),
        _ => None,
    };

    let worker_cfg: Option<WorkerConfig> = resolved
        .worker_preset
        .map(|kind| worker_preset_config(kind, None));

    save_preferences_patch(
        settings_path,
        &PreferencesPatch {
            confirm_destructive: Some(true),
            kvmem_url: Some(resolved.url.clone()),
            api_mode: Some(resolved.api_mode.as_str().to_string()),
            model: Some(resolved.model.clone()),
            api_key: protected_key,
            worker: worker_cfg,
            ..Default::default()
        },
    )?;
    Ok(true)
}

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
    opts: InitOptions,
    audio_dir: &Path,
    cfg: &EngineConfig,
) -> Result<()> {
    let settings_path = opts
        .settings_path
        .clone()
        .unwrap_or_else(default_user_settings_path);
    println!("KV-Dive v{} — First-Run Setup Wizard", env!("CARGO_PKG_VERSION"));
    println!("  Settings path : {}", settings_path.display());

    let explicit_provider_flags = opts.preset.is_some()
        || opts.url.is_some()
        || opts.model.is_some()
        || opts.api_mode.is_some()
        || opts.api_key.is_some()
        || opts.worker.is_some();

    let interactive = !opts.yes && !explicit_provider_flags && io::stdin().is_terminal();

    let mut resolved = resolve_init_provider_non_interactive(&opts, cfg)?;
    let mut should_apply = true;

    if interactive {
        println!("\n  Choose a multimodal model backend (zero-GPU cloud APIs or local engine):");
        for (idx, p) in PROVIDER_PRESETS.iter().enumerate() {
            let tag = if p.is_local { "Local" } else { "Cloud" };
            println!(
                "    [{}] {:<12} ({}) — {} [{}]",
                idx + 1,
                p.id,
                tag,
                p.display_name,
                p.default_model
            );
        }
        let choice = prompt_line(
            "\n  Select provider [1-8, preset name, or Enter to keep current/local default]: ",
        )?;
        let selected_preset = if choice.is_empty() {
            None
        } else if let Ok(n) = choice.parse::<usize>() {
            n.checked_sub(1).and_then(|i| PROVIDER_PRESETS.get(i))
        } else {
            find_provider_preset(&choice)
        };

        if let Some(p) = selected_preset {
            println!("  Selected: {} ({})", p.display_name, p.notes);
            let url_in = prompt_line(&format!("  Endpoint URL [{}]: ", p.default_url))?;
            let model_in = prompt_line(&format!("  Model ID [{}]: ", p.default_model))?;
            let mut key_val = None;
            if p.requires_api_key {
                let env_hint = p
                    .api_key_env
                    .and_then(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()).map(|v| (k, v)));
                if let Some((env_name, env_secret)) = env_hint {
                    let ans = prompt_line(&format!(
                        "  API Key [detected {}, press Enter to use it or paste another]: ",
                        env_name
                    ))?;
                    key_val = Some(if ans.is_empty() { env_secret } else { ans });
                } else {
                    let env_lbl = p.api_key_env.unwrap_or("KVMEM_API_KEY");
                    let ans = prompt_line(&format!(
                        "  API Key (leave empty to read {} at runtime): ",
                        env_lbl
                    ))?;
                    if !ans.is_empty() {
                        key_val = Some(ans);
                    }
                }
            }
            resolved = ResolvedInitConfig {
                preset_id: Some(p.id),
                url: if url_in.is_empty() {
                    p.default_url.to_string()
                } else {
                    url_in.trim_end_matches('/').to_string()
                },
                api_mode: p.api_mode,
                model: if model_in.is_empty() {
                    p.default_model.to_string()
                } else {
                    model_in
                },
                api_key: key_val,
                worker_preset: resolved.worker_preset,
            };
        } else if settings_path.is_file() && !opts.force {
            println!("  [OK] Keeping existing settings file (pass --force or --preset <id> to update).");
            should_apply = false;
        }
    }

    if should_apply {
        let wrote = apply_init_to_settings_file(
            &settings_path,
            &resolved,
            opts.force,
            explicit_provider_flags || resolved.preset_id.is_some(),
        )?;
        if wrote {
            let mode_lbl = resolved.api_mode.display_label();
            let preset_lbl = resolved.preset_id.unwrap_or("custom");
            println!(
                "  [SAVED] {} (preset={}, mode={}, model={})",
                settings_path.display(),
                preset_lbl,
                mode_lbl,
                resolved.model
            );
            if resolved.api_key.is_some() {
                #[cfg(windows)]
                println!("  [SEC]   API key encrypted with Windows DPAPI (CurrentUser).");
                #[cfg(unix)]
                println!("  [SEC]   Settings file restricted to mode 0600 (owner read/write only).");
            }
        } else {
            println!("  [OK] Settings file already exists (pass --force or --preset <id> to update).");
        }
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

    // Probe effective LLM endpoint (preferring newly configured provider when written)
    let probe_url = if should_apply {
        &resolved.url
    } else {
        &cfg.kvmem_url
    };
    let probe_mode = if should_apply {
        resolved.api_mode
    } else {
        cfg.api_mode
    };
    let probe_key = resolved.api_key.clone().or_else(|| cfg.api_key.clone());
    let kv = KvMemClient::new_with_api_mode(probe_url, true, false, probe_mode)
        .with_api_key(probe_key);
    if kv.probe_health(Duration::from_secs(3)).await.unwrap_or(false) {
        let caps = kv.probe_capabilities().await;
        if caps.has_codesign() {
            println!(
                "  [OK] LLM endpoint ({}) reachable — KVMem Full-Duplex Co-Design v{} active!",
                probe_url, caps.codesign_version
            );
        } else {
            println!(
                "  [OK] LLM endpoint ({}) reachable ({} mode).",
                probe_url,
                probe_mode.display_label()
            );
        }
    } else {
        println!(
            "  [WARN] LLM endpoint ({} · {}) is not reachable yet.",
            probe_url,
            probe_mode.display_label()
        );
        println!("         Tip: run `kv-dive init --preset openai` / `anthropic` / `dashscope` / `ollama` for zero-GPU or local setup.");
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
        println!("         - Spotlight / chat works now:   kv-dive --chat");
        println!("         - MCP server works now:         kv-dive mcp-config --client claude-code");
        #[cfg(windows)]
        println!("         - For voice (`--mic`), run:     powershell -NoProfile -ExecutionPolicy Bypass -File scripts\\setup-win.ps1 (add -UseMirror in CN)");
        #[cfg(not(windows))]
        println!("         - For voice (`--mic`), run:     bash scripts/setup-linux.sh (add --mirror in CN; assets saved under {})", audio_dir.display());
    }
    println!("\nNext steps:");
    println!("  1. Verify everything:  kv-dive doctor");
    println!("  2. Mount as MCP tool:  kv-dive mcp-config --client claude-code");
    Ok(())
}

/// Build a redacted, copy-pasteable stdio MCP configuration object for external MCP hosts.
pub(crate) fn build_mcp_config_value(exe_path: &str, cfg: &EngineConfig) -> serde_json::Value {
    let mut env = serde_json::Map::new();
    env.insert("KVMEM_URL".into(), serde_json::json!(cfg.kvmem_url));
    env.insert("KVMEM_MODEL".into(), serde_json::json!(cfg.model));
    if cfg.api_mode != LlmApiMode::OpenAiCompatible {
        env.insert(
            "DIVE_API_MODE".into(),
            serde_json::json!(cfg.api_mode.as_str()),
        );
    }
    if !is_loopback_endpoint_url(&cfg.kvmem_url) {
        let key_var = infer_provider_preset(&cfg.kvmem_url, cfg.api_mode)
            .and_then(|p| p.api_key_env)
            .unwrap_or("KVMEM_API_KEY");
        env.insert(
            "KVMEM_API_KEY".into(),
            serde_json::json!(format!("${{{}}}", key_var)),
        );
    }
    env.insert("DIVE_CONFIRM_GATE".into(), serde_json::json!("1"));

    serde_json::json!({
        "mcpServers": {
            "kv-dive": {
                "command": exe_path,
                "args": ["--mcp"],
                "env": env
            }
        }
    })
}

pub fn run_mcp_config(client: &str, cfg: &EngineConfig) -> Result<()> {
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "kv-dive".to_string());
    let json_cfg = build_mcp_config_value(&exe, cfg);
    let norm = client.trim().to_ascii_lowercase();

    match norm.as_str() {
        "claude-code" | "claude" => {
            println!("# 1. Quick CLI registration for Claude Code:");
            println!(
                "claude mcp add kv-dive -e KVMEM_URL={} -e KVMEM_MODEL={} -e DIVE_CONFIRM_GATE=1 -- \"{}\" --mcp",
                cfg.kvmem_url, cfg.model, exe
            );
            println!("\n# 2. Or add to ~/.claude.json / .mcp.json:");
            println!("{}", serde_json::to_string_pretty(&json_cfg)?);
        }
        "codex" => {
            println!("# 1. Quick CLI registration for Codex CLI:");
            println!("codex mcp add kv-dive -- \"{}\" --mcp", exe);
            println!("\n# 2. Or add to ~/.codex/config.toml:");
            println!("[mcp_servers.kv-dive]");
            println!("command = {:?}", exe);
            println!("args = [\"--mcp\"]");
            println!("[mcp_servers.kv-dive.env]");
            println!("KVMEM_URL = {:?}", cfg.kvmem_url);
            println!("KVMEM_MODEL = {:?}", cfg.model);
            if cfg.api_mode != LlmApiMode::OpenAiCompatible {
                println!("DIVE_API_MODE = {:?}", cfg.api_mode.as_str());
            }
            println!("DIVE_CONFIRM_GATE = \"1\"");
        }
        "cursor" => {
            println!("# Add to ~/.cursor/mcp.json (or project .cursor/mcp.json):");
            println!("{}", serde_json::to_string_pretty(&json_cfg)?);
        }
        _ => {
            println!("{}", serde_json::to_string_pretty(&json_cfg)?);
        }
    }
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
    let provider_lbl = infer_provider_preset(&cfg.kvmem_url, cfg.api_mode)
        .map(|p| p.id)
        .unwrap_or("custom");
    let kv = KvMemClient::new_with_api_mode(&cfg.kvmem_url, true, false, cfg.api_mode)
        .with_api_key(cfg.api_key.clone());
    if kv.probe_health(Duration::from_secs(3)).await.unwrap_or(false) {
        let caps = kv.probe_capabilities().await;
        let vis_ok = caps.vision_supported();
        checks.push(DoctorCheck {
            id: "llm_endpoint".into(),
            status: if vis_ok { "ok".into() } else { "warn".into() },
            summary: format!(
                "{} reachable (provider={}, api_mode={}, model={}, codesign=v{}, prefill_only={}, interrupt={}, vision_preencode={}, vision={})",
                cfg.kvmem_url,
                provider_lbl,
                cfg.api_mode.as_str(),
                cfg.model,
                caps.codesign_version,
                caps.prefill_only,
                caps.server_interrupt,
                caps.vision_preencode,
                vis_ok
            ),
            fix: if vis_ok {
                None
            } else {
                Some("Enable multimodal vision (--vision-worker + --mmproj) or switch to a cloud vision preset via `kv-dive init --preset openai`".into())
            },
        });
    } else {
        checks.push(DoctorCheck {
            id: "llm_endpoint".into(),
            status: "fail".into(),
            summary: format!(
                "LLM endpoint {} unreachable (provider={}, api_mode={}, model={})",
                cfg.kvmem_url,
                provider_lbl,
                cfg.api_mode.as_str(),
                cfg.model
            ),
            fix: Some("Run `kv-dive init --preset openai` (or `anthropic` / `dashscope` / `ollama`) for zero-GPU cloud setup, or start local KVMem on 127.0.0.1:18200".into()),
        });
    }

    // 3b. Optional dual-model fast-tier endpoint probe (Issue #17)
    if cfg.tiered.is_dual_model_enabled() {
        let fast_url = cfg.tiered.effective_fast_url(&cfg.kvmem_url);
        let fast_model = cfg.tiered.effective_fast_model(&cfg.model);
        let fast_mode = cfg.tiered.effective_fast_api_mode(cfg.api_mode);
        let fast_key = cfg
            .tiered
            .effective_fast_api_key(&cfg.kvmem_url, cfg.api_key.as_deref());
        let fast_kv = KvMemClient::new_with_api_mode(fast_url, true, false, fast_mode)
            .with_api_key(fast_key);
        if fast_kv
            .probe_health(Duration::from_secs(3))
            .await
            .unwrap_or(false)
        {
            checks.push(DoctorCheck {
                id: "llm_fast_endpoint".into(),
                status: "ok".into(),
                summary: format!(
                    "Fast-tier endpoint {} reachable (api_mode={}, fast_model={}, tiered_thinking={})",
                    fast_url,
                    fast_mode.as_str(),
                    fast_model,
                    cfg.tiered.tiered_thinking
                ),
                fix: None,
            });
        } else {
            checks.push(DoctorCheck {
                id: "llm_fast_endpoint".into(),
                status: "warn".into(),
                summary: format!(
                    "Fast-tier endpoint {} unreachable (fast_model={}); runtime will fall back to primary strong model",
                    fast_url, fast_model
                ),
                fix: Some("Verify DIVE_FAST_URL / fastUrl is running or unset fastModel/fastUrl to use single-endpoint mode".into()),
            });
        }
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

    // 6. Slow-brain worker & installed CLI detection
    let detected_workers = detect_installed_workers();
    let local_caps = probe_local_capabilities();
    if let Some(ref w) = cfg.worker {
        let adapter_kind = resolve_adapter_kind(w);
        let expanded = if let Some(rest) = w.cmd.strip_prefix("~/").or_else(|| w.cmd.strip_prefix("~\\")) {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(rest))
                .unwrap_or_else(|| PathBuf::from(&w.cmd))
        } else {
            PathBuf::from(&w.cmd)
        };
        let on_path = detected_workers.iter().any(|d| d.binary == w.cmd);
        let exists = expanded.is_file() || on_path || !w.cmd.contains(std::path::MAIN_SEPARATOR);
        checks.push(DoctorCheck {
            id: "slow_brain_worker".into(),
            status: if exists { "ok".into() } else { "warn".into() },
            summary: format!(
                "Configured: {} (adapter={}, proxy={}, mcp_bridge={}, timeout={}s, proxy_port={:?}, local_tools=[{}])",
                w.cmd,
                adapter_kind.as_str(),
                w.use_kvmem_proxy.as_str(),
                w.enable_mcp_bridge.unwrap_or(true),
                w.timeout_sec,
                w.proxy_port,
                local_caps.tools.join(", ")
            ),
            fix: if exists {
                None
            } else {
                Some(format!("Verify worker binary path '{}' in settings.json", w.cmd))
            },
        });
    } else {
        let detected_summary = if detected_workers.is_empty() {
            "none found on PATH".to_string()
        } else {
            detected_workers
                .iter()
                .map(|d| format!("{} ({})", d.adapter.as_str(), d.binary))
                .collect::<Vec<_>>()
                .join(", ")
        };
        checks.push(DoctorCheck {
            id: "slow_brain_worker".into(),
            status: "ok".into(),
            summary: format!(
                "Not configured (optional; detected CLIs: {}; local_tools=[{}])",
                detected_summary,
                local_caps.tools.join(", ")
            ),
            fix: detected_workers.first().map(|d| {
                format!(
                    "Optional: enable {} as slow brain via `kv-dive init --worker {} --yes`",
                    d.adapter.as_str(),
                    d.adapter.as_str()
                )
            }),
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

    // 8. Local GPU VRAM / KVMem flagship & OS scheduler priority guard (Track B.3)
    checks.push(probe_local_flagship_health(cfg, &kv).await);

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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GpuVramInfo {
    pub name: String,
    pub total_mib: u64,
    pub free_mib: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LocalKvMemMetrics {
    pub context: Option<u64>,
    pub kvmem_budget: Option<u64>,
    pub vram_free_mib: Option<u64>,
    pub mtp_drafts: Option<u64>,
    pub vision_shm: bool,
    pub expert_slots: Option<u64>,
    pub experts_total: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LocalFlagshipProbe {
    pub is_local_endpoint: bool,
    pub is_windows: bool,
    pub gpu: Option<GpuVramInfo>,
    pub kvmem: Option<LocalKvMemMetrics>,
    pub low_priority_procs: Vec<(String, u32, i32)>,
}

pub(crate) fn is_loopback_endpoint_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .unwrap_or(&lower);
    let host = rest
        .split(['/', '?'])
        .next()
        .unwrap_or("")
        .split('@')
        .next_back()
        .unwrap_or("");
    if host.starts_with("[::1]") {
        return true;
    }
    let bare = host.split(':').next().unwrap_or("");
    bare == "127.0.0.1" || bare == "localhost" || bare == "::1" || bare.starts_with("127.")
}

pub(crate) fn parse_nvidia_smi_csv(raw: &str) -> Option<GpuVramInfo> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?;
    let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
    if parts.len() < 3 {
        return None;
    }
    let total_mib = parts[1].parse::<u64>().ok()?;
    let free_mib = parts[2].parse::<u64>().ok()?;
    Some(GpuVramInfo {
        name: parts[0].to_string(),
        total_mib,
        free_mib,
    })
}

pub(crate) fn parse_kvmem_metrics_json(raw: &str) -> Option<LocalKvMemMetrics> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let eng = val.get("engine")?;
    Some(LocalKvMemMetrics {
        context: eng.get("context").or_else(|| eng.get("max_context")).and_then(|v| v.as_u64()),
        kvmem_budget: eng.get("kvmem_budget").and_then(|v| v.as_u64()),
        vram_free_mib: eng.get("vram_free_mib").and_then(|v| v.as_u64()),
        mtp_drafts: eng.get("mtp_drafts").and_then(|v| v.as_u64()),
        vision_shm: eng.get("vision_shm").and_then(|v| v.as_u64()).unwrap_or(0) > 0,
        expert_slots: eng.get("expert_slots").and_then(|v| v.as_u64()),
        experts_total: eng.get("experts").and_then(|v| v.as_u64()),
    })
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_win_process_priority_lines(raw: &str) -> Vec<(String, u32, i32)> {
    let mut low = Vec::new();
    for line in raw.lines() {
        let parts: Vec<&str> = line.trim().split('|').collect();
        if parts.len() < 3 {
            continue;
        }
        if let (Ok(pid), Ok(base_prio)) = (parts[1].parse::<u32>(), parts[2].parse::<i32>()) {
            // Windows BasePriority <= 6 corresponds to BelowNormal (Task Scheduler Priority 7) or Idle,
            // which triggers aggressive Memory Manager paging on large local GGUFs.
            if base_prio <= 6 {
                low.push((parts[0].to_string(), pid, base_prio));
            }
        }
    }
    low
}

pub(crate) fn evaluate_local_flagship_health(probe: &LocalFlagshipProbe) -> DoctorCheck {
    if !probe.is_local_endpoint {
        return DoctorCheck {
            id: "local_gpu_kvmem".into(),
            status: "ok".into(),
            summary: "Remote/cloud LLM endpoint configured (local GPU VRAM guard skipped)".into(),
            fix: None,
        };
    }

    let mut summary_parts = Vec::new();
    if let Some(ref g) = probe.gpu {
        summary_parts.push(format!("GPU={} ({}/{} MiB free)", g.name, g.free_mib, g.total_mib));
    }
    if let Some(ref km) = probe.kvmem {
        let mut kv_bits = Vec::new();
        if let Some(ctx) = km.context {
            kv_bits.push(format!("ctx={}", ctx));
        }
        if let Some(b) = km.kvmem_budget {
            kv_bits.push(format!("budget={}", b));
        }
        if let Some(m) = km.mtp_drafts {
            kv_bits.push(format!("mtp={}", m));
        }
        kv_bits.push(format!("vision_shm={}", km.vision_shm));
        if let Some(vf) = km.vram_free_mib {
            kv_bits.push(format!("engine_free_vram={}MiB", vf));
        }
        summary_parts.push(format!("KVMem({})", kv_bits.join(", ")));
    }
    if summary_parts.is_empty() {
        summary_parts.push("Local endpoint (no nvidia-smi or /metrics telemetry detected)".into());
    }

    let mut warnings = Vec::new();
    let mut fixes = Vec::new();

    if !probe.low_priority_procs.is_empty() {
        let desc: Vec<String> = probe
            .low_priority_procs
            .iter()
            .map(|(n, pid, pr)| format!("{} (PID {}, BasePriority={})", n, pid, pr))
            .collect();
        warnings.push(format!(
            "Inference process running at BelowNormal/Idle priority: {}",
            desc.join(", ")
        ));
        fixes.push(
            "Windows Task Scheduler defaults to Priority 7 (BelowNormal) and causes heavy GGUF paging; set `New-ScheduledTaskSettingsSet -Priority 4` (Normal) or raise Process PriorityClass to Normal"
                .to_string(),
        );
    }

    let effective_free_vram = probe
        .gpu
        .as_ref()
        .map(|g| g.free_mib)
        .or_else(|| probe.kvmem.as_ref().and_then(|k| k.vram_free_mib));
    let total_vram = probe.gpu.as_ref().map(|g| g.total_mib);

    if let Some(free_mib) = effective_free_vram {
        let low_floor = if probe.is_windows { 400 } else { 200 };
        if free_mib < low_floor {
            warnings.push(format!(
                "Free VRAM critically low ({} MiB < {} MiB safety floor)",
                free_mib, low_floor
            ));
            fixes.push(
                "Reserve GPU headroom (`--vision-elastic --elastic-physical-reserve-mib 1024`), close extra GPU-heavy tabs, or switch to a cloud API endpoint"
                    .to_string(),
            );
        } else if probe.is_windows && total_vram.is_some_and(|t| t <= 8500) && free_mib < 900 {
            warnings.push(format!(
                "8 GB Windows WDDM VRAM headroom tight ({} MiB free < 900 MiB multi-window floor)",
                free_mib
            ));
            fixes.push(
                "Keep >= 1000 MiB free VRAM on 8 GB Windows laptops (`--vision-elastic --elastic-physical-reserve-mib 1024`) to prevent WDDM shared-memory decode slowdown"
                    .to_string(),
            );
        }
    }

    if warnings.is_empty() {
        DoctorCheck {
            id: "local_gpu_kvmem".into(),
            status: "ok".into(),
            summary: summary_parts.join(" · "),
            fix: None,
        }
    } else {
        DoctorCheck {
            id: "local_gpu_kvmem".into(),
            status: "warn".into(),
            summary: format!("{} — {}", summary_parts.join(" · "), warnings.join("; ")),
            fix: Some(fixes.join(" | ")),
        }
    }
}

async fn probe_local_flagship_health(cfg: &EngineConfig, kv: &KvMemClient) -> DoctorCheck {
    let is_local = is_loopback_endpoint_url(&cfg.kvmem_url);
    if !is_local {
        return evaluate_local_flagship_health(&LocalFlagshipProbe {
            is_local_endpoint: false,
            is_windows: cfg!(windows),
            ..Default::default()
        });
    }

    let gpu = tokio::task::spawn_blocking(|| {
        let out = std::process::Command::new("nvidia-smi")
            .args([
                "--query-gpu=name,memory.total,memory.free",
                "--format=csv,noheader,nounits",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_nvidia_smi_csv(&String::from_utf8_lossy(&out.stdout))
    })
    .await
    .ok()
    .flatten();

    let kvmem = kv
        .fetch_metrics_raw(Duration::from_secs(2))
        .await
        .and_then(|body| parse_kvmem_metrics_json(&body));

    #[cfg(windows)]
    let low_priority_procs = tokio::task::spawn_blocking(|| {
        let script = r#"Get-Process -Name strata-poly,llama-server -ErrorAction SilentlyContinue | ForEach-Object { "$($_.ProcessName)|$($_.Id)|$($_.BasePriority)" }"#;
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
            .ok();
        out.filter(|o| o.status.success())
            .map(|o| parse_win_process_priority_lines(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    #[cfg(not(windows))]
    let low_priority_procs = Vec::new();

    evaluate_local_flagship_health(&LocalFlagshipProbe {
        is_local_endpoint: true,
        is_windows: cfg!(windows),
        gpu,
        kvmem,
        low_priority_procs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvidia_smi_kvmem_metrics_and_win_priorities() {
        assert!(is_loopback_endpoint_url("http://127.0.0.1:18200/v1"));
        assert!(is_loopback_endpoint_url("http://localhost:18200"));
        assert!(!is_loopback_endpoint_url("https://api.openai.com/v1"));

        let g = parse_nvidia_smi_csv("NVIDIA GeForce RTX 5060 Laptop GPU, 8151, 1235\n")
            .expect("gpu parsed");
        assert_eq!(g.total_mib, 8151);
        assert_eq!(g.free_mib, 1235);

        let km = parse_kvmem_metrics_json(
            r#"{"engine":{"context":65536,"kvmem_budget":28672,"vram_free_mib":1120,"mtp_drafts":3,"vision_shm":1,"expert_slots":1323,"experts":1755}}"#,
        )
        .expect("metrics parsed");
        assert_eq!(km.context, Some(65536));
        assert_eq!(km.kvmem_budget, Some(28672));
        assert_eq!(km.mtp_drafts, Some(3));
        assert!(km.vision_shm);

        let low = parse_win_process_priority_lines("strata-poly|1234|6\nllama-server|5678|8\n");
        assert_eq!(low, vec![("strata-poly".into(), 1234, 6)]);
    }

    #[test]
    fn flagship_doctor_flags_below_normal_priority_and_wddm_vram_cliff() {
        // Healthy 8 GB Windows laptop with Priority=4 (Normal) and 1235 MiB free -> OK
        let ok = evaluate_local_flagship_health(&LocalFlagshipProbe {
            is_local_endpoint: true,
            is_windows: true,
            gpu: Some(GpuVramInfo {
                name: "RTX 5060 Laptop".into(),
                total_mib: 8151,
                free_mib: 1235,
            }),
            kvmem: Some(LocalKvMemMetrics {
                context: Some(65536),
                kvmem_budget: Some(28672),
                vram_free_mib: Some(1235),
                mtp_drafts: Some(3),
                vision_shm: true,
                ..Default::default()
            }),
            low_priority_procs: vec![],
        });
        assert_eq!(ok.status, "ok");

        // Tight 8 GB WDDM headroom + Task Scheduler Priority=7 (BasePriority=6) -> WARN with fixes
        let warn = evaluate_local_flagship_health(&LocalFlagshipProbe {
            is_local_endpoint: true,
            is_windows: true,
            gpu: Some(GpuVramInfo {
                name: "RTX 5060 Laptop".into(),
                total_mib: 8151,
                free_mib: 540,
            }),
            kvmem: None,
            low_priority_procs: vec![("strata-poly".into(), 4242, 6)],
        });
        assert_eq!(warn.status, "warn");
        let fix = warn.fix.as_deref().unwrap_or("");
        assert!(fix.contains("Priority 4"), "fix={}", fix);
        assert!(fix.contains("1024"), "fix={}", fix);

        // Remote cloud endpoint skips local GPU checks cleanly
        let cloud = evaluate_local_flagship_health(&LocalFlagshipProbe {
            is_local_endpoint: false,
            is_windows: true,
            ..Default::default()
        });
        assert_eq!(cloud.status, "ok");
    }

    #[test]
    fn init_preset_applies_settings_and_mcp_config_redacts_secrets() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "kv-init-preset-{}-{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("KV-Dive.settings.json");

        let opts = InitOptions {
            yes: true,
            force: false,
            settings_path: Some(path.clone()),
            preset: Some("dashscope".into()),
            url: None,
            model: None,
            api_mode: None,
            api_key: Some("test-placeholder-token".into()),
            worker: Some("claude-code".into()),
        };
        let fallback = EngineConfig::default();
        let resolved = resolve_init_provider_non_interactive(&opts, &fallback).unwrap();
        assert_eq!(resolved.preset_id, Some("dashscope"));
        assert_eq!(resolved.worker_preset, Some(WorkerAdapterKind::ClaudeCode));
        assert_eq!(
            resolved.url,
            "https://dashscope.aliyuncs.com/compatible-mode"
        );
        assert_eq!(resolved.model, "qwen-vl-max");
        assert_eq!(resolved.api_mode, LlmApiMode::OpenAiCompatible);

        assert!(apply_init_to_settings_file(&path, &resolved, false, true).unwrap());
        let loaded = load_preferences(Some(&dir));
        assert!(loaded.allow_apps && loaded.allow_system_input);
        assert_eq!(loaded.confirm_destructive, Some(true));
        let w = loaded.worker.expect("worker preset should be persisted");
        assert_eq!(w.cmd, "claude");
        assert_eq!(w.adapter, WorkerAdapterKind::ClaudeCode);
        assert_eq!(
            loaded.kvmem_url.as_deref(),
            Some("https://dashscope.aliyuncs.com/compatible-mode")
        );
        assert_eq!(loaded.model.as_deref(), Some("qwen-vl-max"));

        // Verify mcp-config uses env placeholder and never leaks raw api_key
        let cloud_cfg = EngineConfig {
            kvmem_url: "https://api.anthropic.com".into(),
            api_mode: LlmApiMode::AnthropicMessages,
            model: "claude-sonnet-4-20250514".into(),
            api_key: Some("secret-never-print".into()),
            ..Default::default()
        };
        let mcp_json = build_mcp_config_value("/usr/local/bin/kv-dive", &cloud_cfg);
        let serialized = mcp_json.to_string();
        assert!(!serialized.contains("secret-never-print"));
        assert_eq!(
            mcp_json["mcpServers"]["kv-dive"]["env"]["KVMEM_API_KEY"],
            "${ANTHROPIC_API_KEY}"
        );
        assert_eq!(
            mcp_json["mcpServers"]["kv-dive"]["env"]["DIVE_API_MODE"],
            "anthropic_messages"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
