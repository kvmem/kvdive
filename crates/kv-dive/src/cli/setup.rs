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
        println!("         - For voice (`--mic`), run: bash scripts/setup-linux.sh (add --mirror in CN; assets saved under {})", audio_dir.display());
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
}
