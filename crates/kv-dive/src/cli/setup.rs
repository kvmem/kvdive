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
use kv_core::audit::{format_utc_iso8601, now_epoch_ms, AuditActionKind, AuditLogger, AuditOutcome};
use kv_core::config::RuntimeConfigSnapshot;
use kv_core::planner::worker_adapter::{
    adapter_capabilities, detect_installed_workers, probe_local_capabilities, resolve_adapter_kind,
    worker_preset_config,
};
use kv_core::prefs::{
    default_user_settings_path, load_preferences, save_preferences_patch, write_default_settings,
    PreferencesPatch,
};
use kv_core::runtime::trace::{
    default_trace_path_ignoring_disable, load_trace_records, resolve_trace_path, scrub_pii_text,
    TurnTraceRecord,
};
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
    pub asr_preset: Option<String>,
    pub asr_api_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedAsrPreset {
    pub id: &'static str,
    pub backend: &'static str,
    pub url: &'static str,
    pub model: &'static str,
    pub lang: &'static str,
    pub api_key_env: Option<&'static str>,
}

pub(crate) fn find_asr_preset(raw: &str) -> Option<ResolvedAsrPreset> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "minicpm-o" | "minicpm_o" | "minicpm" | "llama-omni" => Some(ResolvedAsrPreset {
            id: "minicpm-o",
            backend: "omni-chat",
            url: "http://127.0.0.1:18088",
            model: "minicpm-o-5.5",
            lang: "zh",
            api_key_env: None,
        }),
        "dashscope-omni" | "dashscope" | "qwen-omni" | "omni" => Some(ResolvedAsrPreset {
            id: "dashscope-omni",
            backend: "omni-chat",
            url: "https://dashscope.aliyuncs.com/compatible-mode",
            model: "qwen-omni-turbo",
            lang: "zh",
            api_key_env: Some("DASHSCOPE_API_KEY"),
        }),
        "siliconflow" | "silicon" => Some(ResolvedAsrPreset {
            id: "siliconflow",
            backend: "openai-audio",
            url: "https://api.siliconflow.cn",
            model: "FunAudioLLM/SenseVoiceSmall",
            lang: "zh",
            api_key_env: Some("SILICONFLOW_API_KEY"),
        }),
        "groq" | "groq-whisper" => Some(ResolvedAsrPreset {
            id: "groq",
            backend: "openai-audio",
            url: "https://api.groq.com/openai",
            model: "whisper-large-v3-turbo",
            lang: "auto",
            api_key_env: Some("GROQ_API_KEY"),
        }),
        "openai-whisper" | "openai" | "whisper" => Some(ResolvedAsrPreset {
            id: "openai-whisper",
            backend: "openai-audio",
            url: "https://api.openai.com",
            model: "whisper-1",
            lang: "auto",
            api_key_env: Some("OPENAI_API_KEY"),
        }),
        "local-whisper" | "faster-whisper" => Some(ResolvedAsrPreset {
            id: "local-whisper",
            backend: "openai-audio",
            url: "http://127.0.0.1:8000",
            model: "Systran/faster-whisper-large-v3",
            lang: "auto",
            api_key_env: None,
        }),
        "sensevoice" | "local" | "auto" => Some(ResolvedAsrPreset {
            id: "sensevoice",
            backend: "sensevoice",
            url: "",
            model: "",
            lang: "zh",
            api_key_env: None,
        }),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedInitConfig {
    pub preset_id: Option<&'static str>,
    pub url: String,
    pub api_mode: LlmApiMode,
    pub model: String,
    pub api_key: Option<String>,
    pub worker_preset: Option<WorkerAdapterKind>,
    pub asr_preset: Option<ResolvedAsrPreset>,
    pub asr_api_key: Option<String>,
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
                "Unknown --worker adapter '{}'. Expected: claude-code, codex, antigravity, opencode, dsh, or generic",
                raw
            )
        })?),
        None => None,
    };

    let asr_preset = match opts.asr_preset.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(find_asr_preset(raw).ok_or_else(|| {
            anyhow!(
                "Unknown --asr-preset '{}'. Expected: minicpm-o, dashscope-omni, siliconflow, groq, openai-whisper, local-whisper, or sensevoice",
                raw
            )
        })?),
        None => None,
    };
    let explicit_asr_key = opts
        .asr_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let env_asr_key = asr_preset
        .as_ref()
        .and_then(|p| p.api_key_env)
        .and_then(|env_k| std::env::var(env_k).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Ok(ResolvedInitConfig {
        preset_id: preset.map(|p| p.id),
        url,
        api_mode,
        model,
        api_key: explicit_key.or(env_key),
        worker_preset,
        asr_preset,
        asr_api_key: explicit_asr_key.or(env_asr_key),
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
    let protected_asr_key = match resolved.asr_api_key.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(Some(platform_protect_secret(raw)?)),
        _ => None,
    };

    let worker_cfg: Option<WorkerConfig> = resolved
        .worker_preset
        .map(|kind| worker_preset_config(kind, None));

    let (asr_backend, asr_url, asr_model, asr_lang) = match resolved.asr_preset.as_ref() {
        Some(ap) => (
            Some(ap.backend.to_string()),
            Some(if ap.url.is_empty() {
                None
            } else {
                Some(ap.url.to_string())
            }),
            Some(if ap.model.is_empty() {
                None
            } else {
                Some(ap.model.to_string())
            }),
            Some(ap.lang.to_string()),
        ),
        None => (None, None, None, None),
    };

    save_preferences_patch(
        settings_path,
        &PreferencesPatch {
            confirm_destructive: Some(true),
            kvmem_url: Some(resolved.url.clone()),
            api_mode: Some(resolved.api_mode.as_str().to_string()),
            model: Some(resolved.model.clone()),
            api_key: protected_key,
            worker: worker_cfg.map(Some),
            asr_backend,
            asr_url,
            asr_model,
            asr_api_key: protected_asr_key,
            asr_lang,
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
        || opts.worker.is_some()
        || opts.asr_preset.is_some()
        || opts.asr_api_key.is_some();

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
        let choice = prompt_line(&format!(
            "\n  Select provider [1-{}, preset name, or Enter to keep current/local default]: ",
            PROVIDER_PRESETS.len()
        ))?;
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
                asr_preset: resolved.asr_preset.clone(),
                asr_api_key: resolved.asr_api_key.clone(),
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
    match kv.probe_health(Duration::from_secs(3)).await {
        Ok(true) => {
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
        }
        Err(e) if e.to_string().contains("401") || e.to_string().contains("403") => {
            println!(
                "  [WARN] LLM endpoint ({} · {}) rejected API key: {}",
                probe_url,
                probe_mode.display_label(),
                e
            );
            println!("         Tip: double-check your API key and re-run `kv-dive init --preset <provider> --api-key <KEY> --force`.");
        }
        _ => {
            println!(
                "  [WARN] LLM endpoint ({} · {}) is not reachable yet.",
                probe_url,
                probe_mode.display_label()
            );
            println!("         Tip: run `kv-dive init --preset deepseek` / `gemini` / `zhipu` / `openai` / `ollama` for zero-GPU cloud or local setup.");
        }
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
        #[cfg(target_os = "linux")]
        println!("         - For voice (`--mic`), run:     bash scripts/setup-linux.sh (add --mirror in CN; assets saved under {})", audio_dir.display());
        #[cfg(target_os = "macos")]
        println!("         - For voice (`--mic`), place macOS sherpa-onnx dylibs + silero_vad.onnx + SenseVoice ONNX under {}", audio_dir.display());
    }
    println!("\nNext steps:");
    println!("  1. Verify everything:  kv-dive doctor");
    println!("  2. Mount as MCP tool:  kv-dive mcp-config --client claude-code");
    Ok(())
}

/// Supported external MCP host clients for `kv-dive mcp-config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClientKind {
    ClaudeCode,
    Codex,
    Antigravity,
    OpenCode,
    Cursor,
    Windsurf,
    Generic,
}

impl McpClientKind {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude-code" | "claude" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "antigravity" | "agy" => Ok(Self::Antigravity),
            "opencode" | "open-code" | "open_code" => Ok(Self::OpenCode),
            "cursor" => Ok(Self::Cursor),
            "windsurf" => Ok(Self::Windsurf),
            "generic" | "" => Ok(Self::Generic),
            other => Err(anyhow!(
                "Unknown --client '{}'. Supported clients: claude-code, codex, antigravity, opencode, cursor, windsurf, generic",
                other
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::OpenCode => "opencode",
            Self::Cursor => "cursor",
            Self::Windsurf => "windsurf",
            Self::Generic => "generic",
        }
    }

    pub fn is_toml(&self) -> bool {
        matches!(self, Self::Codex)
    }
}

#[derive(Debug, Clone)]
pub struct McpConfigOptions {
    pub client: String,
    pub install: bool,
    pub dry_run: bool,
    pub config_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpInstallStatus {
    Created,
    Updated,
    Unchanged,
}

impl McpInstallStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Created => "CREATED",
            Self::Updated => "UPDATED",
            Self::Unchanged => "UNCHANGED",
        }
    }
}

