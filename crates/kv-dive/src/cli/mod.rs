//! Structured CLI argument definition (`clap`) and setup/diagnostics subcommands.

pub mod audit;
pub mod eval;
pub mod modes;
pub mod omni_duplex;
pub mod replay;
pub mod routine;
pub mod setup;

use clap::{Parser, Subcommand};
use routine::RoutineCommand;
use std::path::PathBuf;

/// Native Rust local voice & MCP desktop agent powered by KVMem.
#[derive(Debug, Parser)]
#[command(
    name = "kv-dive",
    version,
    about = "Native Rust local voice & MCP desktop agent",
    disable_version_flag = false
)]
pub struct CliArgs {
    /// Start full-duplex local voice assistant (default when no mode flag or subcommand is given)
    #[arg(long)]
    pub mic: bool,

    /// Start native full-duplex MiniCPM-o 5.5 audio/screen streaming mode (`DIVE_OMNI_WS`)
    #[arg(long)]
    pub omni_duplex: bool,

    /// Stream a local WAV file into native full-duplex MiniCPM-o 5.5 (`DIVE_OMNI_WS`) and print JSON report
    #[arg(long, value_name = "PATH")]
    pub omni_duplex_wav: Option<PathBuf>,

    /// Start interactive non-blocking terminal chat mode
    #[arg(long)]
    pub chat: bool,

    /// Start stdio JSON-RPC 2.0 MCP server (18 fast/full desktop tools)
    #[arg(long)]
    pub mcp: bool,

    /// Execute a single natural-language desktop command and print JSON outcome
    #[arg(long, value_name = "TASK")]
    pub run: Option<String>,

    /// Warm KVMem lanes before running `--run`
    #[arg(long)]
    pub warm: bool,

    /// Start line-delimited JSON evaluation server
    #[arg(long)]
    pub eval_server: bool,

    /// Verify KVMem endpoint, display, and local audio assets
    #[arg(long)]
    pub check: bool,

    /// List available microphone input devices
    #[arg(long)]
    pub list_inputs: bool,

    /// Run local VAD + ASR probe on a 16 kHz mono WAV file
    #[arg(long, num_args = 0..=1, default_missing_value = "")]
    pub test_audio: Option<String>,

    /// Replay a mono/stereo 16 kHz or 48 kHz WAV through the live VAD + ASR + repair pipeline (prints JSON)
    #[arg(long, value_name = "PATH")]
    pub replay_wav: Option<PathBuf>,

    /// Optional comma-separated visible screen/workspace terms for `--replay-wav` ASR repair
    #[arg(long, value_name = "TERMS")]
    pub context_vocab: Option<String>,

    /// Disable desktop HUD overlay
    #[arg(long)]
    pub headless: bool,

    /// Hide the Windows console window for tray/desktop usage (auto-enabled on double-click)
    #[arg(long)]
    pub no_console: bool,

    /// Explicitly enable HUD overlay during `--eval-server`
    #[arg(long)]
    pub hud: bool,

    /// Enable streaming line-by-line Action DSL fast-lane on pure-visual surfaces (`DIVE_FAST_DSL=auto`)
    #[arg(long)]
    pub fast_dsl: bool,

    /// Enable OS speaker-loopback system audio transcription (`DIVE_SYSTEM_AUDIO=1`)
    #[arg(long)]
    pub system_audio: bool,

    /// Listen to OS speaker loopback for N seconds (1..10), print JSON transcript summary, and exit
    #[arg(long, value_name = "SECS")]
    pub system_audio_probe: Option<u64>,

    /// Print effective validated runtime configuration as JSON and exit
    #[arg(long)]
    pub dump_config: bool,

    /// Internal Linux input-reaper helper process
    #[arg(long, hide = true)]
    pub input_reaper: bool,

