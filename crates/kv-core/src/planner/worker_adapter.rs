//! Pluggable slow-brain `WorkerAdapter` abstraction decoupling KV-Dive's delegation,
//! live HUD streaming, 4-signal stall watchdog, and `:18201/mcp` desktop bridge from
//! any single CLI agent convention.
//!
//! Built-in first-class adapters:
//! - `dsh`: preserves 100% backward compatibility with existing DSH NDJSON configs
//! - `claude-code`: temp `0600` `--mcp-config`, `stream-json` parsing, stdin prompt, proxy isolation
//! - `codex`: `codex exec --json --skip-git-repo-check -`, `-c mcp_servers.kvdive.*` with env bearer token, stdin prompt
//! - `antigravity`: `agy --output-format stream-json --resume <id> --print <prompt>`, NDJSON event parsing, proxy isolation
//! - `opencode`: `opencode run --format json`, env MCP bridge, JSON/text parsing
//! - `generic`: arbitrary CLI agents with `{prompt}` or stdin transport and generic JSONL/plain parsing

use crate::types::{
    WorkerAdapterKind, WorkerConfig, WorkerPromptTransport, WorkerProxyPolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Backend-agnostic live stream event normalized from any slow-brain CLI's stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerEvent {
    StepStart {
        step: u64,
    },
    Thinking {
        text: String,
    },
    ToolCall {
        name: String,
        args_json: String,
        summary: String,
        is_productive: bool,
    },
    ToolResult {
        ok: bool,
        snippet: String,
    },
    AssistantText {
        text: String,
    },
    FinalSummary {
        text: String,
        session_id: Option<String>,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
    },
    SessionId {
        id: String,
    },
    Error {
        message: String,
    },
    PlainLine {
        text: String,
    },
}

/// RAII MCP configuration guard supporting both ephemeral `0600` temp files (Claude Code
/// `--mcp-config`, OpenCode `OPENCODE_CONFIG`) and safe workspace overlays (Antigravity
/// `<workdir>/.agents/mcp_config.json` preserving & restoring any existing user config on drop).
#[derive(Debug)]
pub struct TempMcpConfigGuard {
    path: PathBuf,
    original_bytes: Option<Vec<u8>>,
    created_dir: Option<PathBuf>,
}

impl TempMcpConfigGuard {
    pub fn write_mcp_json(payload: &Value) -> Result<Self, String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "kvdive-mcp-{}-{}-{}.json",
            std::process::id(),
            seq,
            nanos
        ));
        let text = serde_json::to_string_pretty(payload)
            .map_err(|e| format!("serialize temp mcp config failed: {e}"))?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)
                .and_then(|mut f| f.write_all(text.as_bytes()))
                .map_err(|e| format!("write temp mcp config '{}' failed: {e}", path.display()))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&path, text.as_bytes())
                .map_err(|e| format!("write temp mcp config '{}' failed: {e}", path.display()))?;
        }
        Ok(Self {
            path,
            original_bytes: None,
            created_dir: None,
        })
    }

    /// Overlay `mcpServers.<server_key>` into `<workdir>/.agents/mcp_config.json` with
    /// owner-only permissions (`0600` on Unix) and restore exact original bytes (or delete
    /// the ephemeral file & empty `.agents/` dir) automatically when dropped.
    pub fn write_workspace_agents_overlay(
        workdir: &Path,
        server_key: &str,
        server_entry: Value,
    ) -> Result<Self, String> {
        let agents_dir = workdir.join(".agents");
        let created_dir = if !agents_dir.exists() {
            std::fs::create_dir_all(&agents_dir).map_err(|e| {
                format!(
                    "create workspace .agents dir '{}' failed: {e}",
                    agents_dir.display()
                )
            })?;
            Some(agents_dir.clone())
        } else {
            None
        };
        let path = agents_dir.join("mcp_config.json");
        let original_bytes = if path.exists() {
            Some(std::fs::read(&path).map_err(|e| {
                format!(
                    "read existing workspace mcp_config '{}' failed: {e}",
                    path.display()
                )
            })?)
        } else {
            None
        };

        let mut root: Value = match original_bytes.as_deref() {
            Some(raw) => {
                let s = String::from_utf8_lossy(raw);
                let trimmed = s.trim_start_matches('\u{feff}').trim();
                if trimmed.is_empty() {
                    json!({})
                } else {
                    serde_json::from_str::<Value>(trimmed).map_err(|e| {
                        format!(
                            "parse existing '{}' as JSON failed (leaving untouched): {e}",
                            path.display()
                        )
                    })?
                }
            }
            None => json!({}),
        };
        let Some(root_obj) = root.as_object_mut() else {
            return Err(format!(
                "existing '{}' is not a JSON object (leaving untouched)",
                path.display()
            ));
        };
        let servers = root_obj
            .entry("mcpServers".to_string())
            .or_insert_with(|| json!({}));
        let Some(servers_obj) = servers.as_object_mut() else {
            return Err(format!(
                "existing '{}'.mcpServers is not a JSON object (leaving untouched)",
                path.display()
            ));
        };
        servers_obj.insert(server_key.to_string(), server_entry);

        let text = serde_json::to_string_pretty(&root)
            .map_err(|e| format!("serialize workspace mcp_config failed: {e}"))?;
        let tmp = agents_dir.join(format!(
            ".mcp_config.kvdive.{}.tmp",
            std::process::id()
        ));
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)
                .and_then(|mut f| f.write_all(text.as_bytes()))
                .map_err(|e| format!("write temp overlay '{}' failed: {e}", tmp.display()))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, text.as_bytes())
                .map_err(|e| format!("write temp overlay '{}' failed: {e}", tmp.display()))?;
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            if let Some(ref d) = created_dir {
                let _ = std::fs::remove_dir(d);
            }
            return Err(format!(
                "install workspace mcp_config '{}' failed: {e}",
                path.display()
            ));
        }
        Ok(Self {
            path,
            original_bytes,
            created_dir,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempMcpConfigGuard {
    fn drop(&mut self) {
        if let Some(ref orig) = self.original_bytes {
            let _ = std::fs::write(&self.path, orig);
        } else {
            let _ = std::fs::remove_file(&self.path);
            if let Some(ref dir) = self.created_dir {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
}

/// Concrete OS command arguments, environment variables, optional stdin prompt payload,
/// and RAII temp file handles produced by a `WorkerAdapter` right before spawning.
#[derive(Debug)]
pub struct PreparedWorkerLaunch {
    pub adapter_kind: WorkerAdapterKind,
    pub args: Vec<String>,
    pub env_overrides: Vec<(String, String)>,
    pub stdin_prompt: Option<String>,
    pub temp_mcp_guard: Option<TempMcpConfigGuard>,
}

/// How the external slow-brain harness scopes its persisted conversations/sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionScopeMode {
    /// Sessions are bound to `cwd`; resuming from a different directory is rejected by the CLI.
    PerWorkdir,
    /// Conversation/thread IDs are stored globally (KV-Dive still keys by workdir by default).
    GlobalId,
}

impl SessionScopeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PerWorkdir => "per_workdir",
            Self::GlobalId => "global_id",
        }
    }
}

/// How KV-Dive wires its `:18201/mcp` desktop bridge into the slow-brain child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpBridgeMode {
    /// Export `KVDIVE_MCP_URL` & `KVDIVE_MCP_TOKEN` env vars (wrapper script or user config consumes them).
    EnvOnly,
    /// Write an ephemeral `0600` JSON file and pass `--mcp-config <path>` (Claude Code).
    TempMcpJsonFlag,
    /// Splice `-c mcp_servers.kvdive.url=...` + `-c mcp_servers.kvdive.bearer_token_env_var="KVDIVE_MCP_TOKEN"` (Codex).
    CodexConfigFlags,
    /// Safely overlay `mcpServers.kvdive` into `<workdir>/.agents/mcp_config.json` with RAII restore (Antigravity `agy`).
    WorkspaceAgentsJsonOverlay,
    /// Write an ephemeral `0600` OpenCode config JSON and export `OPENCODE_CONFIG` (OpenCode).
    TempOpenCodeConfigEnv,
}

impl McpBridgeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EnvOnly => "env",
            Self::TempMcpJsonFlag => "temp_mcp_json",
            Self::CodexConfigFlags => "codex_flags",
            Self::WorkspaceAgentsJsonOverlay => "workspace_agents_overlay",
            Self::TempOpenCodeConfigEnv => "opencode_config_env",
        }
    }
}

/// Declarative strategy for injecting a persisted session ID into custom or default CLI args.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeStrategy {
    /// Splice `[flag, sid]` before prompt flags (`--print`, `-p`, `{prompt}`, trailing `-`).
    FlagBeforePrompt {
        flag: &'static str,
        existing_flags: &'static [&'static str],
    },
    /// Insert `[subcommand, sid]` directly after `parent` subcommand (e.g. `codex exec resume <id>`),
    /// ensuring each flag in `ensure_flags` is present for non-git workspace resilience.
    SubcommandAfter {
        parent: &'static str,
        subcommand: &'static str,
        ensure_flags: &'static [&'static str],
    },
    /// Expand `{session_id}` placeholder and export `KVDIVE_WORKER_SESSION_ID` without altering flags.
    EnvAndPlaceholderOnly,
}

/// Introspectable capability descriptor reported by every slow-brain adapter (`doctor`, `init`, launch pipeline).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SlowBrainCapabilities {
    pub kind: WorkerAdapterKind,
    pub display_name: &'static str,
    pub default_binary: &'static str,
    pub supports_resume: bool,
    pub session_scope: SessionScopeMode,
    pub mcp_bridge_mode: McpBridgeMode,
    pub default_stdin: bool,
    pub default_kvmem_proxy: bool,
    pub streaming_events: bool,
}

/// Pluggable adapter contract for external slow-brain CLI agents.
///
/// Adapters declare their capabilities (`capabilities`, `resume_strategy`, `default_args`) and
/// implement wire-format parsing (`parse_stream_line`, `extract_summary`); the shared
/// `prepare_launch` default method handles resume-flag injection, MCP bridge wiring, prompt
/// transport, template expansion, and proxy isolation uniformly across all harnesses.
pub trait WorkerAdapter: Send + Sync {
    fn kind(&self) -> WorkerAdapterKind {
        self.capabilities().kind
    }

    /// Declarative capability manifest for this slow-brain harness.
    fn capabilities(&self) -> SlowBrainCapabilities;

    /// Declarative session-resume injection strategy for custom `WorkerConfig.args`.
    fn resume_strategy(&self) -> ResumeStrategy;

    /// Default CLI flags used when `WorkerConfig.args` is empty.
    fn default_args(&self, resume_session_id: Option<&str>) -> Vec<String>;

    /// Whether this adapter prefers UTF-8 piped stdin for prompt delivery by default.
    fn uses_stdin_by_default(&self) -> bool {
        self.capabilities().default_stdin
    }