#[derive(Debug, Clone)]
pub struct McpInstallResult {
    pub client: McpClientKind,
    pub target_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub status: McpInstallStatus,
    pub dry_run: bool,
    pub merged_content: String,
    pub next_steps: Vec<String>,
}

fn user_home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("Could not determine home directory (HOME / USERPROFILE unset)"))
}

pub(crate) fn default_mcp_client_config_path(client: McpClientKind) -> Result<PathBuf> {
    match client {
        McpClientKind::ClaudeCode => Ok(user_home_dir()?.join(".claude.json")),
        McpClientKind::Codex => {
            if let Some(codex_home) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
                return Ok(PathBuf::from(codex_home).join("config.toml"));
            }
            Ok(user_home_dir()?.join(".codex").join("config.toml"))
        }
        McpClientKind::Antigravity => Ok(user_home_dir()?
            .join(".gemini")
            .join("antigravity")
            .join("mcp_config.json")),
        McpClientKind::OpenCode => Ok(user_home_dir()?
            .join(".config")
            .join("opencode")
            .join("opencode.json")),
        McpClientKind::Cursor => Ok(user_home_dir()?.join(".cursor").join("mcp.json")),
        McpClientKind::Windsurf => Ok(user_home_dir()?
            .join(".codeium")
            .join("windsurf")
            .join("mcp_config.json")),
        McpClientKind::Generic => Err(anyhow!(
            "--install with --client generic requires --config-path <FILE> (or choose --client claude-code|codex|antigravity|opencode|cursor|windsurf)"
        )),
    }
}

fn mcp_next_steps(client: McpClientKind, target: &Path) -> Vec<String> {
    match client {
        McpClientKind::ClaudeCode => vec![
            format!("Verify entry in {}", target.display()),
            "Run `claude mcp list` to confirm `kv-dive` is connected".into(),
            "Run `kv-dive doctor` to confirm your LLM endpoint & permissions".into(),
        ],
        McpClientKind::Codex => vec![
            format!("Verify [mcp_servers.kv-dive] in {}", target.display()),
            "Run `codex mcp list` to confirm `kv-dive` is registered".into(),
            "Run `kv-dive doctor` to confirm your LLM endpoint & permissions".into(),
        ],
        McpClientKind::Antigravity => vec![
            format!("Verify `kv-dive` in {}", target.display()),
            "Run `agy mcp list` (or `agy mcp add kv-dive -- kv-dive --mcp`) to confirm `kv-dive` is registered".into(),
            "Run `kv-dive doctor` to confirm your LLM endpoint & permissions".into(),
        ],
        McpClientKind::OpenCode => vec![
            format!("Verify `mcp.servers.kv-dive` in {}", target.display()),
            "Run `opencode mcp list` to confirm `kv-dive` is registered".into(),
            "Run `kv-dive doctor` to confirm your LLM endpoint & permissions".into(),
        ],
        McpClientKind::Cursor => vec![
            format!("Verify `kv-dive` in {}", target.display()),
            "Restart Cursor (or reload MCP servers in Settings -> MCP) and verify the 18 kv-dive tools appear".into(),
            "Run `kv-dive doctor` to confirm your LLM endpoint & permissions".into(),
        ],
        McpClientKind::Windsurf => vec![
            format!("Verify `kv-dive` in {}", target.display()),
            "Reload MCP servers in Windsurf Cascade settings and confirm `kv-dive` tools are active".into(),
            "Run `kv-dive doctor` to confirm your LLM endpoint & permissions".into(),
        ],
        McpClientKind::Generic => vec![
            format!("Verify `kv-dive` in {}", target.display()),
            "Reload your MCP host and run `kv-dive doctor` to confirm readiness".into(),
        ],
    }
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

/// Build an OpenCode v2 `opencode.json` local stdio MCP entry (`mcp.servers.kv-dive`).
pub(crate) fn build_opencode_mcp_config_value(exe_path: &str, cfg: &EngineConfig) -> serde_json::Value {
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
            serde_json::json!(format!("{{env:{}}}", key_var)),
        );
    }
    env.insert("DIVE_CONFIRM_GATE".into(), serde_json::json!("1"));

    serde_json::json!({
        "$schema": "https://opencode.ai/config.json",
        "mcp": {
            "servers": {
                "kv-dive": {
                    "type": "local",
                    "command": [exe_path, "--mcp"],
                    "environment": env
                }
            }
        }
    })
}

pub(crate) fn merge_opencode_json_mcp_config(
    existing: Option<&str>,
    exe_path: &str,
    cfg: &EngineConfig,
) -> Result<String> {
    let mut root = match existing.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => serde_json::from_str::<serde_json::Value>(raw)
            .map_err(|e| anyhow!("Existing OpenCode MCP config is not valid JSON: {}", e))?,
        None => serde_json::json!({ "$schema": "https://opencode.ai/config.json" }),
    };
    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow!("Existing OpenCode MCP config root must be a JSON object"))?;
    let desired = build_opencode_mcp_config_value(exe_path, cfg);
    let entry = desired
        .pointer("/mcp/servers/kv-dive")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let mcp = root_obj
        .entry("mcp".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let mcp_obj = mcp
        .as_object_mut()
        .ok_or_else(|| anyhow!("Existing config field `mcp` is not a JSON object"))?;
    let servers = mcp_obj
        .entry("servers".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let servers_obj = servers
        .as_object_mut()
        .ok_or_else(|| anyhow!("Existing config field `mcp.servers` is not a JSON object"))?;
    servers_obj.insert("kv-dive".to_string(), entry);
    Ok(format!("{}\n", serde_json::to_string_pretty(&root)?))
}

fn toml_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("{:?}", s))
}

pub(crate) fn render_codex_mcp_toml_block(exe_path: &str, cfg: &EngineConfig) -> String {
    let mut lines = vec![
        "[mcp_servers.kv-dive]".to_string(),
        format!("command = {}", toml_quote(exe_path)),
        r#"args = ["--mcp"]"#.to_string(),
    ];
    if !is_loopback_endpoint_url(&cfg.kvmem_url) {
        let key_var = infer_provider_preset(&cfg.kvmem_url, cfg.api_mode)
            .and_then(|p| p.api_key_env)
            .unwrap_or("KVMEM_API_KEY");
        // Codex forwards host environment variables via `env_vars = [...]` and does NOT
        // interpolate `${VAR}` inside `[mcp_servers.*.env]`. Forwarding avoids passing a
        // literal placeholder that would override a DPAPI/0600 key stored in settings.json.
        let mut forwarded = vec!["KVMEM_API_KEY"];
        if key_var != "KVMEM_API_KEY" {
            forwarded.push(key_var);
        }
        let quoted: Vec<String> = forwarded.into_iter().map(toml_quote).collect();
        lines.push(format!("env_vars = [{}]", quoted.join(", ")));
    }
    lines.push(String::new());
    lines.push("[mcp_servers.kv-dive.env]".to_string());
    lines.push(format!("KVMEM_URL = {}", toml_quote(&cfg.kvmem_url)));
    lines.push(format!("KVMEM_MODEL = {}", toml_quote(&cfg.model)));
    if cfg.api_mode != LlmApiMode::OpenAiCompatible {
        lines.push(format!("DIVE_API_MODE = {}", toml_quote(cfg.api_mode.as_str())));
    }
    lines.push(r#"DIVE_CONFIRM_GATE = "1""#.to_string());
    lines.join("\n")
}

/// Safely merge only the `kv-dive` server entry into an existing JSON MCP config file,
/// preserving all unrelated top-level keys and all other entries inside `mcpServers`.
pub(crate) fn merge_json_mcp_config(
    existing: Option<&str>,
    exe_path: &str,
    cfg: &EngineConfig,
) -> Result<String> {
    let mut root = match existing {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed: serde_json::Value = serde_json::from_str(raw)
                .map_err(|e| anyhow!("Existing JSON config is invalid and was not modified: {}", e))?;
            match parsed {
                serde_json::Value::Object(map) => map,
                _ => {
                    return Err(anyhow!(
                        "Existing JSON config root must be an object; refusing to overwrite"
                    ));
                }
            }
        }
        _ => serde_json::Map::new(),
    };

    let server_entry = build_mcp_config_value(exe_path, cfg)["mcpServers"]["kv-dive"].clone();
    let servers = root
        .entry("mcpServers".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let servers_map = servers.as_object_mut().ok_or_else(|| {
        anyhow!("Existing config field 'mcpServers' is not a JSON object; refusing to overwrite")
    })?;
    servers_map.insert("kv-dive".to_string(), server_entry);

    let pretty = serde_json::to_string_pretty(&serde_json::Value::Object(root))?;
    Ok(format!("{}\n", pretty))
}

fn parse_toml_header_line(line: &str) -> Result<Option<String>> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') {
        return Ok(None);
    }
    // Strip trailing comment outside quotes
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    let mut end_idx = trimmed.len();
    for (idx, ch) in trimmed.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_double && !in_single {
            end_idx = idx;
            break;
        }
    }
    let code = trimmed[..end_idx].trim();
    if code.starts_with("[[") {
        if !code.ends_with("]]") {
            return Err(anyhow!("Malformed TOML array-of-tables header: {}", trimmed));
        }
        return Ok(Some(code[2..code.len() - 2].trim().to_string()));
    }
    if !code.ends_with(']') {
        return Err(anyhow!("Malformed TOML table header: {}", trimmed));
    }
    Ok(Some(code[1..code.len() - 1].trim().to_string()))
}