    #[command(subcommand)]
    pub command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
pub enum CliCommand {
    /// Initialize user settings, provider preset, workspace folder, and verify readiness
    Init {
        /// Skip interactive prompts and apply defaults (or the chosen --preset)
        #[arg(long, short = 'y')]
        yes: bool,
        /// Overwrite existing settings.json if present (otherwise merges provider fields cleanly)
        #[arg(long)]
        force: bool,
        /// Optional custom path for settings.json
        #[arg(long)]
        settings_path: Option<PathBuf>,
        /// Built-in provider preset: kvmem, deepseek, gemini, zhipu, dashscope, openai, anthropic, openrouter, ollama, llama-server, minicpm-o
        #[arg(long)]
        preset: Option<String>,
        /// Override model endpoint base URL
        #[arg(long)]
        url: Option<String>,
        /// Override default model ID
        #[arg(long)]
        model: Option<String>,
        /// Override wire protocol: openai_compatible, openai_responses, anthropic_messages
        #[arg(long)]
        api_mode: Option<String>,
        /// Optional API key (stored via Windows DPAPI or Linux chmod 0600)
        #[arg(long)]
        api_key: Option<String>,
        /// Optional slow-brain CLI adapter preset: claude-code, codex, antigravity, opencode, dsh
        #[arg(long)]
        worker: Option<String>,
        /// Optional high-accuracy cloud/Omni or local ASR preset: minicpm-o, dashscope-omni, siliconflow, groq, openai-whisper, local-whisper, sensevoice
        #[arg(long)]
        asr_preset: Option<String>,
        /// Optional ASR API key for cloud/Omni voice transcription (stored via Windows DPAPI or Unix chmod 0600)
        #[arg(long)]
        asr_api_key: Option<String>,
    },
    /// Print or safely auto-install MCP client configuration for Claude Code, Codex CLI, Antigravity, OpenCode, Cursor, Windsurf, or generic stdio MCP
    McpConfig {
        /// Target MCP client format: generic (default), claude-code, codex, antigravity, opencode, cursor, windsurf
        #[arg(long, default_value = "generic")]
        client: String,
        /// Safely merge KV-Dive into the target client config (creates a timestamped .bak backup when updating)
        #[arg(long)]
        install: bool,
        /// Preview the target path and merged configuration without writing any files
        #[arg(long)]
        dry_run: bool,
        /// Optional explicit target config file path (overrides default client config path)
        #[arg(long)]
        config_path: Option<PathBuf>,
    },
    /// Manage and run declarative parameterized desktop routines (list, show, init, validate, run)
    Routine {
        #[command(subcommand)]
        action: RoutineCommand,
    },
    /// List or restore pre-edit workspace file rollback snapshots safely
    Undo {
        /// List available rollback snapshots (newest first)
        #[arg(long)]
        list: bool,
        /// Specific snapshot ID to restore (defaults to the most recent snapshot)
        #[arg(long)]
        id: Option<String>,
        /// Validate snapshot integrity and preview files to restore without modifying disk
        #[arg(long)]
        dry_run: bool,
        /// Confirm restore without prompting (accepted for convenience; restore applies immediately unless --dry-run is set)
        #[arg(long, short = 'y')]
        yes: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Override snapshot storage directory
        #[arg(long)]
        snapshot_dir: Option<PathBuf>,
    },
    /// Inspect recent sanitized JSONL audit trail entries
    Audit {
        /// Number of most recent audit entries to display (default: 20)
        #[arg(long, default_value_t = 20)]
        tail: usize,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Override audit JSONL file path
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Inspect Browser DOM Bridge status (extension + local CDP) or launch a managed CDP browser
    BrowserBridge {
        /// Launch a dedicated persistent browser profile with local remote-debugging enabled
        #[arg(long)]
        launch: bool,
        /// Optional initial URL to open when used with --launch
        #[arg(long)]
        url: Option<String>,
        /// Localhost remote-debugging port for --launch (default: 9222)
        #[arg(long, default_value_t = 9222)]
        port: u16,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Run comprehensive environment, permissions, LLM, audio, and safety diagnostics
    Doctor {
        /// Output machine-readable JSON diagnostics
        #[arg(long)]
        json: bool,
    },
    /// Check whether a newer KV-Dive release is available and print the platform upgrade command
    Update {
        /// Check only without modifying installed binaries (default behavior)
        #[arg(long, default_value_t = true)]
        check: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Generate a PII-scrubbed Markdown diagnostic bundle ready to paste into a GitHub Issue
    Bugreport {
        /// Number of recent anonymized turn trace summaries to include (default: 3)
        #[arg(long, default_value_t = 3)]
        last: usize,
        /// Optional file path to write the Markdown report to (prints to stdout when omitted)
        #[arg(long, value_name = "OUT_PATH")]
        out: Option<PathBuf>,
    },
    /// Inspect recent per-turn traces, diagnose latency/KV anomalies, or export anonymized fixtures
    Replay {
        /// Number of recent turns to display (default: 15)
        #[arg(long, default_value_t = 15)]
        last: usize,
        /// Explicit path to a turns.jsonl trace file (defaults to platform trace path)
        #[arg(long)]
        file: Option<PathBuf>,
        /// Sort displayed turns by slowest total elapsed_ms first
        #[arg(long)]
        slowest: bool,
        /// Show only turns flagged with anomalies (LOW_KV_HIT, SLOW_TTFA, TOOL_ERROR, etc.)
        #[arg(long)]
        anomalies: bool,
        /// Output machine-readable JSON summary and turn details
        #[arg(long)]
        json: bool,
        /// Export selected turns as a PII-scrubbed anonymized regression fixture JSON file
        #[arg(long, value_name = "OUT_PATH")]
        export_fixture: Option<PathBuf>,
    },
}

/// Decide whether to hide the Windows console window for this invocation.
///
/// Returns:
/// - `Some(true)`: force-hide console (`--no-console` or `DIVE_NO_CONSOLE=1`)
/// - `Some(false)`: auto-hide only if standalone double-click console (`GetConsoleProcessList == 1`)
/// - `None`: never hide console (CLI subcommands, `--mcp`, `--chat`, `--run`, diagnostics, etc.)
#[cfg(any(windows, test))]
pub fn should_hide_windows_console_with_env(args: &CliArgs, env_no_console: bool) -> Option<bool> {
    if args.command.is_some()
        || args.chat
        || args.mcp
        || args.eval_server
        || args.check
        || args.list_inputs
        || args.dump_config
        || args.input_reaper
        || args.omni_duplex_wav.is_some()
        || args.run.is_some()
        || args.test_audio.is_some()
        || args.replay_wav.is_some()
        || args.system_audio_probe.is_some()
    {
        return None;
    }
    if args.no_console || env_no_console {
        return Some(true);
    }
    if !args.headless {
        return Some(false);
    }
    None
}

#[cfg(windows)]
pub fn should_hide_windows_console(args: &CliArgs) -> Option<bool> {
    let env_no_console = std::env::var("DIVE_NO_CONSOLE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    should_hide_windows_console_with_env(args, env_no_console)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_legacy_flags_and_new_subcommands() {
        let a = CliArgs::try_parse_from(["kv-dive", "--mcp", "--headless"]).unwrap();
        assert!(a.mcp && a.headless);

        let b = CliArgs::try_parse_from(["kv-dive", "--run", "open calc", "--warm"]).unwrap();
        assert_eq!(b.run.as_deref(), Some("open calc"));
        assert!(b.warm);

        let c = CliArgs::try_parse_from([
            "kv-dive", "init", "--preset", "openai", "--worker", "claude-code", "--yes",
        ])
        .unwrap();
        assert!(matches!(
            c.command,
            Some(CliCommand::Init {
                yes: true,
                preset: Some(ref p),
                worker: Some(ref w),
                ..
            }) if p == "openai" && w == "claude-code"
        ));

        let m = CliArgs::try_parse_from([
            "kv-dive",
            "mcp-config",
            "--client",
            "windsurf",
            "--install",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            m.command,
            Some(CliCommand::McpConfig {
                ref client,
                install: true,
                dry_run: true,
                ..
            }) if client == "windsurf"
        ));

        let r = CliArgs::try_parse_from([
            "kv-dive",
            "routine",
            "run",
            "morning-briefing",
            "--param",
            "focus_topic=Q4",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            r.command,
            Some(CliCommand::Routine {
                action: RoutineCommand::Run {
                    ref target,
                    dry_run: true,
                    ..
                }
            }) if target == "morning-briefing"
        ));

        let u = CliArgs::try_parse_from(["kv-dive", "undo", "--list", "--json"]).unwrap();
        assert!(matches!(
            u.command,
            Some(CliCommand::Undo {
                list: true,
                json: true,
                ..
            })
        ));
        let u_yes = CliArgs::try_parse_from(["kv-dive", "undo", "--yes"]).unwrap();
        assert!(matches!(
            u_yes.command,
            Some(CliCommand::Undo {
                yes: true,
                dry_run: false,
                ..
            })
        ));
        let u_y = CliArgs::try_parse_from(["kv-dive", "undo", "-y"]).unwrap();
        assert!(matches!(u_y.command, Some(CliCommand::Undo { yes: true, .. })));

        let au = CliArgs::try_parse_from(["kv-dive", "audit", "--tail", "50", "--json"]).unwrap();
        assert!(matches!(
            au.command,
            Some(CliCommand::Audit {
                tail: 50,
                json: true,
                ..
            })
        ));

        let d = CliArgs::try_parse_from(["kv-dive", "doctor", "--json"]).unwrap();
        assert!(matches!(d.command, Some(CliCommand::Doctor { json: true })));

        let br = CliArgs::try_parse_from([
            "kv-dive",
            "browser-bridge",
            "--launch",
            "--port",
            "9223",
            "--url",
            "https://example.org",
        ])
        .unwrap();
        assert!(matches!(
            br.command,
            Some(CliCommand::BrowserBridge {
                launch: true,
                port: 9223,
                url: Some(ref u),
                json: false,
            }) if u == "https://example.org"
        ));

        let e = CliArgs::try_parse_from(["kv-dive", "--dump-config"]).unwrap();
        assert!(e.dump_config);

        let f = CliArgs::try_parse_from(["kv-dive", "--test-audio"]).unwrap();
        assert_eq!(f.test_audio.as_deref(), Some(""));

        let g = CliArgs::try_parse_from(["kv-dive", "--test-audio", "sample.wav"]).unwrap();
        assert_eq!(g.test_audio.as_deref(), Some("sample.wav"));

        let rw = CliArgs::try_parse_from([
            "kv-dive",
            "--replay-wav",
            "recording.wav",
            "--context-vocab",
            "3. Pending,Status: Draft,Q4_Budget.xlsx",
        ])
        .unwrap();
        assert_eq!(rw.replay_wav, Some(PathBuf::from("recording.wav")));
        assert_eq!(
            rw.context_vocab.as_deref(),
            Some("3. Pending,Status: Draft,Q4_Budget.xlsx")
        );

        let h = CliArgs::try_parse_from([
            "kv-dive",
            "replay",
            "--last",
            "20",
            "--anomalies",
            "--json",
            "--export-fixture",
            "out.json",
        ])
        .unwrap();
        assert!(matches!(
            h.command,
            Some(CliCommand::Replay {
                last: 20,
                anomalies: true,
                json: true,
                export_fixture: Some(_),
                ..
            })
        ));

        let desktop_default = CliArgs::try_parse_from(["kv-dive"]).unwrap();
        assert_eq!(
            should_hide_windows_console_with_env(&desktop_default, false),
            Some(false)
        );
        assert_eq!(
            should_hide_windows_console_with_env(&desktop_default, true),
            Some(true)
        );
        let mic_no_console = CliArgs::try_parse_from(["kv-dive", "--mic", "--no-console"]).unwrap();
        assert_eq!(
            should_hide_windows_console_with_env(&mic_no_console, false),
            Some(true)
        );
        let mic_headless = CliArgs::try_parse_from(["kv-dive", "--mic", "--headless"]).unwrap();
        assert_eq!(
            should_hide_windows_console_with_env(&mic_headless, false),
            None
        );
        assert_eq!(should_hide_windows_console_with_env(&a, false), None);
        assert_eq!(should_hide_windows_console_with_env(&b, false), None);
        assert_eq!(should_hide_windows_console_with_env(&d, false), None);
        assert_eq!(should_hide_windows_console_with_env(&e, false), None);
    }
}