    /// Whether `OPENAI_BASE_URL` should default to KV-Dive's local KVMem priority proxy
    /// when `WorkerConfig.use_kvmem_proxy == Auto`.
    fn auto_injects_kvmem_proxy(&self) -> bool {
        self.capabilities().default_kvmem_proxy
    }

    /// Prepare concrete launch arguments, env vars, optional stdin prompt, and MCP bridge config.
    fn prepare_launch(
        &self,
        cfg: &WorkerConfig,
        task: &str,
        workdir: &Path,
        proxy_base_url: Option<&str>,
        mcp_bridge: Option<(&str, &str)>,
        resume_session_id: Option<&str>,
    ) -> Result<PreparedWorkerLaunch, String> {
        build_standard_launch(
            self,
            cfg,
            task,
            workdir,
            proxy_base_url,
            mcp_bridge,
            resume_session_id,
        )
    }

    /// Parse one raw stdout line into zero or more normalized `WorkerEvent`s.
    fn parse_stream_line(&self, raw: &str) -> Vec<WorkerEvent>;

    /// Extract the final human-readable summary from captured stdout/stderr lines.
    fn extract_summary(&self, stdout_lines: &[String], stderr_lines: &[String]) -> String;
}

/// Shared launch-preparation pipeline driven declaratively by `WorkerAdapter::capabilities()`
/// and `WorkerAdapter::resume_strategy()`.
fn build_standard_launch<A: WorkerAdapter + ?Sized>(
    adapter: &A,
    cfg: &WorkerConfig,
    task: &str,
    workdir: &Path,
    proxy_base_url: Option<&str>,
    mcp_bridge: Option<(&str, &str)>,
    resume_session_id: Option<&str>,
) -> Result<PreparedWorkerLaunch, String> {
    let caps = adapter.capabilities();
    let clean_sid = clean_resume_session_id(resume_session_id);

    let mut template = if cfg.args.is_empty() {
        adapter.default_args(clean_sid)
    } else {
        let mut custom = cfg.args.clone();
        if let Some(sid) = clean_sid {
            apply_resume_strategy(&mut custom, adapter.resume_strategy(), sid);
        }
        custom
    };
    let use_stdin = should_use_stdin(cfg, caps.default_stdin, &template);

    let mut temp_mcp_guard = None;
    let mut extra_env: Vec<(String, String)> = Vec::new();
    let mcp_enabled = cfg.enable_mcp_bridge.unwrap_or(true);
    if mcp_enabled {
        if let Some((mcp_url, mcp_tok)) = mcp_bridge {
            match caps.mcp_bridge_mode {
                McpBridgeMode::EnvOnly => {}
                McpBridgeMode::TempMcpJsonFlag => {
                    let user_has_mcp_flag = template.iter().any(|a| a == "--mcp-config");
                    if !user_has_mcp_flag {
                        let payload = json!({
                            "mcpServers": {
                                "kvdive": {
                                    "type": "http",
                                    "url": mcp_url,
                                    "headers": {
                                        "Authorization": format!("Bearer {}", mcp_tok)
                                    }
                                }
                            }
                        });
                        let guard = TempMcpConfigGuard::write_mcp_json(&payload)?;
                        let insert_pos = prompt_anchor_index(&template);
                        template.splice(
                            insert_pos..insert_pos,
                            [
                                "--mcp-config".to_string(),
                                guard.path().to_string_lossy().into_owned(),
                            ],
                        );
                        temp_mcp_guard = Some(guard);
                    }
                }
                McpBridgeMode::CodexConfigFlags => {
                    let user_has_kvdive_mcp = template
                        .iter()
                        .any(|a| a.contains("mcp_servers.kvdive."));
                    if !user_has_kvdive_mcp {
                        // Inject `-c` overrides before any trailing `-` stdin marker; keep bearer
                        // token strictly in `KVDIVE_MCP_TOKEN` env var (never in `/proc/cmdline`).
                        let insert_pos = if template.last().map(String::as_str) == Some("-") {
                            template.len() - 1
                        } else {
                            template.len()
                        };
                        let url_cfg =
                            format!("mcp_servers.kvdive.url=\"{}\"", mcp_url.replace('"', ""));
                        let tok_cfg =
                            "mcp_servers.kvdive.bearer_token_env_var=\"KVDIVE_MCP_TOKEN\""
                                .to_string();
                        template.splice(
                            insert_pos..insert_pos,
                            ["-c".into(), url_cfg, "-c".into(), tok_cfg],
                        );
                    }
                }
                McpBridgeMode::WorkspaceAgentsJsonOverlay => {
                    let entry = json!({
                        "serverUrl": mcp_url,
                        "headers": {
                            "Authorization": format!("Bearer {}", mcp_tok)
                        }
                    });
                    match TempMcpConfigGuard::write_workspace_agents_overlay(
                        workdir, "kvdive", entry,
                    ) {
                        Ok(guard) => temp_mcp_guard = Some(guard),
                        Err(e) => {
                            tracing::warn!(
                                "antigravity workspace MCP overlay skipped ({}); falling back to env vars",
                                e
                            );
                        }
                    }
                }
                McpBridgeMode::TempOpenCodeConfigEnv => {
                    let user_has_opencode_cfg = cfg.env.contains_key("OPENCODE_CONFIG")
                        || cfg.env.contains_key("OPENCODE_CONFIG_CONTENT");
                    if !user_has_opencode_cfg {
                        // Keep bearer secret strictly in `KVDIVE_MCP_TOKEN` env var via OpenCode's
                        // `{env:VAR}` substitution; clean up temp file automatically on drop.
                        let payload = json!({
                            "$schema": "https://opencode.ai/config.json",
                            "mcp": {
                                "servers": {
                                    "kvdive": {
                                        "type": "remote",
                                        "url": mcp_url,
                                        "oauth": false,
                                        "headers": {
                                            "Authorization": "Bearer {env:KVDIVE_MCP_TOKEN}"
                                        }
                                    }
                                }
                            }
                        });
                        let guard = TempMcpConfigGuard::write_mcp_json(&payload)?;
                        extra_env.push((
                            "OPENCODE_CONFIG".into(),
                            guard.path().to_string_lossy().into_owned(),
                        ));
                        temp_mcp_guard = Some(guard);
                    }
                }
            }
        }
    }

    let args = expand_template_args(
        &template,
        task,
        workdir,
        proxy_base_url,
        clean_sid,
        use_stdin,
    );
    let mut env_overrides = build_common_env(
        cfg,
        caps.default_kvmem_proxy,
        proxy_base_url,
        mcp_bridge,
        clean_sid,
    );
    env_overrides.extend(extra_env);
    Ok(PreparedWorkerLaunch {
        adapter_kind: caps.kind,
        args,
        env_overrides,
        stdin_prompt: use_stdin.then(|| task.to_string()),
        temp_mcp_guard,
    })
}

/// Resolve the concrete adapter kind from `KVDIVE_WORKER_ADAPTER`, `cfg.adapter`, or `cfg.cmd`.
pub fn resolve_adapter_kind(cfg: &WorkerConfig) -> WorkerAdapterKind {
    if let Ok(raw) = std::env::var("KVDIVE_WORKER_ADAPTER") {
        if let Some(parsed) = WorkerAdapterKind::parse_strict(&raw) {
            if parsed != WorkerAdapterKind::Auto {
                return parsed;
            }
        }
    }
    if cfg.adapter != WorkerAdapterKind::Auto {
        return cfg.adapter;
    }
    infer_adapter_from_cmd(&cfg.cmd)
}

/// Infer adapter kind from a command path or binary name.
pub fn infer_adapter_from_cmd(cmd: &str) -> WorkerAdapterKind {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return WorkerAdapterKind::Generic;
    }
    let basename = Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    let stem = basename
        .strip_suffix(".exe")
        .or_else(|| basename.strip_suffix(".cmd"))
        .or_else(|| basename.strip_suffix(".bat"))
        .or_else(|| basename.strip_suffix(".sh"))
        .unwrap_or(&basename);
    if stem == "claude" || stem == "claude-code" || stem.starts_with("claude-code-") {
        WorkerAdapterKind::ClaudeCode
    } else if stem == "codex" || stem == "codex-cli" || stem.starts_with("codex-") {
        WorkerAdapterKind::Codex
    } else if stem == "agy"
        || stem == "antigravity"
        || stem.starts_with("agy-")
        || stem.starts_with("antigravity-")
    {
        WorkerAdapterKind::Antigravity
    } else if stem == "opencode" || stem == "open-code" {
        WorkerAdapterKind::OpenCode
    } else if stem == "dsh" || stem.starts_with("dsh-") || stem.starts_with("dsh_") {
        WorkerAdapterKind::Dsh
    } else {
        WorkerAdapterKind::Generic
    }
}

pub fn adapter_for_kind(kind: WorkerAdapterKind) -> Box<dyn WorkerAdapter> {
    match kind {
        WorkerAdapterKind::Dsh => Box::new(DshAdapter),
        WorkerAdapterKind::ClaudeCode => Box::new(ClaudeCodeAdapter),
        WorkerAdapterKind::Codex => Box::new(CodexAdapter),
        WorkerAdapterKind::Antigravity => Box::new(AntigravityAdapter),
        WorkerAdapterKind::OpenCode => Box::new(OpenCodeAdapter),
        WorkerAdapterKind::Auto | WorkerAdapterKind::Generic => Box::new(GenericAdapter),
    }
}

pub fn resolve_adapter(cfg: &WorkerConfig) -> Box<dyn WorkerAdapter> {
    adapter_for_kind(resolve_adapter_kind(cfg))
}

/// Return the declarative capability manifest for the resolved slow-brain adapter.
pub fn adapter_capabilities(kind: WorkerAdapterKind) -> SlowBrainCapabilities {
    adapter_for_kind(kind).capabilities()
}

/// Construct a zero-boilerplate preset `WorkerConfig` for a supported slow-brain adapter.
pub fn worker_preset_config(kind: WorkerAdapterKind, cmd_override: Option<&str>) -> WorkerConfig {
    let resolved_kind = if kind == WorkerAdapterKind::Auto {
        cmd_override
            .map(infer_adapter_from_cmd)
            .unwrap_or(WorkerAdapterKind::Generic)
    } else {
        kind
    };
    let caps = adapter_capabilities(resolved_kind);
    let cmd = cmd_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(caps.default_binary)
        .to_string();
    let args = match resolved_kind {
        WorkerAdapterKind::Dsh => vec!["--json".into(), "{prompt}".into()],
        WorkerAdapterKind::ClaudeCode
        | WorkerAdapterKind::Codex
        | WorkerAdapterKind::Antigravity
        | WorkerAdapterKind::OpenCode => Vec::new(), // adapter supplies canonical flags dynamically
        WorkerAdapterKind::Auto | WorkerAdapterKind::Generic => vec!["{prompt}".into()],
    };
    WorkerConfig {
        cmd,
        args,
        workdir: Some("~/KV-Dive-Workspace".into()),
        timeout_sec: 300,
        env: HashMap::new(),
        show_terminal: false,
        proxy_port: None,
        adapter: resolved_kind,
        use_kvmem_proxy: WorkerProxyPolicy::Auto,
        prompt_transport: WorkerPromptTransport::Auto,
        enable_mcp_bridge: Some(true),
        persist_session: Some(true),
    }
}