fn is_kvdive_toml_header(header: &str) -> bool {
    let norm = header.trim();
    for key in ["mcp_servers.kv-dive", r#"mcp_servers."kv-dive""#, "mcp_servers.'kv-dive'"] {
        if norm == key || norm.starts_with(&format!("{}.", key)) {
            return true;
        }
    }
    false
}

/// Surgically merge `[mcp_servers.kv-dive]` and `[mcp_servers.kv-dive.env]` into a Codex CLI
/// `config.toml` file, preserving user comments, top-level keys, and all other MCP servers.
pub(crate) fn merge_codex_toml_config(
    existing: Option<&str>,
    exe_path: &str,
    cfg: &EngineConfig,
) -> Result<String> {
    let new_block = render_codex_mcp_toml_block(exe_path, cfg);
    let Some(raw) = existing.filter(|s| !s.trim().is_empty()) else {
        return Ok(format!("{}\n", new_block));
    };

    let mut sections: Vec<(Option<String>, Vec<String>)> = Vec::new();
    let mut current_header: Option<String> = None;
    let mut current_lines: Vec<String> = Vec::new();

    for line in raw.lines() {
        if let Some(hdr) = parse_toml_header_line(line)? {
            if current_header.is_some() || !current_lines.is_empty() {
                sections.push((current_header.take(), std::mem::take(&mut current_lines)));
            }
            current_header = Some(hdr);
            current_lines.push(line.to_string());
        } else {
            current_lines.push(line.to_string());
        }
    }
    if current_header.is_some() || !current_lines.is_empty() {
        sections.push((current_header, current_lines));
    }

    let mut kept: Vec<String> = Vec::new();
    let mut insert_pos: Option<usize> = None;
    for (hdr, mut lines) in sections {
        if hdr.as_deref().is_some_and(is_kvdive_toml_header) {
            if insert_pos.is_none() {
                insert_pos = Some(kept.len());
            }
            continue;
        }
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        while lines.first().is_some_and(|l| l.trim().is_empty()) {
            lines.remove(0);
        }
        if !lines.is_empty() {
            kept.push(lines.join("\n"));
        }
    }

    match insert_pos {
        Some(pos) => kept.insert(pos, new_block),
        None => kept.push(new_block),
    }

    Ok(format!("{}\n", kept.join("\n\n")))
}

fn make_timestamped_backup_path(target: &Path) -> PathBuf {
    let fname = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let ts = format_utc_iso8601(now_epoch_ms()).replace(':', "");
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let base = parent.join(format!("{}.{}.bak", fname, ts));
    if !base.exists() {
        return base;
    }
    for n in 1..1000u32 {
        let candidate = parent.join(format!("{}.{}-{}.bak", fname, ts, n));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{}.{}.bak", fname, now_epoch_ms()))
}

fn write_atomic_config_file(target: &Path, content: &str) -> Result<()> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp_name = format!(
        ".kvdive-mcp-{}-{}.tmp",
        std::process::id(),
        now_epoch_ms()
    );
    let tmp_path = target.parent().unwrap_or_else(|| Path::new(".")).join(tmp_name);
    std::fs::write(&tmp_path, content.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    if std::fs::rename(&tmp_path, target).is_err() {
        std::fs::write(target, content.as_bytes())?;
        let _ = std::fs::remove_file(&tmp_path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(())
}

/// Core testable installer for `kv-dive mcp-config --install [--dry-run]`.
pub(crate) fn install_mcp_config_to_path(
    client: McpClientKind,
    target_path: &Path,
    exe_path: &str,
    cfg: &EngineConfig,
    dry_run: bool,
) -> Result<McpInstallResult> {
    let existed = target_path.is_file();
    let existing_content = if existed {
        Some(std::fs::read_to_string(target_path)?)
    } else {
        None
    };

    let merged = if client.is_toml() {
        merge_codex_toml_config(existing_content.as_deref(), exe_path, cfg)?
    } else if client == McpClientKind::OpenCode {
        merge_opencode_json_mcp_config(existing_content.as_deref(), exe_path, cfg)?
    } else {
        merge_json_mcp_config(existing_content.as_deref(), exe_path, cfg)?
    };

    let unchanged = existing_content.as_deref() == Some(merged.as_str());
    let status = if unchanged {
        McpInstallStatus::Unchanged
    } else if existed {
        McpInstallStatus::Updated
    } else {
        McpInstallStatus::Created
    };

    let mut backup_path = None;
    if !dry_run && !unchanged {
        if existed {
            let bak = make_timestamped_backup_path(target_path);
            std::fs::copy(target_path, &bak)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&bak, std::fs::Permissions::from_mode(0o600));
            }
            backup_path = Some(bak);
        }
        write_atomic_config_file(target_path, &merged)?;
    }

    Ok(McpInstallResult {
        client,
        target_path: target_path.to_path_buf(),
        backup_path,
        status,
        dry_run,
        merged_content: merged,
        next_steps: mcp_next_steps(client, target_path),
    })
}

pub fn run_mcp_config(opts: McpConfigOptions, cfg: &EngineConfig) -> Result<()> {
    let client = McpClientKind::parse(&opts.client)?;
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "kv-dive".to_string());

    if opts.install || opts.dry_run {
        let target = match opts.config_path {
            Some(p) => p,
            None => default_mcp_client_config_path(client)?,
        };
        let res = install_mcp_config_to_path(client, &target, &exe, cfg, opts.dry_run)?;

        if !opts.dry_run && res.status != McpInstallStatus::Unchanged {
            let audit = AuditLogger::default_logger();
            let _ = audit.record(
                AuditActionKind::McpInstall,
                format!(
                    "{} MCP config for {} ({})",
                    res.status.as_str(),
                    res.client.as_str(),
                    res.target_path.display()
                ),
                Some(res.target_path.display().to_string()),
                AuditOutcome::Ok,
                None,
            );
        }

        let tag = if res.dry_run {
            format!("DRY-RUN {}", res.status.as_str())
        } else {
            res.status.as_str().to_string()
        };
        println!(
            "[{}] MCP client '{}' -> {}",
            tag,
            res.client.as_str(),
            res.target_path.display()
        );
        if let Some(ref bak) = res.backup_path {
            println!("  Backup saved : {}", bak.display());
        } else if res.dry_run && res.status == McpInstallStatus::Updated {
            println!("  Backup plan  : timestamped .bak copy will be created before updating");
        }
        if res.dry_run {
            println!("\nMerged configuration preview:\n{}", res.merged_content);
            println!("(Dry-run only — no files were created or modified.)");
        } else {
            println!("\nNext steps:");
            for (idx, step) in res.next_steps.iter().enumerate() {
                println!("  {}. {}", idx + 1, step);
            }
        }
        return Ok(());
    }

    let json_cfg = build_mcp_config_value(&exe, cfg);
    match client {
        McpClientKind::ClaudeCode => {
            println!("# 1. Auto-install into ~/.claude.json (with .bak backup):");
            println!("kv-dive mcp-config --client claude-code --install");
            println!("\n# 2. Or register via Claude Code CLI:");
            println!(
                "claude mcp add kv-dive -e KVMEM_URL={} -e KVMEM_MODEL={} -e DIVE_CONFIRM_GATE=1 -- \"{}\" --mcp",
                cfg.kvmem_url, cfg.model, exe
            );
            println!("\n# 3. Or add to ~/.claude.json / .mcp.json:");
            println!("{}", serde_json::to_string_pretty(&json_cfg)?);
        }
        McpClientKind::Codex => {
            println!("# 1. Auto-install into ~/.codex/config.toml (with .bak backup):");
            println!("kv-dive mcp-config --client codex --install");
            println!("\n# 2. Or register via Codex CLI:");
            println!("codex mcp add kv-dive -- \"{}\" --mcp", exe);
            println!("\n# 3. Or add to ~/.codex/config.toml:");
            println!("{}", render_codex_mcp_toml_block(&exe, cfg));
        }
        McpClientKind::Antigravity => {
            println!("# 1. Auto-install into ~/.gemini/antigravity/mcp_config.json (with .bak backup):");
            println!("kv-dive mcp-config --client antigravity --install");
            println!("\n# 2. Or register via Antigravity CLI:");
            println!(
                "agy mcp add -e KVMEM_URL={} -e KVMEM_MODEL={} -e DIVE_CONFIRM_GATE=1 kv-dive -- \"{}\" --mcp",
                cfg.kvmem_url, cfg.model, exe
            );
            println!("\n# 3. Or add to ~/.gemini/antigravity/mcp_config.json:");
            println!("{}", serde_json::to_string_pretty(&json_cfg)?);
        }
        McpClientKind::OpenCode => {
            let oc_cfg = build_opencode_mcp_config_value(&exe, cfg);
            println!("# 1. Auto-install into ~/.config/opencode/opencode.json (with .bak backup):");
            println!("kv-dive mcp-config --client opencode --install");
            println!("\n# 2. Or add to ~/.config/opencode/opencode.json:");
            println!("{}", serde_json::to_string_pretty(&oc_cfg)?);
        }
        McpClientKind::Cursor => {
            println!("# 1. Auto-install into ~/.cursor/mcp.json (with .bak backup):");
            println!("kv-dive mcp-config --client cursor --install");
            println!("\n# 2. Or add to ~/.cursor/mcp.json (or project .cursor/mcp.json):");
            println!("{}", serde_json::to_string_pretty(&json_cfg)?);
        }
        McpClientKind::Windsurf => {
            println!("# 1. Auto-install into ~/.codeium/windsurf/mcp_config.json (with .bak backup):");
            println!("kv-dive mcp-config --client windsurf --install");
            println!("\n# 2. Or add to ~/.codeium/windsurf/mcp_config.json:");
            println!("{}", serde_json::to_string_pretty(&json_cfg)?);
        }
        McpClientKind::Generic => {
            println!("{}", serde_json::to_string_pretty(&json_cfg)?);
        }
    }
    Ok(())
}

