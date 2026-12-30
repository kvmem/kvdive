//! Structured CLI argument definition (`clap`) and setup/diagnostics subcommands.

pub mod eval;
pub mod modes;
pub mod replay;
pub mod setup;

use clap::{Parser, Subcommand};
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

    /// Start interactive non-blocking terminal chat mode
    #[arg(long)]
    pub chat: bool,

    /// Start stdio JSON-RPC 2.0 MCP server (16 fast/full desktop tools)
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

    /// Explicitly enable HUD overlay during `--eval-server`
    #[arg(long)]
    pub hud: bool,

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
        /// Built-in provider preset: openai, anthropic, dashscope, openrouter, deepseek, ollama, llama-server, kvmem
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
        /// Optional slow-brain CLI adapter preset: claude-code, codex, opencode, dsh
        #[arg(long)]
        worker: Option<String>,
    },
    /// Print ready-to-paste MCP client configuration for Claude Code, Codex CLI, Cursor, or generic stdio MCP
    McpConfig {
        /// Target MCP client format: generic (default), claude-code, codex, cursor
        #[arg(long, default_value = "generic")]
        client: String,
    },
    /// Run comprehensive environment, permissions, LLM, audio, and safety diagnostics
    Doctor {
        /// Output machine-readable JSON diagnostics
        #[arg(long)]
        json: bool,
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

        let m = CliArgs::try_parse_from(["kv-dive", "mcp-config", "--client", "claude-code"]).unwrap();
        assert!(matches!(
            m.command,
            Some(CliCommand::McpConfig { ref client }) if client == "claude-code"
        ));

        let d = CliArgs::try_parse_from(["kv-dive", "doctor", "--json"]).unwrap();
        assert!(matches!(d.command, Some(CliCommand::Doctor { json: true })));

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
    }
}