fn clean_resume_session_id(raw: Option<&str>) -> Option<&str> {
    let sid = raw?.trim();
    if sid.is_empty() || sid.len() > 256 || sid.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(sid)
}

/// Locate the safest index before prompt delivery (`--print {prompt}`, `-p={prompt}`,
/// positional `{prompt}`, or trailing `-`) so injected flags never split a flag from its value.
fn prompt_anchor_index(template: &[String]) -> usize {
    if let Some(pos) = template.iter().position(|a| a.contains("{prompt}")) {
        if pos > 0 && matches!(template[pos - 1].as_str(), "--print" | "-p" | "--prompt") {
            return pos - 1;
        }
        return pos;
    }
    if template.last().map(String::as_str) == Some("-") {
        return template.len() - 1;
    }
    template.len()
}

/// Splice `[flag, sid]` into an adapter argv template before prompt flags/placeholders,
/// skipping if `{session_id}` placeholder or any equivalent flag is already present.
fn inject_flag_before_prompt(
    template: &mut Vec<String>,
    flag: &str,
    sid: &str,
    existing_flags: &[&str],
) {
    if template.iter().any(|a| a.contains("{session_id}")) {
        return;
    }
    let already_has_flag = template.iter().any(|a| {
        existing_flags
            .iter()
            .any(|f| a == f || a.starts_with(&format!("{}=", f)))
    });
    if already_has_flag {
        return;
    }
    let insert_pos = prompt_anchor_index(template);
    template.splice(
        insert_pos..insert_pos,
        [flag.to_string(), sid.to_string()],
    );
}

fn apply_resume_strategy(template: &mut Vec<String>, strategy: ResumeStrategy, sid: &str) {
    match strategy {
        ResumeStrategy::FlagBeforePrompt {
            flag,
            existing_flags,
        } => inject_flag_before_prompt(template, flag, sid, existing_flags),
        ResumeStrategy::SubcommandAfter {
            parent,
            subcommand,
            ensure_flags,
        } => {
            if template.iter().any(|a| a.contains("{session_id}")) {
                return;
            }
            if template.first().map(String::as_str) == Some(parent)
                && !template.iter().any(|a| a == subcommand)
            {
                template.splice(1..1, [subcommand.to_string(), sid.to_string()]);
                let mut pos = prompt_anchor_index(template);
                for &flag in ensure_flags {
                    if !template.iter().any(|a| a == flag) {
                        template.insert(pos, flag.to_string());
                        pos += 1;
                    }
                }
            }
        }
        ResumeStrategy::EnvAndPlaceholderOnly => {}
    }
}

/// Pure detector for slow-brain startup failures caused by a stale, deleted, locked,
/// or wrong-directory persisted session ID (DSH / Claude Code / Codex / OpenCode).
pub fn is_stale_session_error(summary: &str, stderr_lines: &[String]) -> bool {
    let mut combined = String::with_capacity(summary.len() + 256);
    combined.push_str(summary);
    for line in stderr_lines.iter().take(40) {
        combined.push('\n');
        combined.push_str(line);
    }
    let low = combined.to_ascii_lowercase();
    let mentions_session = low.contains("session")
        || low.contains("thread")
        || low.contains("conversation")
        || low.contains("--resume")
        || low.contains("--session-id");
    if !mentions_session {
        return false;
    }
    [
        "not found",
        "no such",
        "does not exist",
        "unknown session",
        "unknown id",
        "invalid session",
        "cannot be adopted",
        "was recorded in",
        "recorded no working directory",
        "subagent session",
        "runs under agent preset",
        "live in this process",
        "session.lock",
        "already locked",
        "active writer",
        "no conversation found",
        "failed to resume",
        "could not resume",
        "unable to resume",
    ]
    .iter()
    .any(|needle| low.contains(needle))
}

fn should_inject_proxy(
    policy: WorkerProxyPolicy,
    auto_default: bool,
    cfg: &WorkerConfig,
    proxy_base_url: Option<&str>,
) -> bool {
    if proxy_base_url.is_none() || cfg.env.contains_key("OPENAI_BASE_URL") {
        return false;
    }
    match policy {
        WorkerProxyPolicy::Always => true,
        WorkerProxyPolicy::Never => false,
        WorkerProxyPolicy::Auto => auto_default,
    }
}

fn should_use_stdin(
    cfg: &WorkerConfig,
    adapter_stdin_default: bool,
    template_args: &[String],
) -> bool {
    match cfg.prompt_transport {
        WorkerPromptTransport::Stdin => true,
        WorkerPromptTransport::Arg => false,
        WorkerPromptTransport::Auto => {
            if template_args.iter().any(|a| a.contains("{prompt}")) {
                false
            } else {
                adapter_stdin_default
            }
        }
    }
}

fn expand_template_args(
    template_args: &[String],
    task: &str,
    workdir: &Path,
    proxy_base_url: Option<&str>,
    resume_session_id: Option<&str>,
    use_stdin: bool,
) -> Vec<String> {
    let workdir_str = workdir.to_string_lossy().into_owned();
    let sid_str = clean_resume_session_id(resume_session_id).unwrap_or("");
    let mut had_prompt = false;
    let mut out = Vec::with_capacity(template_args.len() + 1);
    for arg in template_args {
        if arg.contains("{prompt}") {
            had_prompt = true;
        }
        let mut expanded = arg
            .replace("{prompt}", task)
            .replace("{workdir}", &workdir_str)
            .replace("{session_id}", sid_str);
        if let Some(proxy_url) = proxy_base_url {
            expanded = expanded.replace("{kvmem_proxy_url}", proxy_url);
        }
        out.push(expanded);
    }
    if !had_prompt && !use_stdin {
        out.push(task.to_string());
    }
    out
}

fn build_common_env(
    cfg: &WorkerConfig,
    auto_proxy: bool,
    proxy_base_url: Option<&str>,
    mcp_bridge: Option<(&str, &str)>,
    resume_session_id: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(proxy_url) = proxy_base_url {
        env.push(("KVDIVE_KVMEM_PROXY_URL".into(), proxy_url.to_string()));
        if should_inject_proxy(cfg.use_kvmem_proxy, auto_proxy, cfg, Some(proxy_url)) {
            env.push(("OPENAI_BASE_URL".into(), proxy_url.to_string()));
        }
    }
    let mcp_enabled = cfg.enable_mcp_bridge.unwrap_or(true);
    if mcp_enabled {
        if let Some((mcp_url, mcp_tok)) = mcp_bridge {
            env.push(("KVDIVE_MCP_URL".into(), mcp_url.to_string()));
            env.push(("KVDIVE_MCP_TOKEN".into(), mcp_tok.to_string()));
        }
    }
    if let Some(sid) = clean_resume_session_id(resume_session_id) {
        env.push(("KVDIVE_WORKER_SESSION_ID".into(), sid.to_string()));
    }
    let local_caps = probe_local_capabilities();
    if !local_caps.tools.is_empty() && !cfg.env.contains_key("KVDIVE_LOCAL_TOOLS") {
        env.push(("KVDIVE_LOCAL_TOOLS".into(), local_caps.tools.join(",")));
    }
    env
}

fn is_productive_tool_name(tool: &str) -> bool {
    let lower = tool.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "write"
            | "edit"
            | "multiedit"
            | "notebookedit"
            | "read_image"
            | "write_file"
            | "edit_file"
            | "multi_replace_file_content"
            | "sed_file"
            | "generate_image"
            | "call_mcp_tool"
            | "apply_patch"
            | "file_change"
    ) || lower.starts_with("mcp__")
}