pub async fn collect_doctor_report(cfg: &EngineConfig, audio_dir: &Path) -> DoctorReport {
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
    #[cfg(target_os = "macos")]
    {
        let (_, _, dw, dh) = crate::mac::main_display_bounds();
        if dw > 0 && dh > 0 {
            checks.push(DoctorCheck {
                id: "display".into(),
                status: "ok".into(),
                summary: format!("macOS CoreGraphics display reachable ({}x{} pt)", dw, dh),
                fix: None,
            });
        } else {
            checks.push(DoctorCheck {
                id: "display".into(),
                status: "fail".into(),
                summary: "macOS CoreGraphics main display unreachable".into(),
                fix: Some("Run kv-dive inside an active macOS Aqua GUI login session".into()),
            });
        }

        if crate::mac::screen_recording_granted() {
            checks.push(DoctorCheck {
                id: "mac_screen_recording".into(),
                status: "ok".into(),
                summary: "macOS Screen Recording permission granted".into(),
                fix: None,
            });
        } else {
            checks.push(DoctorCheck {
                id: "mac_screen_recording".into(),
                status: "warn".into(),
                summary: "macOS Screen Recording permission not granted (screenshots disabled until enabled)".into(),
                fix: Some("Open System Settings -> Privacy & Security -> Screen & System Audio Recording, enable your terminal/app, then restart the terminal".into()),
            });
        }

        if crate::mac::accessibility_trusted() {
            checks.push(DoctorCheck {
                id: "mac_accessibility".into(),
                status: "ok".into(),
                summary: "macOS Accessibility (AXUIElement / CGEvent) permission granted".into(),
                fix: None,
            });
        } else {
            checks.push(DoctorCheck {
                id: "mac_accessibility".into(),
                status: "warn".into(),
                summary: "macOS Accessibility permission not granted (AX tree & GUI clicks disabled until enabled)".into(),
                fix: Some("Open System Settings -> Privacy & Security -> Accessibility, enable your terminal/app, then restart the terminal".into()),
            });
        }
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
    match kv.probe_health(Duration::from_secs(3)).await {
        Ok(true) => {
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
                    Some("Enable multimodal vision (--vision-worker + --mmproj) or switch to a cloud vision preset via `kv-dive init --preset deepseek`".into())
                },
            });
        }
        Err(e) if e.to_string().contains("401") || e.to_string().contains("403") => {
            let key_env = infer_provider_preset(&cfg.kvmem_url, cfg.api_mode)
                .and_then(|p| p.api_key_env)
                .unwrap_or("KVMEM_API_KEY");
            checks.push(DoctorCheck {
                id: "llm_endpoint".into(),
                status: "fail".into(),
                summary: format!(
                    "LLM endpoint {} rejected API key ({}) (provider={}, api_mode={}, model={})",
                    cfg.kvmem_url,
                    e,
                    provider_lbl,
                    cfg.api_mode.as_str(),
                    cfg.model
                ),
                fix: Some(format!(
                    "Verify your API key (`{}` / `KVMEM_API_KEY`) or re-run `kv-dive init --preset {} --api-key <YOUR_KEY> --force`",
                    key_env, provider_lbl
                )),
            });
        }
        _ => {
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
                fix: Some("Run `kv-dive init --preset deepseek` (or `gemini` / `zhipu` / `openai` / `anthropic` / `dashscope` / `ollama`) for zero-GPU cloud setup, or start local KVMem on 127.0.0.1:18200".into()),
            });
        }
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

    // 3c. Optional MiniCPM-o native full-duplex WebSocket endpoint probe
    let explicit_omni_ws = std::env::var("DIVE_OMNI_WS")
        .or_else(|_| std::env::var("MINICPM_OMNI_WS"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if provider_lbl == "minicpm-o" || explicit_omni_ws.is_some() {
        let ws_url = explicit_omni_ws
            .unwrap_or_else(|| "ws://127.0.0.1:18080/backend".to_string());
        let health_url = ws_url
            .strip_prefix("ws://")
            .map(|rest| {
                let host_port = rest.split('/').next().unwrap_or("127.0.0.1:18080");
                format!("http://{}/health", host_port)
            })
            .unwrap_or_else(|| "http://127.0.0.1:18080/health".to_string());
        let ws_ok = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .ok()
            .map(|c| c.get(&health_url).send());
        let reachable = match ws_ok {
            Some(fut) => fut.await.map(|r| r.status().is_success()).unwrap_or(false),
            None => false,
        };
        checks.push(DoctorCheck {
            id: "omni_duplex_ws".into(),
            status: if reachable { "ok".into() } else { "info".into() },
            summary: if reachable {
                format!(
                    "{} reachable (native MiniCPM-o 5.5 full-duplex ready via `kv-dive --omni-duplex`)",
                    ws_url
                )
            } else {
                format!(
                    "{} not running (optional; start `llama-omni-server` for native `--omni-duplex`)",
                    ws_url
                )
            },
            fix: None,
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
    let eff_asr_backend = std::env::var("DIVE_ASR_BACKEND")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| prefs.asr_backend.clone())
        .unwrap_or_else(|| "auto".into());
    let cloud_asr_configured = matches!(
        kv_audio::AsrBackendKind::parse_str(&eff_asr_backend),
        kv_audio::AsrBackendKind::OpenAiAudio | kv_audio::AsrBackendKind::OmniChat
    );
    if silero_ok && lib_path.is_some() && (sv_ok || qwen_ok) {
        checks.push(DoctorCheck {
            id: "audio_pipeline".into(),
            status: "ok".into(),
            summary: format!(
                "VAD=silero, sherpa-onnx={}, sensevoice={}, qwen3={}, asr_backend={}, mic_inputs={}",
                if sherpa_ver.is_empty() { "OK" } else { sherpa_ver.as_str() },
                sv_ok,
                qwen_ok,
                eff_asr_backend,
                inputs_cnt
            ),
            fix: None,
        });
    } else if cloud_asr_configured {
        let vad_label = if silero_ok && lib_path.is_some() {
            "silero"
        } else {
            "energy_fallback (zero local download)"
        };
        checks.push(DoctorCheck {
            id: "audio_pipeline".into(),
            status: "ok".into(),
            summary: format!(
                "Cloud/Omni ASR active (backend={}, VAD={}, mic_inputs={})",
                eff_asr_backend, vad_label, inputs_cnt
            ),
            fix: None,
        });
    } else {
        checks.push(DoctorCheck {
            id: "audio_pipeline".into(),
            status: "info".into(),
            summary: format!(
                "Optional voice pipeline not configured (text/chat/MCP modes ready; mic_inputs={})",
                inputs_cnt
            ),
            fix: Some(format!(
                "Optional for voice mode: run `kv-dive init --asr-preset dashscope-omni --asr-api-key <KEY>` (zero-download cloud voice) or install local Silero/SenseVoice assets into {}",
                audio_dir.display()
            )),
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
        let caps = adapter_capabilities(adapter_kind);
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
                "Configured: {} (adapter={}, resume={}, persist_session={}, scope={}, proxy={}, mcp_bridge={} [{}], timeout={}s, proxy_port={:?}, local_tools=[{}])",
                w.cmd,
                adapter_kind.as_str(),
                caps.supports_resume,
                w.persist_session_enabled(),
                caps.session_scope.as_str(),
                w.use_kvmem_proxy.as_str(),
                w.enable_mcp_bridge.unwrap_or(true),
                caps.mcp_bridge_mode.as_str(),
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

    // 9. Browser DOM Bridge (MV3 extension on 127.0.0.1:18203 or local CDP ports)
    checks.push(probe_browser_dom_bridge_check().await);

    // 10. Windows physical memory headroom & adaptive low-RAM capture status
    #[cfg(windows)]
    if let Some(mem) = kv_win::system_memory_status() {
        let low = kv_win::is_low_memory_pressure();
        checks.push(DoctorCheck {
            id: "system_memory".into(),
            status: if low { "warn".into() } else { "ok".into() },
            summary: format!(
                "{} MB free / {} MB total ({}% used){}",
                mem.avail_phys_mb,
                mem.total_phys_mb,
                mem.memory_load_pct,
                if low {
                    " — low-RAM capture optimization active"
                } else {
                    ""
                }
            ),
            fix: if low {
                Some("Close unused memory-heavy apps to keep >=2 GB RAM free for multi-app Office/browser tasks".into())
            } else {
                None
            },
        });
    }

    let overall_ok = checks.iter().all(|c| c.status != "fail");
    DoctorReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        ok: overall_ok,
        checks,
        config: snap,
    }
}

pub async fn run_doctor(cfg: &EngineConfig, audio_dir: &Path, json_out: bool) -> Result<()> {
    let report = collect_doctor_report(cfg, audio_dir).await;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("KV-Dive Doctor (v{})", report.version);
        for c in &report.checks {
            let tag = match c.status.as_str() {
                "ok" => "OK  ",
                "info" => "INFO",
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

#[derive(Debug, Clone)]
pub struct BugreportOptions {
    pub last: usize,
    pub out: Option<PathBuf>,
}

/// Scrub home directories, OS usernames, and potential bearer/API tokens from diagnostic strings.
pub(crate) fn sanitize_diagnostic_text(raw: &str) -> String {
    let mut out = scrub_pii_text(raw);
    for env_key in ["HOME", "USERPROFILE"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim().trim_end_matches(['/', '\\']);
            if trimmed.len() >= 4 {
                out = out.replace(trimmed, "~");
                let slash_norm = trimmed.replace('\\', "/");
                if slash_norm != trimmed {
                    out = out.replace(&slash_norm, "~");
                }
            }
        }
    }
    // Redact any residual token-like prefixes (`sk-...`, `Bearer ...`) defensively.
    let mut redacted = String::with_capacity(out.len());
    let mut chars = out.as_str();
    while !chars.is_empty() {
        if chars.starts_with("sk-")
            && chars.as_bytes().get(3..11).is_some_and(|b| {
                b.iter()
                    .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
            })
        {
            redacted.push_str("<redacted-key>");
            let skip = chars
                .bytes()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
                .count();
            chars = &chars[skip..];
        } else {
            let ch = chars.chars().next().unwrap();
            redacted.push(ch);
            chars = &chars[ch.len_utf8()..];
        }
    }
    redacted
}

pub(crate) fn render_bugreport_markdown(
    report: &DoctorReport,
    recent_turns: &[TurnTraceRecord],
) -> String {
    let mut md = String::new();
    md.push_str("## KV-Dive Diagnostic Bundle (PII-Scrubbed)\n\n");
    md.push_str(&format!(
        "- **Version**: `kv-dive {}`\n",
        report.version
    ));
    md.push_str(&format!(
        "- **Platform**: `{}/{}`\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    md.push_str(&format!(
        "- **Endpoint**: `{}` (`api_mode={}`, `model={}`, `fast_route={}`, `thinking={}`)\n",
        sanitize_diagnostic_text(&report.config.kvmem_url),
        report.config.api_mode,
        report.config.model,
        report.config.fast_route_mode,
        report.config.thinking_mode
    ));
    md.push_str(&format!(
        "- **Overall Doctor Status**: `{}`\n\n",
        if report.ok { "READY" } else { "ACTION REQUIRED" }
    ));

    md.push_str("### Doctor Checks\n\n");
    md.push_str("| Check | Status | Summary |\n|---|---|---|\n");
    for c in &report.checks {
        let sum = sanitize_diagnostic_text(&c.summary).replace('|', "\\|");
        md.push_str(&format!(
            "| `{}` | `{}` | {} |\n",
            c.id,
            c.status.to_ascii_uppercase(),
            sum
        ));
    }

    md.push_str("\n### Recent Anonymized Turn Traces\n\n");
    if recent_turns.is_empty() {
        md.push_str("_No recent trace records found (or `DIVE_TRACE=0`)._\n");
    } else {
        md.push_str("| # | Route | Elapsed | TTFA | KV Hit | LLM Calls | Steps | Anomalies |\n");
        md.push_str("|---|---|---|---|---|---|---|---|\n");
        for (idx, t) in recent_turns.iter().enumerate() {
            let tools: Vec<&str> = t.tool_steps.iter().map(|s| s.name.as_str()).collect();
            let steps_str = if tools.is_empty() {
                format!("{} actions", t.actions)
            } else {
                let shown: Vec<&str> = tools.iter().copied().take(6).collect();
                if tools.len() > 6 {
                    format!("{} (+{} more)", shown.join("→"), tools.len() - 6)
                } else {
                    shown.join("→")
                }
            };
            let anom = if t.anomaly_flags.is_empty() {
                "none".to_string()
            } else {
                t.anomaly_flags.join(", ")
            };
            md.push_str(&format!(
                "| {} | `{}` | {} ms | {} ms | {:.1}% | {} | `{}` | `{}` |\n",
                idx + 1,
                t.route,
                t.elapsed_ms,
                t.ttfa_ms,
                t.kv_hit_pct,
                t.llm_calls,
                steps_str,
                anom
            ));
        }
    }

    md.push_str("\n---\n");
    md.push_str(
        "_Verify no sensitive hostnames or personal paths remain before pasting into: https://github.com/kvmem/kvdive/issues/new?template=bug_report.yml_\n",
    );
    md
}

pub async fn run_bugreport(
    opts: BugreportOptions,
    cfg: &EngineConfig,
    audio_dir: &Path,
) -> Result<()> {
    let report = collect_doctor_report(cfg, audio_dir).await;
    let trace_path = resolve_trace_path().or_else(default_trace_path_ignoring_disable);
    let recent_turns = if let Some(ref tp) = trace_path.filter(|p| opts.last > 0 && p.is_file()) {
        match load_trace_records(tp) {
            Ok((mut records, _skipped)) => {
                let start = records.len().saturating_sub(opts.last);
                records.drain(start..).collect::<Vec<_>>()
            }
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };

    let markdown = render_bugreport_markdown(&report, &recent_turns);
    if let Some(ref out_path) = opts.out {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(out_path, markdown.as_bytes())?;
        println!(
            "[OK] Wrote PII-scrubbed diagnostic bundle ({} bytes) to {}",
            markdown.len(),
            out_path.display()
        );
        println!("     Open an issue: https://github.com/kvmem/kvdive/issues/new?template=bug_report.yml");
    } else {
        print!("{}", markdown);
    }
    Ok(())
}

pub struct UpdateCheckOptions {
    pub json: bool,
}

/// Compare two dotted SemVer strings (`"0.3.3"` vs `"0.4.0"`), ignoring optional leading `v`
/// and pre-release suffixes for major/minor/patch comparison.
pub fn is_newer_semver(current: &str, latest: &str) -> bool {
    let parse = |s: &str| -> (u64, u64, u64, bool) {
        let trimmed = s.trim().trim_start_matches(['v', 'V']);
        let (core, has_pre) = match trimmed.split_once('-') {
            Some((c, _)) => (c, true),
            None => (trimmed, false),
        };
        let mut parts = core.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
        let maj = parts.next().unwrap_or(0);
        let min = parts.next().unwrap_or(0);
        let pat = parts.next().unwrap_or(0);
        (maj, min, pat, has_pre)
    };
    let (cm, cn, cp, cpre) = parse(current);
    let (lm, ln, lp, lpre) = parse(latest);
    if (lm, ln, lp) != (cm, cn, cp) {
        return (lm, ln, lp) > (cm, cn, cp);
    }
    cpre && !lpre
}

/// Resolve the latest GitHub release tag via rate-limit-free HTTP 302 redirect on `/releases/latest`.
pub async fn run_update_check(opts: UpdateCheckOptions) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(8))
        .user_agent(format!("kv-dive/{current}"))
        .build()?;

    let resp = client
        .head("https://github.com/kvmem/kvdive/releases/latest")
        .send()
        .await;

    let latest_tag = match resp {
        Ok(r) => r
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|loc| loc.rsplit('/').next())
            .map(str::trim)
            .filter(|s| s.starts_with('v') && s.len() >= 4)
            .map(str::to_string),
        Err(_) => None,
    };

    let upgrade_cmd = if cfg!(windows) {
        "irm https://raw.githubusercontent.com/kvmem/kvdive/main/scripts/install-win.ps1 | iex"
    } else if cfg!(target_os = "macos") {
        "curl -fsSL https://raw.githubusercontent.com/kvmem/kvdive/main/scripts/install-macos.sh | bash"
    } else {
        "curl -fsSL https://raw.githubusercontent.com/kvmem/kvdive/main/scripts/install-linux.sh | bash"
    };

    let update_available = latest_tag
        .as_deref()
        .is_some_and(|tag| is_newer_semver(current, tag));

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "current_version": current,
                "latest_tag": latest_tag,
                "update_available": update_available,
                "upgrade_command": upgrade_cmd,
                "releases_url": "https://github.com/kvmem/kvdive/releases/latest"
            }))?
        );
        return Ok(());
    }

    println!("KV-Dive Update Check");
    println!("  Installed : v{current}");
    match latest_tag {
        Some(ref tag) if update_available => {
            println!("  Latest    : {tag} (update available)");
            println!("  Upgrade   : {upgrade_cmd}");
        }
        Some(ref tag) => {
            println!("  Latest    : {tag} (up to date)");
        }
        None => {
            println!("  Latest    : unavailable (offline or GitHub unreachable)");
            println!("  Manual    : https://github.com/kvmem/kvdive/releases/latest");
        }
    }
    Ok(())
}