fn clip_preview(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn summarize_tool_call(tool: &str, input: Option<&Value>) -> (String, String) {
    let args_json = input.map(|v| v.to_string()).unwrap_or_default();
    let detail = input
        .and_then(|inp| {
            inp.get("command")
                .or_else(|| inp.get("CommandLine"))
                .or_else(|| inp.get("cmd"))
                .or_else(|| inp.get("path"))
                .or_else(|| inp.get("Path"))
                .or_else(|| inp.get("file_path"))
                .or_else(|| inp.get("TargetFile"))
                .or_else(|| inp.get("pattern"))
                .or_else(|| inp.get("description"))
                .or_else(|| inp.get("query"))
                .or_else(|| inp.get("Query"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .trim();
    let label = if !detail.is_empty() {
        format!("{}: {}", tool, clip_preview(detail, 140))
    } else {
        tool.to_string()
    };
    (args_json, label)
}

fn fallback_plain_summary(stdout_lines: &[String], stderr_lines: &[String]) -> String {
    let plain_lines: Vec<&str> = stdout_lines
        .iter()
        .map(|s| s.trim_end())
        .filter(|s| !s.is_empty() && !s.trim_start().starts_with('{'))
        .collect();
    let joined_out = plain_lines.join("\n");
    if !joined_out.is_empty() {
        let chars: Vec<char> = joined_out.chars().collect();
        if chars.len() > 2400 {
            return chars[chars.len() - 2400..].iter().collect();
        }
        return joined_out;
    }
    let joined_err: String = stderr_lines
        .iter()
        .map(|s| s.trim_end())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let chars: Vec<char> = joined_err.chars().collect();
    if chars.len() > 1200 {
        chars[chars.len() - 1200..].iter().collect()
    } else {
        joined_err
    }
}

// ---------------------------------------------------------------------------
// 1. DSH Adapter (100% backward compatible)
// ---------------------------------------------------------------------------

pub struct DshAdapter;

impl WorkerAdapter for DshAdapter {
    fn capabilities(&self) -> SlowBrainCapabilities {
        SlowBrainCapabilities {
            kind: WorkerAdapterKind::Dsh,
            display_name: "DSH",
            default_binary: "dsh",
            supports_resume: true,
            session_scope: SessionScopeMode::PerWorkdir,
            mcp_bridge_mode: McpBridgeMode::EnvOnly,
            default_stdin: false,
            default_kvmem_proxy: true,
            streaming_events: true,
        }
    }

    fn resume_strategy(&self) -> ResumeStrategy {
        ResumeStrategy::FlagBeforePrompt {
            flag: "--session-id",
            existing_flags: &["--session-id", "--resume"],
        }
    }

    fn default_args(&self, resume_session_id: Option<&str>) -> Vec<String> {
        let mut args = vec!["--json".into()];
        if let Some(sid) = clean_resume_session_id(resume_session_id) {
            args.push("--session-id".into());
            args.push(sid.to_string());
        }
        args.push("{prompt}".into());
        args
    }

    fn parse_stream_line(&self, raw: &str) -> Vec<WorkerEvent> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if trimmed.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
                match ev_type {
                    "session" => {
                        if let Some(sid) = v
                            .get("sessionId")
                            .or_else(|| v.get("session_id"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            return vec![WorkerEvent::SessionId {
                                id: sid.to_string(),
                            }];
                        }
                        return Vec::new();
                    }
                    "status" => {
                        let phase = v.get("phase").and_then(Value::as_str).unwrap_or("");
                        if phase == "step_start" {
                            let step = v.get("step").and_then(Value::as_u64).unwrap_or(0);
                            return vec![WorkerEvent::StepStart { step }];
                        }
                        if phase == "step_end" {
                            if let Some(u) = v.get("usage") {
                                return vec![WorkerEvent::Usage {
                                    input_tokens: u
                                        .get("inputTokens")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0),
                                    output_tokens: u
                                        .get("outputTokens")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0),
                                    cache_read_tokens: u
                                        .get("cacheReadTokens")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0),
                                }];
                            }
                        }
                        return Vec::new();
                    }
                    "thinking" => {
                        let txt = v.get("text").and_then(Value::as_str).unwrap_or("").trim();
                        if !txt.is_empty() {
                            return vec![WorkerEvent::Thinking {
                                text: txt.to_string(),
                            }];
                        }
                        return Vec::new();
                    }
                    "tool_call" => {
                        let tool = v.get("tool").and_then(Value::as_str).unwrap_or("tool");
                        let (args_json, summary) = summarize_tool_call(tool, v.get("input"));
                        return vec![WorkerEvent::ToolCall {
                            name: tool.to_string(),
                            args_json,
                            summary,
                            is_productive: is_productive_tool_name(tool),
                        }];
                    }
                    "tool_result" => {
                        let st = v
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("completed");
                        let ok = st != "error" && st != "failed";
                        let res = v
                            .get("result")
                            .or_else(|| v.get("error"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        return vec![WorkerEvent::ToolResult {
                            ok,
                            snippet: res.to_string(),
                        }];
                    }
                    "text" => {
                        let txt = v.get("text").and_then(Value::as_str).unwrap_or("").trim();
                        if !txt.is_empty() {
                            return vec![WorkerEvent::AssistantText {
                                text: txt.to_string(),
                            }];
                        }
                        return Vec::new();
                    }
                    "final" => {
                        let txt = v
                            .get("text")
                            .or_else(|| v.get("result"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if !txt.is_empty() {
                            return vec![WorkerEvent::FinalSummary {
                                text: txt.to_string(),
                                session_id: v
                                    .get("sessionId")
                                    .or_else(|| v.get("session_id"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            }];
                        }
                        return Vec::new();
                    }
                    "error" => {
                        let msg = v
                            .get("message")
                            .or_else(|| v.get("error"))
                            .and_then(Value::as_str)
                            .unwrap_or(trimmed);
                        return vec![WorkerEvent::Error {
                            message: msg.to_string(),
                        }];
                    }
                    _ => {}
                }
            }
        }
        vec![WorkerEvent::PlainLine {
            text: trimmed.to_string(),
        }]
    }

    fn extract_summary(&self, stdout_lines: &[String], stderr_lines: &[String]) -> String {
        for line in stdout_lines.iter().rev() {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(
                    ev_type,
                    "session" | "status" | "thinking" | "tool_call" | "tool_result"
                ) {
                    continue;
                }
                for key in ["result", "text", "content", "output", "message", "final"] {
                    if let Some(s) = v.get(key).and_then(Value::as_str) {
                        let s = s.trim();
                        if !s.is_empty() {
                            return s.chars().take(2400).collect();
                        }
                    }
                }
                if let Some(s) = v
                    .pointer("/response/text")
                    .or_else(|| v.pointer("/data/text"))
                    .and_then(Value::as_str)
                {
                    let s = s.trim();
                    if !s.is_empty() {
                        return s.chars().take(2400).collect();
                    }
                }
            }
        }
        fallback_plain_summary(stdout_lines, stderr_lines)
    }
}

// ---------------------------------------------------------------------------
// 2. Claude Code Adapter (`claude -p --output-format stream-json --verbose`)
// ---------------------------------------------------------------------------

pub struct ClaudeCodeAdapter;

impl WorkerAdapter for ClaudeCodeAdapter {
    fn capabilities(&self) -> SlowBrainCapabilities {
        SlowBrainCapabilities {
            kind: WorkerAdapterKind::ClaudeCode,
            display_name: "Claude Code",
            default_binary: "claude",
            supports_resume: true,
            session_scope: SessionScopeMode::PerWorkdir,
            mcp_bridge_mode: McpBridgeMode::TempMcpJsonFlag,
            default_stdin: true,
            default_kvmem_proxy: false,
            streaming_events: true,
        }
    }

    fn resume_strategy(&self) -> ResumeStrategy {
        ResumeStrategy::FlagBeforePrompt {
            flag: "--resume",
            existing_flags: &["--resume", "-r", "--continue", "-c"],
        }
    }

    fn default_args(&self, resume_session_id: Option<&str>) -> Vec<String> {
        let mut args = vec![
            "-p".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--verbose".into(),
            "--permission-mode".into(),
            "bypassPermissions".into(),
        ];
        if let Some(sid) = clean_resume_session_id(resume_session_id) {
            args.push("--resume".into());
            args.push(sid.to_string());
        }
        args
    }

    fn parse_stream_line(&self, raw: &str) -> Vec<WorkerEvent> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
            let mut out = Vec::new();
            match ev_type {
                "system" => {
                    if let Some(sid) = v
                        .get("session_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(WorkerEvent::SessionId {
                            id: sid.to_string(),
                        });
                    }
                    return out;
                }
                "assistant" => {
                    if let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                                "thinking" => {
                                    let txt = block
                                        .get("thinking")
                                        .or_else(|| block.get("text"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .trim();
                                    if !txt.is_empty() {
                                        out.push(WorkerEvent::Thinking {
                                            text: txt.to_string(),
                                        });
                                    }
                                }
                                "tool_use" => {
                                    let name =
                                        block.get("name").and_then(Value::as_str).unwrap_or("tool");
                                    let (args_json, summary) =
                                        summarize_tool_call(name, block.get("input"));
                                    out.push(WorkerEvent::ToolCall {
                                        name: name.to_string(),
                                        args_json,
                                        summary,
                                        is_productive: is_productive_tool_name(name),
                                    });
                                }
                                "text" => {
                                    let txt = block
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .trim();
                                    if !txt.is_empty() {
                                        out.push(WorkerEvent::AssistantText {
                                            text: txt.to_string(),
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    return out;
                }
                "user" => {
                    if let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) {
                        for block in blocks {
                            if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                                let is_err = block
                                    .get("is_error")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let snippet = match block.get("content") {
                                    Some(Value::String(s)) => s.trim().to_string(),
                                    Some(Value::Array(arr)) => arr
                                        .iter()
                                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                                        .collect::<Vec<_>>()
                                        .join(" ")
                                        .trim()
                                        .to_string(),
                                    _ => String::new(),
                                };
                                out.push(WorkerEvent::ToolResult {
                                    ok: !is_err,
                                    snippet,
                                });
                            }
                        }
                    }
                    return out;
                }
                "result" => {
                    let sid = v
                        .get("session_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    if let Some(u) = v.get("usage") {
                        out.push(WorkerEvent::Usage {
                            input_tokens: u
                                .get("input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            output_tokens: u
                                .get("output_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            cache_read_tokens: u
                                .get("cache_read_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        });
                    }
                    let is_err = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                    let text = v
                        .get("result")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if is_err && !text.is_empty() {
                        out.push(WorkerEvent::Error { message: text });
                    } else if !text.is_empty() {
                        out.push(WorkerEvent::FinalSummary {
                            text,
                            session_id: sid,
                        });
                    } else if let Some(id) = sid {
                        out.push(WorkerEvent::SessionId { id });
                    }
                    return out;
                }
                _ => {}
            }
        }
        vec![WorkerEvent::PlainLine {
            text: trimmed.to_string(),
        }]
    }

    fn extract_summary(&self, stdout_lines: &[String], stderr_lines: &[String]) -> String {
        let mut last_assistant = String::new();
        for line in stdout_lines {
            for ev in self.parse_stream_line(line) {
                match ev {
                    WorkerEvent::FinalSummary { text, .. } if !text.is_empty() => {
                        return text.chars().take(2400).collect();
                    }
                    WorkerEvent::AssistantText { text } if !text.is_empty() => {
                        last_assistant = text;
                    }
                    _ => {}
                }
            }
        }
        if !last_assistant.is_empty() {
            return last_assistant.chars().take(2400).collect();
        }
        fallback_plain_summary(stdout_lines, stderr_lines)
    }
}

// ---------------------------------------------------------------------------
// 3. Codex CLI Adapter (`codex exec --json --skip-git-repo-check -`)
// ---------------------------------------------------------------------------

pub struct CodexAdapter;

impl WorkerAdapter for CodexAdapter {
    fn capabilities(&self) -> SlowBrainCapabilities {
        SlowBrainCapabilities {
            kind: WorkerAdapterKind::Codex,
            display_name: "Codex",
            default_binary: "codex",
            supports_resume: true,
            session_scope: SessionScopeMode::GlobalId,
            mcp_bridge_mode: McpBridgeMode::CodexConfigFlags,
            default_stdin: true,
            default_kvmem_proxy: false,
            streaming_events: true,
        }
    }

    fn resume_strategy(&self) -> ResumeStrategy {
        ResumeStrategy::SubcommandAfter {
            parent: "exec",
            subcommand: "resume",
            ensure_flags: &["--skip-git-repo-check"],
        }
    }

    fn default_args(&self, resume_session_id: Option<&str>) -> Vec<String> {
        if let Some(sid) = clean_resume_session_id(resume_session_id) {
            vec![
                "exec".into(),
                "resume".into(),
                sid.to_string(),
                "--json".into(),
                "--skip-git-repo-check".into(),
                "-".into(),
            ]
        } else {
            vec![
                "exec".into(),
                "--json".into(),
                "--skip-git-repo-check".into(),
                "-".into(),
            ]
        }
    }

    fn parse_stream_line(&self, raw: &str) -> Vec<WorkerEvent> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "thread.started" => {
                    if let Some(tid) = v
                        .get("thread_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        return vec![WorkerEvent::SessionId {
                            id: tid.to_string(),
                        }];
                    }
                    return Vec::new();
                }
                "turn.started" => {
                    return vec![WorkerEvent::StepStart { step: 1 }];
                }
                "item.started" => {
                    if let Some(item) = v.get("item") {
                        let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                        match itype {
                            "command_execution" => {
                                let cmd = item
                                    .get("command")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim();
                                return vec![WorkerEvent::ToolCall {
                                    name: "command_execution".into(),
                                    args_json: json!({"command": cmd}).to_string(),
                                    summary: format!("exec: {}", clip_preview(cmd, 140)),
                                    is_productive: false,
                                }];
                            }
                            "mcp_tool_call" => {
                                let server = item
                                    .get("server")
                                    .and_then(Value::as_str)
                                    .unwrap_or("mcp");
                                let tool = item
                                    .get("tool")
                                    .and_then(Value::as_str)
                                    .unwrap_or("tool");
                                let full_name = format!("mcp__{}__{}", server, tool);
                                let (args_json, summary) =
                                    summarize_tool_call(&full_name, item.get("arguments"));
                                return vec![WorkerEvent::ToolCall {
                                    name: full_name,
                                    args_json,
                                    summary,
                                    is_productive: true,
                                }];
                            }
                            "file_change" => {
                                let summary = item
                                    .get("changes")
                                    .and_then(Value::as_array)
                                    .and_then(|arr| arr.first())
                                    .and_then(|c| c.get("path").and_then(Value::as_str))
                                    .map(|p| format!("file_change: {}", clip_preview(p, 120)))
                                    .unwrap_or_else(|| "file_change".into());
                                return vec![WorkerEvent::ToolCall {
                                    name: "file_change".into(),
                                    args_json: item.to_string(),
                                    summary,
                                    is_productive: true,
                                }];
                            }
                            _ => {}
                        }
                    }
                    return Vec::new();
                }
                "item.completed" => {
                    if let Some(item) = v.get("item") {
                        let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                        match itype {
                            "reasoning" => {
                                let txt = item
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim();
                                if !txt.is_empty() {
                                    return vec![WorkerEvent::Thinking {
                                        text: txt.to_string(),
                                    }];
                                }
                            }
                            "agent_message" => {
                                let txt = item
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim();
                                if !txt.is_empty() {
                                    return vec![WorkerEvent::AssistantText {
                                        text: txt.to_string(),
                                    }];
                                }
                            }
                            "command_execution" => {
                                let exit = item.get("exit_code").and_then(Value::as_i64);
                                let status = item
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .unwrap_or("completed");
                                let ok = exit.map(|c| c == 0).unwrap_or(status != "failed");
                                let out = item
                                    .get("aggregated_output")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim();
                                return vec![WorkerEvent::ToolResult {
                                    ok,
                                    snippet: out.to_string(),
                                }];
                            }
                            "mcp_tool_call" | "file_change" => {
                                let status = item
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .unwrap_or("completed");
                                let ok = status != "failed" && item.get("error").is_none();
                                let snippet = item
                                    .get("error")
                                    .and_then(|e| e.get("message").or(Some(e)))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim();
                                let mut evs = Vec::new();
                                if itype == "file_change" {
                                    evs.push(WorkerEvent::ToolCall {
                                        name: "file_change".into(),
                                        args_json: item.to_string(),
                                        summary: "file_change".into(),
                                        is_productive: true,
                                    });
                                }
                                evs.push(WorkerEvent::ToolResult {
                                    ok,
                                    snippet: snippet.to_string(),
                                });
                                return evs;
                            }
                            _ => {}
                        }
                    }
                    return Vec::new();
                }
                "turn.completed" => {
                    if let Some(u) = v.get("usage") {
                        return vec![WorkerEvent::Usage {
                            input_tokens: u
                                .get("input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            output_tokens: u
                                .get("output_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            cache_read_tokens: u
                                .get("cached_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        }];
                    }
                    return Vec::new();
                }
                "turn.failed" | "error" => {
                    let msg = v
                        .pointer("/error/message")
                        .or_else(|| v.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or(trimmed);
                    return vec![WorkerEvent::Error {
                        message: msg.to_string(),
                    }];
                }
                _ => {}
            }
        }
        vec![WorkerEvent::PlainLine {
            text: trimmed.to_string(),
        }]
    }

    fn extract_summary(&self, stdout_lines: &[String], stderr_lines: &[String]) -> String {
        let mut last_msg = String::new();
        for line in stdout_lines {
            for ev in self.parse_stream_line(line) {
                if let WorkerEvent::AssistantText { text } = ev {
                    if !text.is_empty() {
                        last_msg = text;
                    }
                }
            }
        }
        if !last_msg.is_empty() {
            return last_msg.chars().take(2400).collect();
        }
        fallback_plain_summary(stdout_lines, stderr_lines)
    }
}

// ---------------------------------------------------------------------------
// 4. Google Antigravity CLI Adapter (`agy --output-format stream-json --print`)
// ---------------------------------------------------------------------------

pub struct AntigravityAdapter;

impl WorkerAdapter for AntigravityAdapter {
    fn capabilities(&self) -> SlowBrainCapabilities {
        SlowBrainCapabilities {
            kind: WorkerAdapterKind::Antigravity,
            display_name: "Antigravity",
            default_binary: "agy",
            supports_resume: true,
            session_scope: SessionScopeMode::GlobalId,
            mcp_bridge_mode: McpBridgeMode::WorkspaceAgentsJsonOverlay,
            default_stdin: false,
            default_kvmem_proxy: false,
            streaming_events: true,
        }
    }

    fn resume_strategy(&self) -> ResumeStrategy {
        ResumeStrategy::FlagBeforePrompt {
            flag: "--resume",
            existing_flags: &["--resume", "--conversation", "-r", "--continue", "-c"],
        }
    }

    fn default_args(&self, resume_session_id: Option<&str>) -> Vec<String> {
        let mut args = vec![
            "--output-format".into(),
            "stream-json".into(),
            "--disable-slash-commands".into(),
            "--dangerously-skip-permissions".into(),
        ];
        if let Some(sid) = clean_resume_session_id(resume_session_id) {
            args.push("--resume".into());
            args.push(sid.to_string());
        }
        args.push("--print".into());
        args.push("{prompt}".into());
        args
    }

    fn parse_stream_line(&self, raw: &str) -> Vec<WorkerEvent> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let ev_name = v.get("event").and_then(Value::as_str).unwrap_or("");
            let mut out = Vec::new();
            match ev_name {
                "init" => {
                    if let Some(cid) = v
                        .get("conversation_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(WorkerEvent::SessionId {
                            id: cid.to_string(),
                        });
                    }
                    return out;
                }
                "step_update" => {
                    if let Some(su) = v.get("step_update") {
                        if let Some(cid) = su
                            .get("conversation_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            out.push(WorkerEvent::SessionId {
                                id: cid.to_string(),
                            });
                        }
                        let step_idx = su.get("step_index").and_then(Value::as_u64).unwrap_or(0);
                        let state = su.get("state").and_then(Value::as_str).unwrap_or("");
                        let step_type = su.get("step_type").and_then(Value::as_str).unwrap_or("");
                        match step_type {
                            "tool" => {
                                let tool_info = su.get("tool_info");
                                let tool_name = su
                                    .get("tool_name")
                                    .or_else(|| tool_info.and_then(|t| t.get("name")))
                                    .and_then(Value::as_str)
                                    .unwrap_or("tool");
                                if state == "ACTIVE" {
                                    if step_idx > 0 {
                                        out.push(WorkerEvent::StepStart { step: step_idx });
                                    }
                                    let params = tool_info.and_then(|t| t.get("parameters"));
                                    let (args_json, summary) =
                                        summarize_tool_call(tool_name, params);
                                    out.push(WorkerEvent::ToolCall {
                                        name: tool_name.to_string(),
                                        args_json,
                                        summary,
                                        is_productive: is_productive_tool_name(tool_name),
                                    });
                                } else if state == "DONE" {
                                    let err = tool_info
                                        .and_then(|t| t.get("error"))
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.trim().is_empty());
                                    let snippet = err
                                        .or_else(|| {
                                            tool_info
                                                .and_then(|t| t.get("output"))
                                                .and_then(Value::as_str)
                                        })
                                        .unwrap_or("")
                                        .trim()
                                        .to_string();
                                    out.push(WorkerEvent::ToolResult {
                                        ok: err.is_none(),
                                        snippet,
                                    });
                                }
                            }
                            "agent_response" => {
                                if let Some(delta) = su
                                    .get("text_delta")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    out.push(WorkerEvent::AssistantText {
                                        text: delta.to_string(),
                                    });
                                }
                                if state == "DONE" {
                                    if let Some(u) = su.get("usage") {
                                        out.push(WorkerEvent::Usage {
                                            input_tokens: u
                                                .get("input_tokens")
                                                .and_then(Value::as_u64)
                                                .unwrap_or(0),
                                            output_tokens: u
                                                .get("output_tokens")
                                                .and_then(Value::as_u64)
                                                .unwrap_or(0),
                                            cache_read_tokens: u
                                                .get("cache_read_tokens")
                                                .and_then(Value::as_u64)
                                                .unwrap_or(0),
                                        });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    return out;
                }
                "result" => {
                    if let Some(res) = v.get("result") {
                        let cid = res
                            .get("conversation_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        if let Some(ref id) = cid {
                            out.push(WorkerEvent::SessionId { id: id.clone() });
                        }
                        let status = res.get("status").and_then(Value::as_str).unwrap_or("");
                        let err_msg = res
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if status.eq_ignore_ascii_case("ERROR") || err_msg.is_some() {
                            out.push(WorkerEvent::Error {
                                message: err_msg.unwrap_or("Antigravity run failed").to_string(),
                            });
                        } else {
                            let text = res
                                .get("response")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim();
                            if !text.is_empty() {
                                out.push(WorkerEvent::FinalSummary {
                                    text: text.to_string(),
                                    session_id: cid,
                                });
                            }
                        }
                        if let Some(u) = res.get("usage") {
                            out.push(WorkerEvent::Usage {
                                input_tokens: u
                                    .get("input_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                                output_tokens: u
                                    .get("output_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                                cache_read_tokens: u
                                    .get("cache_read_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                            });
                        }
                    }
                    return out;
                }
                _ => {}
            }
        }
        vec![WorkerEvent::PlainLine {
            text: trimmed.to_string(),
        }]
    }

    fn extract_summary(&self, stdout_lines: &[String], stderr_lines: &[String]) -> String {
        for line in stdout_lines.iter().rev() {
            if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                if v.get("event").and_then(Value::as_str) == Some("result") {
                    if let Some(res) = v.get("result") {
                        if let Some(resp) = res
                            .get("response")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            return resp.chars().take(2400).collect();
                        }
                        if let Some(err) = res
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            return err.chars().take(1200).collect();
                        }
                    }
                }
            }
        }
        let mut deltas = String::new();
        for line in stdout_lines {
            if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                if v.get("event").and_then(Value::as_str) == Some("step_update") {
                    if let Some(d) = v.pointer("/step_update/text_delta").and_then(Value::as_str) {
                        deltas.push_str(d);
                    }
                }
            }
        }
        let trimmed = deltas.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(2400).collect();
        }
        fallback_plain_summary(stdout_lines, stderr_lines)
    }
}

// ---------------------------------------------------------------------------
// 5. OpenCode Adapter (`opencode run --format json`)
// ---------------------------------------------------------------------------

pub struct OpenCodeAdapter;

impl WorkerAdapter for OpenCodeAdapter {
    fn capabilities(&self) -> SlowBrainCapabilities {
        SlowBrainCapabilities {
            kind: WorkerAdapterKind::OpenCode,
            display_name: "OpenCode",
            default_binary: "opencode",
            supports_resume: true,
            session_scope: SessionScopeMode::PerWorkdir,
            mcp_bridge_mode: McpBridgeMode::TempOpenCodeConfigEnv,
            default_stdin: false,
            default_kvmem_proxy: false,
            streaming_events: true,
        }
    }

    fn resume_strategy(&self) -> ResumeStrategy {
        ResumeStrategy::FlagBeforePrompt {
            flag: "--session",
            existing_flags: &["--session", "-s", "--continue", "-c"],
        }
    }

    fn default_args(&self, resume_session_id: Option<&str>) -> Vec<String> {
        let mut args = vec!["run".into(), "--format".into(), "json".into()];
        if let Some(sid) = clean_resume_session_id(resume_session_id) {
            args.push("--session".into());
            args.push(sid.to_string());
        }
        args.push("{prompt}".into());
        args
    }

    fn parse_stream_line(&self, raw: &str) -> Vec<WorkerEvent> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
            let mut out = Vec::new();
            if let Some(sid) = v
                .get("sessionID")
                .or_else(|| v.get("session_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out.push(WorkerEvent::SessionId {
                    id: sid.to_string(),
                });
            }
            match ev_type {
                "step_start" => {
                    out.push(WorkerEvent::StepStart { step: 1 });
                    return out;
                }
                "text" => {
                    let txt = v
                        .pointer("/part/text")
                        .or_else(|| v.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if !txt.is_empty() {
                        out.push(WorkerEvent::AssistantText {
                            text: txt.to_string(),
                        });
                    }
                    return out;
                }
                "tool_use" => {
                    let tool = v
                        .pointer("/part/tool")
                        .or_else(|| v.get("tool"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let input = v.pointer("/part/state/input").or_else(|| v.get("input"));
                    let (args_json, summary) = summarize_tool_call(tool, input);
                    out.push(WorkerEvent::ToolCall {
                        name: tool.to_string(),
                        args_json,
                        summary,
                        is_productive: is_productive_tool_name(tool),
                    });
                    if let Some(status) = v.pointer("/part/state/status").and_then(Value::as_str) {
                        if status == "completed" || status == "error" {
                            let snippet = v
                                .pointer("/part/state/output")
                                .or_else(|| v.pointer("/part/state/error"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim();
                            out.push(WorkerEvent::ToolResult {
                                ok: status != "error",
                                snippet: snippet.to_string(),
                            });
                        }
                    }
                    return out;
                }
                "step_finish" => {
                    if let Some(tokens) = v.pointer("/part/tokens") {
                        out.push(WorkerEvent::Usage {
                            input_tokens: tokens
                                .get("input")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            output_tokens: tokens
                                .get("output")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            cache_read_tokens: tokens
                                .pointer("/cache/read")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        });
                    }
                    return out;
                }
                "error" => {
                    let msg = v
                        .pointer("/error/message")
                        .or_else(|| v.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or(trimmed);
                    out.push(WorkerEvent::Error {
                        message: msg.to_string(),
                    });
                    return out;
                }
                _ => {}
            }
        }
        vec![WorkerEvent::PlainLine {
            text: trimmed.to_string(),
        }]
    }

    fn extract_summary(&self, stdout_lines: &[String], stderr_lines: &[String]) -> String {
        let mut texts = Vec::new();
        for line in stdout_lines {
            for ev in self.parse_stream_line(line) {
                if let WorkerEvent::AssistantText { text } = ev {
                    if !text.is_empty() {
                        texts.push(text);
                    }
                }
            }
        }
        if !texts.is_empty() {
            return texts.join("\n").chars().take(2400).collect();
        }
        DshAdapter.extract_summary(stdout_lines, stderr_lines)
    }
}

// ---------------------------------------------------------------------------
// 5. Generic CLI Adapter (plain text / generic JSONL fallback)
// ---------------------------------------------------------------------------

pub struct GenericAdapter;

impl WorkerAdapter for GenericAdapter {
    fn capabilities(&self) -> SlowBrainCapabilities {
        SlowBrainCapabilities {
            kind: WorkerAdapterKind::Generic,
            display_name: "Generic CLI",
            default_binary: "",
            supports_resume: false,
            session_scope: SessionScopeMode::PerWorkdir,
            mcp_bridge_mode: McpBridgeMode::EnvOnly,
            default_stdin: false,
            default_kvmem_proxy: true,
            streaming_events: false,
        }
    }

    fn resume_strategy(&self) -> ResumeStrategy {
        ResumeStrategy::EnvAndPlaceholderOnly
    }

    fn default_args(&self, _resume_session_id: Option<&str>) -> Vec<String> {
        vec!["{prompt}".into()]
    }

    fn parse_stream_line(&self, raw: &str) -> Vec<WorkerEvent> {
        DshAdapter.parse_stream_line(raw)
    }

    fn extract_summary(&self, stdout_lines: &[String], stderr_lines: &[String]) -> String {
        DshAdapter.extract_summary(stdout_lines, stderr_lines)
    }
}

// ---------------------------------------------------------------------------
// Local Capability Discovery & Slow-Brain CLI Detection (Zero Required Deps)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedWorkerCli {
    pub adapter: WorkerAdapterKind,
    pub binary: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalCapabilities {
    pub tools: Vec<String>,
}

fn find_on_path(candidates: &[&str]) -> Option<(String, PathBuf)> {
    let path_var = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let exts: &[&str] = &[".exe", ".cmd", ".bat", ""];
    #[cfg(not(windows))]
    let exts: &[&str] = &[""];

    for dir in std::env::split_paths(&path_var) {
        for &name in candidates {
            for &ext in exts {
                let full = dir.join(format!("{}{}", name, ext));
                if full.is_file() {
                    return Some((name.to_string(), full));
                }
            }
        }
    }
    None
}

/// Probe `PATH` once for installed first-class slow-brain CLIs
/// (Claude Code, Codex, Antigravity, OpenCode, DSH).
pub fn detect_installed_workers() -> Vec<DetectedWorkerCli> {
    let specs: &[(WorkerAdapterKind, &[&str])] = &[
        (WorkerAdapterKind::ClaudeCode, &["claude"]),
        (WorkerAdapterKind::Codex, &["codex"]),
        (WorkerAdapterKind::Antigravity, &["agy", "antigravity"]),
        (WorkerAdapterKind::OpenCode, &["opencode"]),
        (WorkerAdapterKind::Dsh, &["dsh"]),
    ];
    let mut found = Vec::new();
    for &(adapter, bins) in specs {
        if let Some((binary, path)) = find_on_path(bins) {
            found.push(DetectedWorkerCli {
                adapter,
                binary,
                path,
            });
        }
    }
    found
}

/// Probe optional zero-VRAM machine-local helper tools once (cached via `OnceLock`, `< 50 ms`)
/// so any slow-brain adapter can use what's installed without hand-coded prompt files.
pub fn probe_local_capabilities() -> &'static LocalCapabilities {
    static CACHE: OnceLock<LocalCapabilities> = OnceLock::new();
    CACHE.get_or_init(|| {
        let probes: &[(&str, &[&str])] = &[
            ("python", &["python3", "python"]),
            ("node", &["node"]),
            ("git", &["git"]),
            ("libreoffice", &["soffice", "libreoffice"]),
            ("pandoc", &["pandoc"]),
            ("ffmpeg", &["ffmpeg"]),
            ("pdftotext", &["pdftotext"]),
            ("qpdf", &["qpdf"]),
            ("tesseract", &["tesseract"]),
        ];
        let mut tools = Vec::new();
        for &(label, bins) in probes {
            if find_on_path(bins).is_some() {
                tools.push(label.to_string());
            }
        }
        LocalCapabilities { tools }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_adapters_from_cmd_basename_and_explicit_override() {
        assert_eq!(infer_adapter_from_cmd("claude"), WorkerAdapterKind::ClaudeCode);
        assert_eq!(
            infer_adapter_from_cmd("/usr/local/bin/claude-code"),
            WorkerAdapterKind::ClaudeCode
        );
        assert_eq!(infer_adapter_from_cmd("codex.cmd"), WorkerAdapterKind::Codex);
        assert_eq!(infer_adapter_from_cmd("opencode"), WorkerAdapterKind::OpenCode);
        assert_eq!(
            infer_adapter_from_cmd("~/bin/dsh-kvmem"),
            WorkerAdapterKind::Dsh
        );
        assert_eq!(
            infer_adapter_from_cmd("my-custom-agent"),
            WorkerAdapterKind::Generic
        );

        let cfg = WorkerConfig {
            cmd: "my-wrapper.sh".into(),
            adapter: WorkerAdapterKind::ClaudeCode,
            ..Default::default()
        };
        assert_eq!(resolve_adapter_kind(&cfg), WorkerAdapterKind::ClaudeCode);
    }

    #[test]
    fn claude_code_adapter_builds_0600_mcp_config_isolates_proxy_and_cleans_up_on_drop() {
        let cfg = worker_preset_config(WorkerAdapterKind::ClaudeCode, None);
        let dir = std::env::temp_dir();
        let launch = ClaudeCodeAdapter
            .prepare_launch(
                &cfg,
                "Analyze CSV\nand build SVG",
                &dir,
                Some("http://127.0.0.1:18201/v1"),
                Some(("http://127.0.0.1:18201/mcp", "tok-secret-123")),
                Some("sess-42"),
            )
            .expect("prepare claude launch");

        assert_eq!(
            launch.stdin_prompt.as_deref(),
            Some("Analyze CSV\nand build SVG")
        );
        assert!(launch.args.contains(&"--output-format".to_string()));
        assert!(launch.args.contains(&"stream-json".to_string()));
        assert!(launch.args.contains(&"--resume".to_string()));
        assert!(launch.args.contains(&"sess-42".to_string()));
        assert!(launch.args.contains(&"--mcp-config".to_string()));
        // Cloud-native Claude Code must NOT have OPENAI_BASE_URL hijacked in Auto mode
        assert!(!launch
            .env_overrides
            .iter()
            .any(|(k, _)| k == "OPENAI_BASE_URL"));
        assert!(launch
            .env_overrides
            .iter()
            .any(|(k, v)| k == "KVDIVE_MCP_URL" && v == "http://127.0.0.1:18201/mcp"));

        let guard = launch
            .temp_mcp_guard
            .expect("claude adapter must create temp mcp config");
        let mcp_path = guard.path().to_path_buf();
        assert!(mcp_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&mcp_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&mcp_path).unwrap()).unwrap();
        assert_eq!(
            parsed["mcpServers"]["kvdive"]["url"],
            "http://127.0.0.1:18201/mcp"
        );
        assert_eq!(
            parsed["mcpServers"]["kvdive"]["headers"]["Authorization"],
            "Bearer tok-secret-123"
        );
        drop(guard);
        assert!(!mcp_path.exists(), "temp mcp config must be deleted on drop");
    }

    #[test]
    fn codex_adapter_uses_stdin_and_env_bearer_token_without_exposing_secret_in_args() {
        let cfg = worker_preset_config(WorkerAdapterKind::Codex, None);
        let dir = std::env::temp_dir();
        let launch = CodexAdapter
            .prepare_launch(
                &cfg,
                "Refactor module",
                &dir,
                Some("http://127.0.0.1:18201/v1"),
                Some(("http://127.0.0.1:18201/mcp", "super-secret-tok")),
                None,
            )
            .expect("prepare codex launch");

        assert_eq!(launch.stdin_prompt.as_deref(), Some("Refactor module"));
        assert_eq!(launch.args.last().map(String::as_str), Some("-"));
        assert!(launch
            .args
            .iter()
            .any(|a| a.contains("mcp_servers.kvdive.url=\"http://127.0.0.1:18201/mcp\"")));
        assert!(launch
            .args
            .iter()
            .any(|a| a.contains("bearer_token_env_var=\"KVDIVE_MCP_TOKEN\"")));
        assert!(
            !launch.args.iter().any(|a| a.contains("super-secret-tok")),
            "bearer token must never appear in CLI args"
        );
        assert!(!launch
            .env_overrides
            .iter()
            .any(|(k, _)| k == "OPENAI_BASE_URL"));
        assert!(launch
            .env_overrides
            .iter()
            .any(|(k, v)| k == "KVDIVE_MCP_TOKEN" && v == "super-secret-tok"));

        // Explicit use_kvmem_proxy=Always overrides Auto isolation cleanly
        let mut forced = cfg;
        forced.use_kvmem_proxy = WorkerProxyPolicy::Always;
        let launch2 = CodexAdapter
            .prepare_launch(
                &forced,
                "task",
                &dir,
                Some("http://127.0.0.1:18201/v1"),
                None,
                None,
            )
            .unwrap();
        assert!(launch2
            .env_overrides
            .iter()
            .any(|(k, v)| k == "OPENAI_BASE_URL" && v == "http://127.0.0.1:18201/v1"));
    }

    #[test]
    fn golden_fixture_claude_code_stream_json_parsing_and_summary() {
        let lines = vec![
            r#"{"type":"system","subtype":"init","session_id":"cc-sess-99"}"#.to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"Checking workspace CSVs"},{"type":"tool_use","id":"tu_1","name":"Write","input":{"file_path":"report.html","content":"<h1>ok</h1>"}}]}}"#.to_string(),
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu_1","content":"Wrote report.html","is_error":false}]}}"#.to_string(),
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Generated report.html with 3 KPIs.","session_id":"cc-sess-99","usage":{"input_tokens":500,"output_tokens":120,"cache_read_input_tokens":400}}"#.to_string(),
        ];

        let mut all_events = Vec::new();
        for l in &lines {
            all_events.extend(ClaudeCodeAdapter.parse_stream_line(l));
        }
        assert!(all_events.contains(&WorkerEvent::SessionId {
            id: "cc-sess-99".into()
        }));
        assert!(all_events.iter().any(|e| matches!(
            e,
            WorkerEvent::ToolCall {
                name,
                is_productive: true,
                ..
            } if name == "Write"
        )));
        assert!(all_events.iter().any(|e| matches!(
            e,
            WorkerEvent::ToolResult { ok: true, .. }
        )));
        assert!(all_events.iter().any(|e| matches!(
            e,
            WorkerEvent::Usage {
                cache_read_tokens: 400,
                ..
            }
        )));
        assert_eq!(
            ClaudeCodeAdapter.extract_summary(&lines, &[]),
            "Generated report.html with 3 KPIs."
        );
    }

    #[test]
    fn golden_fixture_codex_exec_json_parsing_and_summary() {
        let lines = vec![
            r#"{"type":"thread.started","thread_id":"thr-77"}"#.to_string(),
            r#"{"type":"turn.started"}"#.to_string(),
            r#"{"type":"item.completed","item":{"id":"i1","type":"reasoning","text":"Need to run tests"}}"#.to_string(),
            r#"{"type":"item.started","item":{"id":"i2","type":"command_execution","command":"pytest -q"}}"#.to_string(),
            r#"{"type":"item.completed","item":{"id":"i2","type":"command_execution","command":"pytest -q","exit_code":0,"aggregated_output":"4 passed"}}"#.to_string(),
            r#"{"type":"item.started","item":{"id":"i3","type":"mcp_tool_call","server":"kvdive","tool":"screenshot","arguments":{"annotate":false}}}"#.to_string(),
            r#"{"type":"item.completed","item":{"id":"i3","type":"mcp_tool_call","server":"kvdive","tool":"screenshot","status":"completed"}}"#.to_string(),
            r#"{"type":"item.completed","item":{"id":"i4","type":"agent_message","text":"All 4 tests pass and screenshot verified."}}"#.to_string(),
            r#"{"type":"turn.completed","usage":{"input_tokens":800,"cached_input_tokens":600,"output_tokens":95}}"#.to_string(),
        ];

        let mut all_events = Vec::new();
        for l in &lines {
            all_events.extend(CodexAdapter.parse_stream_line(l));
        }
        assert!(all_events.contains(&WorkerEvent::SessionId {
            id: "thr-77".into()
        }));
        assert!(all_events.iter().any(|e| matches!(
            e,
            WorkerEvent::ToolCall {
                name,
                is_productive: true,
                ..
            } if name == "mcp__kvdive__screenshot"
        )));
        assert!(all_events.iter().any(|e| matches!(
            e,
            WorkerEvent::Usage {
                cache_read_tokens: 600,
                ..
            }
        )));
        assert_eq!(
            CodexAdapter.extract_summary(&lines, &[]),
            "All 4 tests pass and screenshot verified."
        );
    }

    #[test]
    fn golden_fixture_opencode_json_parsing_and_summary() {
        let lines = vec![
            r#"{"type":"step_start","sessionID":"oc-1"}"#.to_string(),
            r#"{"type":"tool_use","sessionID":"oc-1","part":{"tool":"edit","state":{"status":"completed","input":{"path":"app.py"},"output":"ok"}}}"#.to_string(),
            r#"{"type":"text","sessionID":"oc-1","part":{"text":"Updated app.py cleanly."}}"#.to_string(),
            r#"{"type":"step_finish","sessionID":"oc-1","part":{"tokens":{"input":300,"output":45,"cache":{"read":200}}}}"#.to_string(),
        ];
        let mut all_events = Vec::new();
        for l in &lines {
            all_events.extend(OpenCodeAdapter.parse_stream_line(l));
        }
        assert!(all_events.iter().any(|e| matches!(
            e,
            WorkerEvent::ToolCall {
                name,
                is_productive: true,
                ..
            } if name == "edit"
        )));
        assert!(all_events.iter().any(|e| matches!(
            e,
            WorkerEvent::ToolResult { ok: true, .. }
        )));
        assert_eq!(
            OpenCodeAdapter.extract_summary(&lines, &[]),
            "Updated app.py cleanly."
        );
    }

    #[test]
    fn worker_proxy_policy_deserializes_bool_and_string_forms() {
        let a: WorkerConfig = serde_json::from_str(r#"{"cmd":"claude","useKvmemProxy":false}"#).unwrap();
        assert_eq!(a.use_kvmem_proxy, WorkerProxyPolicy::Never);
        let b: WorkerConfig = serde_json::from_str(r#"{"cmd":"dsh","useKvmemProxy":true}"#).unwrap();
        assert_eq!(b.use_kvmem_proxy, WorkerProxyPolicy::Always);
        let c: WorkerConfig = serde_json::from_str(r#"{"cmd":"codex","useKvmemProxy":"auto"}"#).unwrap();
        assert_eq!(c.use_kvmem_proxy, WorkerProxyPolicy::Auto);
    }

    #[test]
    fn dsh_adapter_injects_session_id_for_default_and_wrapper_args() {
        let dir = std::env::temp_dir();
        // 1. Default preset (`args: ["--json", "{prompt}"]`)
        let preset_cfg = worker_preset_config(WorkerAdapterKind::Dsh, None);
        let launch_fresh = DshAdapter
            .prepare_launch(&preset_cfg, "first turn", &dir, None, None, None)
            .unwrap();
        assert_eq!(launch_fresh.args, vec!["--json", "first turn"]);

        let launch_resumed = DshAdapter
            .prepare_launch(
                &preset_cfg,
                "follow up",
                &dir,
                None,
                None,
                Some("session-abc-123"),
            )
            .unwrap();
        assert_eq!(
            launch_resumed.args,
            vec!["--json", "--session-id", "session-abc-123", "follow up"]
        );
        assert!(launch_resumed
            .env_overrides
            .iter()
            .any(|(k, v)| k == "KVDIVE_WORKER_SESSION_ID" && v == "session-abc-123"));

        // 2. Wrapper script (`args: ["{prompt}"]`, e.g. `dsh-kvmem`)
        let wrapper_cfg = WorkerConfig {
            cmd: "~/bin/dsh-kvmem".into(),
            args: vec!["{prompt}".into()],
            ..Default::default()
        };
        let launch_wrap = DshAdapter
            .prepare_launch(
                &wrapper_cfg,
                "continue report",
                &dir,
                None,
                None,
                Some("session-wrap-7"),
            )
            .unwrap();
        assert_eq!(
            launch_wrap.args,
            vec!["--session-id", "session-wrap-7", "continue report"]
        );

        // 3. Explicit `--session-id` in user args must not be duplicated
        let explicit_cfg = WorkerConfig {
            cmd: "dsh".into(),
            args: vec![
                "--json".into(),
                "--session-id".into(),
                "manual-id".into(),
                "{prompt}".into(),
            ],
            ..Default::default()
        };
        let launch_explicit = DshAdapter
            .prepare_launch(
                &explicit_cfg,
                "hello",
                &dir,
                None,
                None,
                Some("session-ignored"),
            )
            .unwrap();
        assert_eq!(
            launch_explicit.args,
            vec!["--json", "--session-id", "manual-id", "hello"]
        );
    }

    #[test]
    fn custom_args_inject_resume_for_claude_codex_and_opencode() {
        let dir = std::env::temp_dir();

        let cc_cfg = WorkerConfig {
            cmd: "claude".into(),
            args: vec!["-p".into(), "--output-format".into(), "stream-json".into()],
            ..Default::default()
        };
        let cc = ClaudeCodeAdapter
            .prepare_launch(&cc_cfg, "next", &dir, None, None, Some("cc-1"))
            .unwrap();
        assert_eq!(
            cc.args,
            vec!["-p", "--output-format", "stream-json", "--resume", "cc-1"]
        );

        let cx_cfg = WorkerConfig {
            cmd: "codex".into(),
            args: vec!["exec".into(), "--json".into(), "-".into()],
            ..Default::default()
        };
        let cx = CodexAdapter
            .prepare_launch(&cx_cfg, "next", &dir, None, None, Some("thr-9"))
            .unwrap();
        assert_eq!(
            cx.args,
            vec!["exec", "resume", "thr-9", "--json", "--skip-git-repo-check", "-"]
        );

        let agy_cfg = WorkerConfig {
            cmd: "agy".into(),
            args: vec![
                "--output-format".into(),
                "stream-json".into(),
                "--print".into(),
                "{prompt}".into(),
            ],
            ..Default::default()
        };
        let agy = AntigravityAdapter
            .prepare_launch(&agy_cfg, "next", &dir, None, None, Some("conv-42"))
            .unwrap();
        assert_eq!(
            agy.args,
            vec![
                "--output-format",
                "stream-json",
                "--resume",
                "conv-42",
                "--print",
                "next"
            ]
        );

        let oc_cfg = WorkerConfig {
            cmd: "opencode".into(),
            args: vec!["run".into(), "--format".into(), "json".into(), "{prompt}".into()],
            ..Default::default()
        };
        let oc = OpenCodeAdapter
            .prepare_launch(&oc_cfg, "next", &dir, None, None, Some("oc-5"))
            .unwrap();
        assert_eq!(
            oc.args,
            vec!["run", "--format", "json", "--session", "oc-5", "next"]
        );
    }

    #[test]
    fn stale_session_error_detector_matches_adopt_and_lock_failures_only() {
        assert!(is_stale_session_error(
            r#"dsh: session "session-123" was recorded in "/a", not "/b""#,
            &[]
        ));
        assert!(is_stale_session_error(
            "",
            &["Error: session \"session-99\" not found".into()]
        ));
        assert!(is_stale_session_error(
            "No conversation found with session ID: abc",
            &[]
        ));
        assert!(is_stale_session_error(
            "thread not found: thr-123",
            &[]
        ));
        assert!(is_stale_session_error(
            "session \"s1\" is live in this process",
            &[]
        ));
        assert!(!is_stale_session_error("Connection refused to 127.0.0.1:18201", &[]));
        assert!(!is_stale_session_error("SyntaxError: invalid python code", &[]));
        assert!(is_stale_session_error(
            r#"conversation "00000000-0000-0000-0000-000000000000" not found"#,
            &[]
        ));
    }

    #[test]
    fn antigravity_adapter_preset_launch_and_golden_stream_json() {
        assert_eq!(
            infer_adapter_from_cmd("/usr/local/bin/agy"),
            WorkerAdapterKind::Antigravity
        );
        assert_eq!(
            infer_adapter_from_cmd("antigravity"),
            WorkerAdapterKind::Antigravity
        );
        let cfg = worker_preset_config(WorkerAdapterKind::Antigravity, None);
        assert_eq!(cfg.cmd, "agy");
        assert!(cfg.args.is_empty());

        let dir = std::env::temp_dir();
        let launch = AntigravityAdapter
            .prepare_launch(
                &cfg,
                "Summarize repo",
                &dir,
                Some("http://127.0.0.1:18201/v1"),
                Some(("http://127.0.0.1:18201/mcp", "tok-agy")),
                Some("275a1100-c9aa-440c-b48f-ab180eeed468"),
            )
            .unwrap();
        assert!(launch.stdin_prompt.is_none());
        assert!(!launch
            .env_overrides
            .iter()
            .any(|(k, _)| k == "OPENAI_BASE_URL"));
        assert!(launch
            .env_overrides
            .iter()
            .any(|(k, v)| k == "KVDIVE_MCP_URL" && v == "http://127.0.0.1:18201/mcp"));
        assert_eq!(
            launch.args,
            vec![
                "--output-format",
                "stream-json",
                "--disable-slash-commands",
                "--dangerously-skip-permissions",
                "--resume",
                "275a1100-c9aa-440c-b48f-ab180eeed468",
                "--print",
                "Summarize repo",
            ]
        );

        // Golden fixture verbatim from live `agy 1.5.32 --output-format stream-json`
        let lines = vec![
            r#"{"event":"init","conversation_id":"275a1100-c9aa-440c-b48f-ab180eeed468","init":{"cwd":"/tmp","tools":["read_file","write_file"]}}"#.to_string(),
            r#"{"event":"step_update","step_update":{"conversation_id":"275a1100-c9aa-440c-b48f-ab180eeed468","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"/tmp/out.md"}}}}"#.to_string(),
            r#"{"event":"step_update","step_update":{"conversation_id":"275a1100-c9aa-440c-b48f-ab180eeed468","step_index":2,"state":"DONE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","output":"wrote 12 bytes"}}}"#.to_string(),
            r#"{"event":"step_update","step_update":{"conversation_id":"275a1100-c9aa-440c-b48f-ab180eeed468","step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"ZEBRA-9"}}"#.to_string(),
            r#"{"event":"step_update","step_update":{"conversation_id":"275a1100-c9aa-440c-b48f-ab180eeed468","step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"\n","usage":{"input_tokens":2316,"output_tokens":50,"cache_read_tokens":36553}}}"#.to_string(),
            r#"{"event":"result","result":{"conversation_id":"275a1100-c9aa-440c-b48f-ab180eeed468","status":"SUCCESS","response":"ZEBRA-9\n","usage":{"input_tokens":40915,"output_tokens":301,"cache_read_tokens":57619}}}"#.to_string(),
        ];
        let mut events = Vec::new();
        for l in &lines {
            events.extend(AntigravityAdapter.parse_stream_line(l));
        }
        assert!(events.contains(&WorkerEvent::SessionId {
            id: "275a1100-c9aa-440c-b48f-ab180eeed468".into()
        }));
        assert!(events.iter().any(|e| matches!(
            e,
            WorkerEvent::ToolCall {
                name,
                summary,
                is_productive: true,
                ..
            } if name == "write_file" && summary.contains("/tmp/out.md")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            WorkerEvent::ToolResult { ok: true, .. }
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            WorkerEvent::Usage {
                cache_read_tokens: 36553,
                ..
            }
        )));
        assert_eq!(AntigravityAdapter.extract_summary(&lines, &[]), "ZEBRA-9");
    }

    #[test]
    fn antigravity_workspace_mcp_overlay_preserves_existing_and_restores_on_drop() {
        let workdir = std::env::temp_dir().join(format!("kv-agy-overlay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workdir);
        std::fs::create_dir_all(&workdir).unwrap();

        let cfg = worker_preset_config(WorkerAdapterKind::Antigravity, None);
        // Case 1: brand-new `.agents/mcp_config.json` created & fully removed on drop
        let launch = AntigravityAdapter
            .prepare_launch(
                &cfg,
                "Check desktop",
                &workdir,
                None,
                Some(("http://127.0.0.1:18201/mcp", "tok-overlay-1")),
                None,
            )
            .unwrap();
        let guard = launch
            .temp_mcp_guard
            .expect("antigravity must attach workspace MCP overlay guard");
        let cfg_file = workdir.join(".agents").join("mcp_config.json");
        assert!(cfg_file.is_file());
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_file).unwrap()).unwrap();
        assert_eq!(
            parsed["mcpServers"]["kvdive"]["serverUrl"],
            "http://127.0.0.1:18201/mcp"
        );
        assert_eq!(
            parsed["mcpServers"]["kvdive"]["headers"]["Authorization"],
            "Bearer tok-overlay-1"
        );
        drop(guard);
        assert!(!cfg_file.exists(), "ephemeral mcp_config.json must be removed");
        assert!(
            !workdir.join(".agents").exists(),
            "empty .agents dir created by guard must be removed"
        );

        // Case 2: existing user `.agents/mcp_config.json` is preserved & restored byte-for-byte
        std::fs::create_dir_all(workdir.join(".agents")).unwrap();
        let orig = r#"{"mcpServers":{"user_db":{"command":"sqlite-mcp"}}}"#;
        std::fs::write(&cfg_file, orig).unwrap();
        let launch2 = AntigravityAdapter
            .prepare_launch(
                &cfg,
                "Check desktop",
                &workdir,
                None,
                Some(("http://127.0.0.1:18201/mcp", "tok-overlay-2")),
                None,
            )
            .unwrap();
        let guard2 = launch2.temp_mcp_guard.unwrap();
        let merged: Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_file).unwrap()).unwrap();
        assert_eq!(merged["mcpServers"]["user_db"]["command"], "sqlite-mcp");
        assert_eq!(
            merged["mcpServers"]["kvdive"]["serverUrl"],
            "http://127.0.0.1:18201/mcp"
        );
        drop(guard2);
        assert_eq!(std::fs::read_to_string(&cfg_file).unwrap(), orig);

        let _ = std::fs::remove_dir_all(&workdir);
    }

    #[test]
    fn opencode_dynamic_mcp_bridge_uses_0600_temp_config_and_env_token() {
        let cfg = worker_preset_config(WorkerAdapterKind::OpenCode, None);
        let dir = std::env::temp_dir();
        let launch = OpenCodeAdapter
            .prepare_launch(
                &cfg,
                "Inspect window",
                &dir,
                None,
                Some(("http://127.0.0.1:18201/mcp", "tok-oc-secret")),
                Some("oc-sess-7"),
            )
            .unwrap();
        let guard = launch
            .temp_mcp_guard
            .expect("opencode must attach OPENCODE_CONFIG temp guard");
        let cfg_path = guard.path().to_path_buf();
        assert!(launch
            .env_overrides
            .iter()
            .any(|(k, v)| k == "OPENCODE_CONFIG" && v == cfg_path.to_string_lossy().as_ref()));
        assert!(launch
            .env_overrides
            .iter()
            .any(|(k, v)| k == "KVDIVE_MCP_TOKEN" && v == "tok-oc-secret"));
        let raw = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(
            !raw.contains("tok-oc-secret"),
            "OpenCode temp config must reference {{env:KVDIVE_MCP_TOKEN}} instead of plaintext secret"
        );
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["mcp"]["servers"]["kvdive"]["type"], "remote");
        assert_eq!(
            parsed["mcp"]["servers"]["kvdive"]["url"],
            "http://127.0.0.1:18201/mcp"
        );
        assert_eq!(parsed["mcp"]["servers"]["kvdive"]["oauth"], false);
        assert_eq!(
            parsed["mcp"]["servers"]["kvdive"]["headers"]["Authorization"],
            "Bearer {env:KVDIVE_MCP_TOKEN}"
        );
        drop(guard);
        assert!(!cfg_path.exists(), "temp OPENCODE_CONFIG file must be cleaned on drop");
    }

    #[test]
    fn capability_manifest_covers_every_first_class_slow_brain() {
        for kind in [
            WorkerAdapterKind::Dsh,
            WorkerAdapterKind::ClaudeCode,
            WorkerAdapterKind::Codex,
            WorkerAdapterKind::Antigravity,
            WorkerAdapterKind::OpenCode,
        ] {
            let caps = adapter_capabilities(kind);
            assert_eq!(caps.kind, kind);
            assert!(caps.supports_resume, "{:?} must support resume", kind);
            assert!(caps.streaming_events, "{:?} must stream events", kind);
            assert!(!caps.default_binary.is_empty());
        }
        assert!(!adapter_capabilities(WorkerAdapterKind::Generic).supports_resume);
    }
}