pub struct BrowserBridgeOptions {
    pub launch: bool,
    pub url: Option<String>,
    pub port: u16,
    pub json: bool,
}

async fn probe_browser_dom_bridge_check() -> DoctorCheck {
    let bridge_port = kv_core::grounding::browser_bridge::configured_bridge_port();
    let (ext_health, cdp_ports) = tokio::join!(
        async {
            match bridge_port {
                Some(p) => kv_core::grounding::browser_bridge::probe_bridge_health(p).await,
                None => None,
            }
        },
        kv_core::grounding::dom::probe_cdp_ports_open(),
    );

    let ext_connected = ext_health.as_ref().is_some_and(|h| h.connected);
    if ext_connected || !cdp_ports.is_empty() {
        let mut parts = Vec::new();
        if let Some(ref h) = ext_health {
            if h.connected {
                parts.push(format!(
                    "extension connected ({} client(s) on 127.0.0.1:{})",
                    h.clients, h.port
                ));
            }
        }
        if !cdp_ports.is_empty() {
            parts.push(format!("local CDP active on port(s) {:?}", cdp_ports));
        }
        DoctorCheck {
            id: "browser_dom_bridge".into(),
            status: "ok".into(),
            summary: parts.join(" · "),
            fix: None,
        }
    } else {
        let port_note = bridge_port
            .map(|p| format!("127.0.0.1:{}", p))
            .unwrap_or_else(|| "disabled".into());
        DoctorCheck {
            id: "browser_dom_bridge".into(),
            status: "ok".into(),
            summary: format!(
                "Native OS browser accessibility active (zero plugin required); optional DOM bridge idle ({})",
                port_note
            ),
            fix: None,
        }
    }
}

fn find_browser_bridge_extension_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().take(5) {
            for rel in ["integrations/browser-bridge", "browser-bridge"] {
                let cand = ancestor.join(rel);
                if cand.join("manifest.json").is_file() {
                    return Some(cand);
                }
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cand = cwd.join("integrations").join("browser-bridge");
        if cand.join("manifest.json").is_file() {
            return Some(cand);
        }
    }
    None
}

fn managed_browser_profile_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(lad) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(lad).join("KV-Dive").join("browser-profile");
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        return PathBuf::from(home)
            .join(".config")
            .join("kv-dive")
            .join("browser-profile");
    }
    std::env::temp_dir().join("kv-dive-browser-profile")
}

#[cfg(windows)]
fn extract_exe_from_shell_open_cmd(cmd: &str) -> Option<PathBuf> {
    let trimmed = cmd.trim();
    let candidate = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next()?
    } else {
        trimmed.split_whitespace().next()?
    };
    let p = PathBuf::from(candidate);
    p.is_file().then_some(p)
}

#[cfg(not(windows))]
fn resolve_unix_executable(cmd: &str) -> Option<PathBuf> {
    let trimmed = cmd.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty() {
        return None;
    }
    let direct = PathBuf::from(trimmed);
    if direct.is_absolute() {
        return direct.is_file().then_some(direct);
    }
    let out = std::process::Command::new("which")
        .arg(trimmed)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let resolved = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let p = PathBuf::from(resolved);
    p.is_file().then_some(p)
}

#[cfg_attr(windows, allow(dead_code))]
fn is_non_cdp_browser_stem(stem: &str) -> bool {
    let s = stem.trim().to_ascii_lowercase();
    s.is_empty()
        || s.contains("firefox")
        || s.contains("librewolf")
        || s.contains("waterfox")
        || s.contains("iexplore")
        || s.contains("epiphany")
        || s.contains("falkon")
        || s.contains("konqueror")
        || s.contains("midori")
        || s.contains("zen-browser")
        || s == "lynx"
        || s == "w3m"
        || s == "links"
        || s == "flatpak"
        || s == "xdg-open"
}

/// Extract the browser executable token from a freedesktop `.desktop` file when it declares an
/// active `[Desktop Entry]` `Application` (optionally requiring `WebBrowser` in `Categories=`).
#[cfg_attr(windows, allow(dead_code))]
fn parse_desktop_browser_exec(content: &str, require_web_browser_category: bool) -> Option<String> {
    let mut in_entry = false;
    let mut is_app = false;
    let mut hidden = false;
    let mut has_web_browser = false;
    let mut exec_val: Option<String> = None;

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "Type" => is_app = val == "Application",
            "NoDisplay" | "Hidden" => {
                if val.eq_ignore_ascii_case("true") {
                    hidden = true;
                }
            }
            "Categories" => {
                if val
                    .split(';')
                    .any(|c| c.trim().eq_ignore_ascii_case("WebBrowser"))
                {
                    has_web_browser = true;
                }
            }
            "Exec" => exec_val = Some(val.to_string()),
            _ => {}
        }
    }

    if !is_app || hidden || (require_web_browser_category && !has_web_browser) {
        return None;
    }
    let exec = exec_val?;
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in exec.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    // Skip leading `env KEY=VAL ...` wrapper prefixes if present.
    let mut idx = 0usize;
    if tokens.first().is_some_and(|t| {
        Path::new(t)
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == "env")
    }) {
        idx = 1;
        while idx < tokens.len()
            && (tokens[idx].starts_with('-') || tokens[idx].contains('='))
        {
            idx += 1;
        }
    }
    let bin = tokens.get(idx)?.trim();
    if bin.is_empty() {
        return None;
    }
    let stem = Path::new(bin)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(bin);
    if is_non_cdp_browser_stem(stem) {
        return None;
    }
    Some(bin.to_string())
}

#[cfg(not(windows))]
fn linux_desktop_application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(PathBuf::from(&home).join(".local/share/applications"));
        dirs.push(PathBuf::from(&home).join(".local/share/flatpak/exports/share/applications"));
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));
    dirs.push(PathBuf::from("/var/lib/snapd/desktop/applications"));
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs
}

fn detect_chromium_compatible_browser() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        // 1. Respect the user's configured default HTTPS browser via Windows registry first.
        if let Ok(out) = std::process::Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice",
                "/v",
                "ProgId",
            ])
            .output()
        {
            if out.status.success() {
                let txt = String::from_utf8_lossy(&out.stdout);
                if let Some(prog_id) = txt
                    .lines()
                    .find(|l| l.contains("ProgId"))
                    .and_then(|l| l.split_whitespace().last())
                {
                    let key = format!(r"HKCR\{}\shell\open\command", prog_id);
                    if let Ok(cmd_out) = std::process::Command::new("reg")
                        .args(["query", &key, "/ve"])
                        .output()
                    {
                        if cmd_out.status.success() {
                            let cmd_txt = String::from_utf8_lossy(&cmd_out.stdout);
                            if let Some(line) = cmd_txt.lines().find(|l| l.contains("REG_")) {
                                if let Some(idx) = line.find("REG_") {
                                    let after = &line[idx..];
                                    if let Some(val) =
                                        after.split_once(char::is_whitespace).map(|(_, r)| r.trim())
                                    {
                                        if let Some(exe) = extract_exe_from_shell_open_cmd(val) {
                                            let stem = exe
                                                .file_stem()
                                                .and_then(|s| s.to_str())
                                                .unwrap_or("")
                                                .to_ascii_lowercase();
                                            if !stem.contains("firefox") && !stem.contains("iexplore")
                                            {
                                                return Some(exe);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // 2. Fallback to built-in Windows Edge binary.
        for env_key in ["ProgramFiles(x86)", "ProgramFiles"] {
            if let Ok(base) = std::env::var(env_key) {
                let edge = PathBuf::from(base)
                    .join("Microsoft")
                    .join("Edge")
                    .join("Application")
                    .join("msedge.exe");
                if edge.is_file() {
                    return Some(edge);
                }
            }
        }
    }

    #[cfg(not(windows))]
    {
        let app_dirs = linux_desktop_application_dirs();

        // 1. Respect the user's configured default desktop browser via freedesktop xdg-settings.
        if let Ok(out) = std::process::Command::new("xdg-settings")
            .args(["get", "default-web-browser"])
            .output()
        {
            if out.status.success() {
                let desktop_id = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if desktop_id.ends_with(".desktop") {
                    for dir in &app_dirs {
                        let candidate = dir.join(&desktop_id);
                        if let Ok(raw) = std::fs::read_to_string(&candidate) {
                            if let Some(bin) = parse_desktop_browser_exec(&raw, false) {
                                if let Some(path) = resolve_unix_executable(&bin) {
                                    return Some(path);
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2. Scan installed freedesktop `WebBrowser` `.desktop` entries for any Chromium-family
        //    browser (covers system-installed browsers regardless of vendor package name).
        let mut desktop_candidates: Vec<PathBuf> = Vec::new();
        for dir in &app_dirs {
            let Ok(rd) = std::fs::read_dir(dir) else {
                continue;
            };
            let mut entries: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("desktop"))
                .collect();
            entries.sort();
            for p in entries {
                if let Ok(raw) = std::fs::read_to_string(&p) {
                    if let Some(bin) = parse_desktop_browser_exec(&raw, true) {
                        if let Some(exe) = resolve_unix_executable(&bin) {
                            desktop_candidates.push(exe);
                        }
                    }
                }
            }
        }
        // Prefer direct system binaries (e.g. /usr/bin/*) over sandboxed wrappers when both exist.
        if let Some(direct) = desktop_candidates
            .iter()
            .find(|p| !p.to_string_lossy().starts_with("/snap/"))
        {
            return Some(direct.clone());
        }
        if let Some(first) = desktop_candidates.into_iter().next() {
            return Some(first);
        }

        // 3. Check Debian/Ubuntu `x-www-browser` system alternative when it points to a CDP browser.
        if let Some(alt_path) = resolve_unix_executable("x-www-browser") {
            let resolved = std::fs::canonicalize(&alt_path).unwrap_or(alt_path);
            let stem = resolved
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if !is_non_cdp_browser_stem(stem) {
                return Some(resolved);
            }
        }

        // 4. Direct PATH fallback for common open-source / Chromium-derived binaries.
        for bin in [
            "chromium",
            "chromium-browser",
            "brave-browser",
            "microsoft-edge",
            "vivaldi",
        ] {
            if let Some(exe) = resolve_unix_executable(bin) {
                return Some(exe);
            }
        }
    }
    None
}

pub async fn run_browser_bridge(opts: BrowserBridgeOptions) -> Result<()> {
    let bridge_port = kv_core::grounding::browser_bridge::configured_bridge_port();
    let ext_dir = find_browser_bridge_extension_dir();
    let profile_dir = managed_browser_profile_dir();

    if opts.launch {
        let Some(browser_exe) = detect_chromium_compatible_browser() else {
            anyhow::bail!(
                "No Chromium-compatible desktop browser found automatically. Launch your browser manually with --user-data-dir=<dir> --remote-debugging-port={}",
                opts.port
            );
        };
        let _ = std::fs::create_dir_all(&profile_dir);
        let mut cmd = std::process::Command::new(&browser_exe);
        cmd.arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg(format!("--remote-debugging-port={}", opts.port))
            .arg("--no-first-run")
            .arg("--no-default-browser-check");
        if let Some(ref url) = opts.url {
            if !url.trim().is_empty() {
                cmd.arg(url.trim());
            }
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;

        if opts.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "ok": true,
                    "launched": true,
                    "browser": browser_exe,
                    "profile_dir": profile_dir,
                    "cdp_port": opts.port,
                    "url": opts.url,
                }))?
            );
        } else {
            println!("Launched managed browser with local CDP:");
            println!("  Browser : {}", browser_exe.display());
            println!("  Profile : {}", profile_dir.display());
            println!("  CDP Port: 127.0.0.1:{}", opts.port);
            println!("  `inspect_dom` will attach automatically (~15 ms exact DOM geometry).");
        }
        return Ok(());
    }

    let (ext_health, cdp_ports) = tokio::join!(
        async {
            match bridge_port {
                Some(p) => kv_core::grounding::browser_bridge::probe_bridge_health(p).await,
                None => None,
            }
        },
        kv_core::grounding::dom::probe_cdp_ports_open(),
    );

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "bridge_port": bridge_port,
                "extension_bridge": ext_health,
                "cdp_ports": cdp_ports,
                "extension_dir": ext_dir,
                "managed_profile_dir": profile_dir,
            }))?
        );
        return Ok(());
    }

    println!("KV-Dive Browser DOM Bridge");
    println!(
        "  Extension bridge: {}",
        match (&ext_health, bridge_port) {
            (Some(h), _) if h.connected => format!(
                "CONNECTED ({} client(s) on ws://127.0.0.1:{}/ws)",
                h.clients, h.port
            ),
            (Some(h), _) => format!("LISTENING (0 extensions connected on 127.0.0.1:{})", h.port),
            (None, Some(p)) => format!(
                "NOT RUNNING (kv-dive starts ws://127.0.0.1:{}/ws automatically when running)",
                p
            ),
            (None, None) => "DISABLED (DIVE_BROWSER_BRIDGE_PORT=0)".into(),
        }
    );
    println!(
        "  Local CDP ports : {}",
        if cdp_ports.is_empty() {
            "none open (checked 9222, 9223, 9229)".into()
        } else {
            format!("{:?}", cdp_ports)
        }
    );
    if let Some(dir) = ext_dir {
        println!("  Extension folder: {}", dir.display());
    }
    println!();
    println!("Option A — Everyday default browser (one-time, zero restart):");
    println!("  1. Open your browser's Extensions page -> enable Developer mode.");
    println!("  2. Click 'Load unpacked' and select the `integrations/browser-bridge` directory.");
    println!("  3. Keep KV-Dive running; badge turns ON automatically (read-only, no form values read).");
    println!();
    println!("Option B — Instant zero-extension managed browser:");
    println!("  kv-dive browser-bridge --launch");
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
            asr_preset: Some("dashscope-omni".into()),
            asr_api_key: Some("test-asr-token".into()),
        };
        let fallback = EngineConfig::default();
        let resolved = resolve_init_provider_non_interactive(&opts, &fallback).unwrap();
        assert_eq!(resolved.preset_id, Some("dashscope"));
        assert_eq!(resolved.worker_preset, Some(WorkerAdapterKind::ClaudeCode));
        assert_eq!(
            resolved.asr_preset.as_ref().map(|a| a.backend),
            Some("omni-chat")
        );
        assert_eq!(
            resolved.asr_preset.as_ref().map(|a| a.model),
            Some("qwen-omni-turbo")
        );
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

    fn mk_mcp_test_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "kv-mcp-install-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn mcp_install_json_clients_fresh_merge_idempotent_and_dry_run() {
        let cfg = EngineConfig {
            kvmem_url: "http://127.0.0.1:18200".into(),
            model: "local-vl".into(),
            ..Default::default()
        };

        for (client, fname) in [
            (McpClientKind::ClaudeCode, ".claude.json"),
            (McpClientKind::Cursor, "mcp.json"),
            (McpClientKind::Windsurf, "mcp_config.json"),
        ] {
            let dir = mk_mcp_test_dir(client.as_str());
            let target = dir.join("nested").join(fname);

            // 1. Dry-run on missing file writes nothing
            let dry = install_mcp_config_to_path(
                client,
                &target,
                "/usr/bin/kv-dive",
                &cfg,
                true,
            )
            .unwrap();
            assert_eq!(dry.status, McpInstallStatus::Created);
            assert!(dry.dry_run);
            assert!(!target.exists());
            assert!(dry.backup_path.is_none());

            // 2. Fresh install creates file with 0600 on Unix
            let fresh = install_mcp_config_to_path(
                client,
                &target,
                "/usr/bin/kv-dive",
                &cfg,
                false,
            )
            .unwrap();
            assert_eq!(fresh.status, McpInstallStatus::Created);
            assert!(target.is_file());
            assert!(fresh.backup_path.is_none());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }

            // 3. Re-install with identical config is idempotent (Unchanged, no .bak)
            let idem = install_mcp_config_to_path(
                client,
                &target,
                "/usr/bin/kv-dive",
                &cfg,
                false,
            )
            .unwrap();
            assert_eq!(idem.status, McpInstallStatus::Unchanged);
            assert!(idem.backup_path.is_none());

            // 4. Existing file with other servers + unrelated keys: preserves them and writes .bak
            let existing = serde_json::json!({
                "theme": "dark",
                "numStartups": 7,
                "mcpServers": {
                    "filesystem": { "command": "npx", "args": ["-y", "fs-mcp"] }
                }
            });
            std::fs::write(&target, serde_json::to_string_pretty(&existing).unwrap()).unwrap();

            let merged = install_mcp_config_to_path(
                client,
                &target,
                "/usr/bin/kv-dive",
                &cfg,
                false,
            )
            .unwrap();
            assert_eq!(merged.status, McpInstallStatus::Updated);
            let bak = merged.backup_path.expect("expected timestamped .bak backup");
            assert!(bak.is_file());
            assert!(bak.to_string_lossy().ends_with(".bak"));

            let parsed: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
            assert_eq!(parsed["theme"], "dark");
            assert_eq!(parsed["numStartups"], 7);
            assert_eq!(parsed["mcpServers"]["filesystem"]["command"], "npx");
            assert_eq!(parsed["mcpServers"]["kv-dive"]["command"], "/usr/bin/kv-dive");
            assert_eq!(parsed["mcpServers"]["kv-dive"]["args"][0], "--mcp");

            // 5. Invalid JSON fails closed without clobbering
            std::fs::write(&target, "{ broken json").unwrap();
            assert!(install_mcp_config_to_path(
                client,
                &target,
                "/usr/bin/kv-dive",
                &cfg,
                false
            )
            .is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "{ broken json");

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn mcp_install_codex_toml_fresh_existing_idempotent_and_dry_run() {
        let dir = mk_mcp_test_dir("codex");
        let target = dir.join("config.toml");
        let cfg = EngineConfig {
            kvmem_url: "https://api.openai.com/v1".into(),
            api_mode: LlmApiMode::OpenAiResponses,
            model: "gpt-4o".into(),
            ..Default::default()
        };

        // 1. Dry-run writes zero files
        let dry = install_mcp_config_to_path(
            McpClientKind::Codex,
            &target,
            "/opt/bin/kv-dive",
            &cfg,
            true,
        )
        .unwrap();
        assert_eq!(dry.status, McpInstallStatus::Created);
        assert!(!target.exists());
        assert!(dry.merged_content.contains("[mcp_servers.kv-dive]"));
        assert!(dry.merged_content.contains("DIVE_API_MODE = \"openai_responses\""));
        assert!(dry
            .merged_content
            .contains("env_vars = [\"KVMEM_API_KEY\", \"OPENAI_API_KEY\"]"));
        assert!(!dry.merged_content.contains("${OPENAI_API_KEY}"));

        // 2. Fresh write
        let created = install_mcp_config_to_path(
            McpClientKind::Codex,
            &target,
            "/opt/bin/kv-dive",
            &cfg,
            false,
        )
        .unwrap();
        assert_eq!(created.status, McpInstallStatus::Created);
        assert!(target.is_file());

        // 3. Idempotent re-install
        let idem = install_mcp_config_to_path(
            McpClientKind::Codex,
            &target,
            "/opt/bin/kv-dive",
            &cfg,
            false,
        )
        .unwrap();
        assert_eq!(idem.status, McpInstallStatus::Unchanged);
        assert!(idem.backup_path.is_none());

        // 4. Existing TOML with comments, top-level keys, other servers, and old kv-dive block
        let existing_toml = r#"# User Codex configuration
model = "o3"

[mcp_servers.github]
command = "gh"
args = ["mcp"]

[mcp_servers.kv-dive]
command = "/old/path/kv-dive"
args = ["--mcp"]

[mcp_servers.kv-dive.env]
KVMEM_URL = "http://127.0.0.1:18200"

[mcp_servers.docs]
command = "docs-mcp"
"#;
        std::fs::write(&target, existing_toml).unwrap();

        let updated = install_mcp_config_to_path(
            McpClientKind::Codex,
            &target,
            "/new/path/kv-dive",
            &cfg,
            false,
        )
        .unwrap();
        assert_eq!(updated.status, McpInstallStatus::Updated);
        let bak = updated.backup_path.expect("expected .bak backup");
        assert!(bak.is_file());
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), existing_toml);

        let final_toml = std::fs::read_to_string(&target).unwrap();
        assert!(final_toml.contains("# User Codex configuration"));
        assert!(final_toml.contains("model = \"o3\""));
        assert!(final_toml.contains("[mcp_servers.github]"));
        assert!(final_toml.contains("[mcp_servers.docs]"));
        assert!(final_toml.contains("command = \"/new/path/kv-dive\""));
        assert!(!final_toml.contains("/old/path/kv-dive"));
        assert_eq!(final_toml.matches("[mcp_servers.kv-dive]").count(), 1);
        assert_eq!(final_toml.matches("[mcp_servers.kv-dive.env]").count(), 1);

        // Second run on the merged file is strictly idempotent
        let idem2 = install_mcp_config_to_path(
            McpClientKind::Codex,
            &target,
            "/new/path/kv-dive",
            &cfg,
            false,
        )
        .unwrap();
        assert_eq!(idem2.status, McpInstallStatus::Unchanged);
        assert!(idem2.backup_path.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_desktop_browser_exec_accepts_cdp_web_browsers_and_skips_gecko_or_hidden() {
        let cdp_desktop = r#"[Desktop Entry]
Type=Application
Name=My Chromium Browser
Categories=Network;WebBrowser;
Exec=env MOZ_FOO=1 /usr/bin/my-chromium-stable %U
"#;
        assert_eq!(
            parse_desktop_browser_exec(cdp_desktop, true).as_deref(),
            Some("/usr/bin/my-chromium-stable")
        );

        let gecko_desktop = r#"[Desktop Entry]
Type=Application
Name=Firefox Web Browser
Categories=Network;WebBrowser;
Exec=/usr/bin/firefox %u
"#;
        assert_eq!(parse_desktop_browser_exec(gecko_desktop, true), None);
        assert_eq!(parse_desktop_browser_exec(gecko_desktop, false), None);

        let hidden_desktop = r#"[Desktop Entry]
Type=Application
NoDisplay=true
Categories=Network;WebBrowser;
Exec=/usr/bin/chromium %U
"#;
        assert_eq!(parse_desktop_browser_exec(hidden_desktop, true), None);

        let non_browser_desktop = r#"[Desktop Entry]
Type=Application
Name=Editor
Categories=Utility;TextEditor;
Exec=/usr/bin/gedit %U
"#;
        assert_eq!(parse_desktop_browser_exec(non_browser_desktop, true), None);
    }

    #[test]
    fn bugreport_markdown_scrubs_home_paths_and_api_keys() {
        let cfg = EngineConfig {
            kvmem_url: "https://api.deepseek.com".into(),
            model: "deepseek-chat".into(),
            ..Default::default()
        };
        let synthetic_tok = ["sk", "unitTestToken987654"].join("-");
        let synthetic_home = ["/", "Users", "/alice"].concat();
        let report = DoctorReport {
            version: "0.3.2".into(),
            ok: true,
            checks: vec![DoctorCheck {
                id: "permissions".into(),
                status: "ok".into(),
                summary: format!(
                    "loaded {}/.config/kv-dive/settings.json with {}",
                    synthetic_home, synthetic_tok
                ),
                fix: None,
            }],
            config: RuntimeConfigSnapshot::from_engine_config(&cfg),
        };
        let md = render_bugreport_markdown(&report, &[]);
        assert!(md.contains("KV-Dive Diagnostic Bundle"));
        assert!(!md.contains(&synthetic_tok));
        assert!(md.contains("<SECRET>") || md.contains("<redacted-key>"));
        assert!(!md.contains(&synthetic_home));
        assert!(md.contains("issues/new?template=bug_report.yml"));
    }
}
