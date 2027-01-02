use anyhow::Result;
use async_trait::async_trait;
use kv_client::LlmApiMode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }
    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }
    pub fn bounds_str(&self) -> String {
        format!("{},{},{},{}", self.left, self.top, self.right, self.bottom)
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WindowInfo {
    pub id: String,
    pub pid: u32,
    pub start: String,
    pub exe: String,
    pub name: String,
    #[serde(default)]
    pub uwp: Option<String>,
    #[serde(default, rename = "appId")]
    pub app_id: Option<String>,
    pub title: String,
    pub active: bool,
    pub min: bool,
    #[serde(default)]
    pub bounds: Option<String>,
    #[serde(default)]
    pub control: Option<String>,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default, rename = "docPath")]
    pub doc_path: Option<String>,
    #[serde(default, rename = "selectedFiles", skip_serializing_if = "Vec::is_empty")]
    pub selected_files: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub elevated: bool,
    #[serde(default)]
    pub frame: Option<String>,
    #[serde(default, rename = "clipSeq")]
    pub clip_seq: Option<u32>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default, rename = "preferredId")]
    pub preferred_id: Option<String>,
    #[serde(default)]
    pub selector: Option<String>,
}

impl WindowInfo {
    pub fn same_identity(&self, other: &WindowInfo) -> bool {
        self.id == other.id
            && self.pid == other.pid
            && self.start == other.start
            && self.exe == other.exe
            && self.selector == other.selector
            && self.app_id == other.app_id
    }

    pub fn is_self_window(&self) -> bool {
        let t = self.title.trim();
        let exe_low = self.exe.to_lowercase();
        t == "KV-Dive"
            || t == "KV-Dive HUD"
            || t == "KV-Dive Halo"
            || t.starts_with("KV-Dive 慢脑")
            || t.starts_with("KV-Dive Worker")
            || t.contains("KV-Dive.cmd")
            || t.contains("kv-dive.exe")
            || exe_low.ends_with("/kv-dive")
            || exe_low.ends_with("\\kv-dive.exe")
            || exe_low == "kv-dive"
            || exe_low == "kv-dive.exe"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppEntry {
    pub id: String,
    pub display_name: String,
    pub exe: Option<String>,
    pub is_running: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UiaElement {
    pub key: String,
    pub kind: String,
    pub name: String,
    pub value: Option<String>,
    pub focused: bool,
    pub enabled: bool,
    pub value_writable: bool,
    #[serde(default)]
    pub text_editable: bool,
    pub invoke_pattern: bool,
    pub select_pattern: bool,
    pub selected: bool,
    pub password: bool,
    pub inside_doc: bool,
    pub shallow: bool,
    pub bounds: Option<[i32; 4]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiaTreeSnapshot {
    pub window_id: String,
    pub title: String,
    pub bounds: String,
    pub elements: Vec<UiaElement>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayWindow {
    pub id: String,
    pub title: String,
    pub bounds: [i32; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenCapture {
    pub screen: Rect,
    pub protected: Vec<[i32; 4]>,
    pub overlays: Vec<OverlayWindow>,
    pub image_data_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CropCapture {
    pub crop_bounds: [i32; 4],
    pub image_data_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayClickResult {
    pub dispatched: bool,
    pub blocked: Option<String>,
    pub x: i32,
    pub y: i32,
    pub changed: bool,
    pub changed_cells: usize,
    pub max_delta: u8,
    pub window_gone: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WindowAction {
    Focus,
    Fit,
    Minimize,
    Maximize,
    Restore,
    Close,
    CloseAll,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Double,
    Hover,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderOp {
    pub op: String, // mkdir | rename | copy
    pub name: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub dest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellCommandResult {
    pub ok: bool,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub cwd: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Thinking,
    Observe,
    Action,
    Done,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub kind: ActivityKind,
    pub elapsed_ms: u64,
    pub summary: String,
    #[serde(default)]
    pub detail: String,
}

pub type ActivitySink = std::sync::Arc<dyn Fn(ActivityEvent) + Send + Sync>;

/// Live per-turn KV-cache efficiency & step progress pushed to the floating HUD.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudKvMetrics {
    pub kv_hit_pct: Option<u8>,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub llm_steps: usize,
}

pub type KvMetricsSink = std::sync::Arc<dyn Fn(HudKvMetrics) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudEvent {
    pub state: String,
    pub label: String,
    pub detail: String,
    pub sound: bool,
    pub tts: String,
}

/// Live snapshot of background slow-brain worker activity rendered inside the
/// floating HUD capsule and system tray menu.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerHudStatus {
    pub running_count: usize,
    pub job_id: String,
    pub task_preview: String,
    pub stage: String,
    pub elapsed_sec: u64,
    pub recent_step: String,
    #[serde(default)]
    pub recent_steps: Vec<String>,
    pub yielded_for_fg: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaloStyle {
    #[default]
    Click,
    Preview,
    Risky,
    Annotate,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HaloTarget {
    pub x: i32,
    pub y: i32,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub label: String,
    #[serde(default)]
    pub style: HaloStyle,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmRequest {
    pub action_label: String,
    pub detail: String,
    pub timeout_secs: u64,
    pub target: Option<HaloTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmDecision {
    Confirmed,
    Cancelled,
    Stopped,
    TimedOut,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultApp {
    pub name: String,
    pub id: String,
    #[serde(default = "default_true", rename = "fitSmall")]
    pub fit_small: bool,
}

fn default_true() -> bool {
    true
}

fn default_worker_timeout() -> u64 {
    240
}

/// Slow-brain CLI adapter preset controlling argument templates, MCP bridge wiring,
/// proxy isolation, and live structured event stream parsing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkerAdapterKind {
    /// Detect from `KVDIVE_WORKER_ADAPTER` or the configured `cmd` basename.
    #[default]
    Auto,
    /// DSH CLI (`--json` NDJSON event stream + local KVMem priority proxy).
    #[serde(alias = "dsh_cli")]
    Dsh,
    /// Claude Code CLI (`-p --output-format stream-json --verbose`, temp `0600` `--mcp-config`, stdin prompt).
    #[serde(alias = "claude_code", alias = "claude")]
    ClaudeCode,
    /// OpenAI Codex CLI (`exec --json -`, `-c mcp_servers.kvdive.*` with env bearer token, stdin prompt).
    #[serde(alias = "codex_cli", alias = "codex-cli")]
    Codex,
    /// Google Antigravity CLI (`agy --output-format stream-json --resume <id> --print <prompt>`).
    #[serde(alias = "agy", alias = "antigravity_cli", alias = "antigravity-cli")]
    Antigravity,
    /// OpenCode CLI (`run --format json`, `0600` temp `OPENCODE_CONFIG` MCP bridge).
    #[serde(rename = "opencode", alias = "open_code", alias = "open-code")]
    OpenCode,
    /// Arbitrary external CLI agent (plain text or generic JSONL + env-var MCP bridge).
    Generic,
}

impl WorkerAdapterKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dsh => "dsh",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::OpenCode => "opencode",
            Self::Generic => "generic",
        }
    }

    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "dsh" | "dsh-kvmem" | "dsh_cli" => Some(Self::Dsh),
            "claude-code" | "claude_code" | "claude" => Some(Self::ClaudeCode),
            "codex" | "codex-cli" | "codex_cli" => Some(Self::Codex),
            "antigravity" | "agy" | "antigravity-cli" | "antigravity_cli" => {
                Some(Self::Antigravity)
            }
            "opencode" | "open-code" | "open_code" => Some(Self::OpenCode),
            "generic" | "custom" => Some(Self::Generic),
            _ => None,
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        Self::parse_strict(raw).unwrap_or_default()
    }
}

/// Controls whether `OPENAI_BASE_URL` is pointed at KV-Dive's local KVMem priority proxy.
/// Independent of `:18201/mcp` desktop bridge injection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerProxyPolicy {
    /// Inject `OPENAI_BASE_URL` for local OpenAI-compatible workers (`dsh`, `generic`),
    /// while leaving cloud-native agents (`claude-code`, `codex`, `opencode`) on their
    /// own authenticated model backend.
    #[default]
    Auto,
    /// Always export `OPENAI_BASE_URL` to the local KVMem priority proxy (unless overridden in `env`).
    Always,
    /// Never export `OPENAI_BASE_URL` (MCP desktop bridge remains active).
    Never,
}

impl WorkerProxyPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "true",
            Self::Never => "false",
        }
    }

    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "true" | "1" | "always" | "on" | "yes" => Some(Self::Always),
            "false" | "0" | "never" | "off" | "no" => Some(Self::Never),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for WorkerProxyPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let val = serde_json::Value::deserialize(deserializer)?;
        match val {
            serde_json::Value::Bool(true) => Ok(Self::Always),
            serde_json::Value::Bool(false) => Ok(Self::Never),
            serde_json::Value::String(ref s) => Ok(Self::parse_strict(s).unwrap_or_default()),
            serde_json::Value::Null => Ok(Self::Auto),
            _ => Ok(Self::Auto),
        }
    }
}

/// Controls how task prompts are delivered to the slow-brain child process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerPromptTransport {
    /// Let the adapter decide (`stdin` for Claude Code / Codex, `{prompt}` arg for DSH / Generic).
    #[default]
    Auto,
    /// Pass task prompt via CLI arguments (`{prompt}` placeholder or appended trailing arg).
    Arg,
    /// Pipe task prompt cleanly over UTF-8 stdin and close EOF (avoids Windows `.cmd` length/newline limits).
    Stdin,
}

/// Optional external CLI agent ("slow brain") for deep research, multi-file coding,
/// HTML/report generation, and shell workflows while KV-Dive handles low-latency voice
/// control and live desktop interaction. Configured via user settings or env vars.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkerConfig {
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default = "default_worker_timeout", rename = "timeoutSec")]
    pub timeout_sec: u64,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default, rename = "showTerminal")]
    pub show_terminal: bool,
    #[serde(default, rename = "proxyPort")]
    pub proxy_port: Option<u16>,
    #[serde(default)]
    pub adapter: WorkerAdapterKind,
    #[serde(default, rename = "useKvmemProxy", alias = "use_kvmem_proxy")]
    pub use_kvmem_proxy: WorkerProxyPolicy,
    #[serde(default, rename = "promptTransport", alias = "prompt_transport")]
    pub prompt_transport: WorkerPromptTransport,
    #[serde(default, rename = "enableMcpBridge", alias = "enable_mcp_bridge")]
    pub enable_mcp_bridge: Option<bool>,
    /// Persist and resume the slow-brain CLI's native session ID per `(adapter, cmd, workdir)`
    /// across turns and restarts (default `true`; override via `DIVE_WORKER_PERSIST_SESSION`).
    #[serde(default, rename = "persistSession", alias = "persist_session")]
    pub persist_session: Option<bool>,
}

impl WorkerConfig {
    /// Whether persistent slow-brain session continuity is enabled (defaults to `true`).
    pub fn persist_session_enabled(&self) -> bool {
        if let Ok(raw) = std::env::var("DIVE_WORKER_PERSIST_SESSION") {
            match raw.trim().to_ascii_lowercase().as_str() {
                "0" | "false" | "off" | "no" => return false,
                "1" | "true" | "on" | "yes" => return true,
                _ => {}
            }
        }
        self.persist_session.unwrap_or(true)
    }
}

pub const DEFAULT_THINKING_BUDGET: u32 = 256;
pub const MAX_THINKING_BUDGET: u32 = 32_768;

fn default_thinking_budget() -> u32 {
    DEFAULT_THINKING_BUDGET
}

/// Live reasoning/thinking control mode for agent inference steps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingMode {
    /// Default backward-compatible mode: routine steps stay thinking-free while
    /// troubleshooting steps (`zoom_inspect`, `tool_error`, `false_refusal_retry`,
    /// `stuck_recovery`, `final_verify`) engage bounded short thinking.
    #[default]
    Adaptive,
    /// Enable thinking on every agent step, applying optional effort and budget (`0` = unlimited).
    On,
    /// Disable thinking on every agent step and skip adaptive short-thinking triggers.
    Off,
    /// Omit thinking/reasoning overrides so the LLM server / PolyStrata CLI defaults apply.
    Server,
}

impl ThinkingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Adaptive => "adaptive",
            Self::On => "on",
            Self::Off => "off",
            Self::Server => "server",
        }
    }

    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "adaptive" | "auto" | "short" => Some(Self::Adaptive),
            "on" | "always" | "enabled" | "true" | "1" => Some(Self::On),
            "off" | "never" | "disabled" | "false" | "0" => Some(Self::Off),
            "server" | "passthrough" | "server_default" | "server-default" => Some(Self::Server),
            _ => None,
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        Self::parse_strict(raw).unwrap_or_default()
    }
}

/// Normalize optional reasoning effort (`"low" | "medium" | "high" | "xhigh"`).
/// Empty strings, `"default"`, `"auto"`, `"none"`, or unrecognized values map to `None`.
pub fn normalize_thinking_effort(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim().to_ascii_lowercase();
    match s.as_str() {
        "low" => Some("low".to_string()),
        "medium" => Some("medium".to_string()),
        "high" => Some("high".to_string()),
        "xhigh" => Some("xhigh".to_string()),
        _ => None,
    }
}

/// Clamp thinking token budget into the valid `0..=32768` range.
pub fn clamp_thinking_budget(budget: u32) -> u32 {
    budget.min(MAX_THINKING_BUDGET)
}

/// Parse a thinking token budget string (default `256`, clamped to `0..=32768`).
pub fn parse_thinking_budget(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_THINKING_BUDGET)
        .min(MAX_THINKING_BUDGET)
}

/// Live thinking controls snapshot hot-reloaded on every agent step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingSettings {
    #[serde(default)]
    pub mode: ThinkingMode,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default = "default_thinking_budget")]
    pub budget: u32,
}

impl Default for ThinkingSettings {
    fn default() -> Self {
        Self {
            mode: ThinkingMode::Adaptive,
            effort: None,
            budget: DEFAULT_THINKING_BUDGET,
        }
    }
}

impl ThinkingSettings {
    pub fn normalized(self) -> Self {
        Self {
            mode: self.mode,
            effort: normalize_thinking_effort(self.effort.as_deref()),
            budget: clamp_thinking_budget(self.budget),
        }
    }
}

/// Fast-router dispatch tier controlling how much work runs ahead of `AgentSession`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastRouteMode {
    /// Plan A ("精简快路由", default): keeps only 6 unambiguous, zero-context
    /// reflex/window ops (`ignore`, `cancel`, `refuse`, `open`, `launch`, `window`)
    /// and delegates everything else to `AgentSession`. Disables `dive-compact`.
    #[default]
    Slim,
    /// Direct ("直达主模型"): skips the fast router and compact UIA lane entirely,
    /// routing every utterance straight into `AgentSession`.
    Direct,
    /// Full ("完整快路由"): legacy full fast router (`keys`, `controls`, `folder`,
    /// `desktop`, `clarify`, etc.) for low-spec / non-KVMem compatibility.
    Full,
}

impl FastRouteMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Slim => "slim",
            Self::Direct => "direct",
            Self::Full => "full",
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Self::Slim => 0,
            Self::Direct => 1,
            Self::Full => 2,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Direct,
            2 => Self::Full,
            _ => Self::Slim,
        }
    }

    /// Strict parser for persisted settings and HUD patches (`slim` | `direct` | `full`).
    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "slim" => Some(Self::Slim),
            "direct" => Some(Self::Direct),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    /// Flexible parser for `DIVE_FAST_MODE` and backward-compatible `DIVE_FAST` env vars.
    pub fn parse_env_value(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "slim" | "1" | "true" | "on" => Some(Self::Slim),
            "direct" | "0" | "false" | "off" | "none" => Some(Self::Direct),
            "full" | "legacy" | "all" => Some(Self::Full),
            _ => None,
        }
    }

    /// Resolve mode with explicit `DIVE_FAST_MODE` taking precedence over legacy `DIVE_FAST`.
    pub fn resolve_from_env_values(
        fast_mode_env: Option<&str>,
        fast_env: Option<&str>,
    ) -> Self {
        if let Some(m) = fast_mode_env.and_then(Self::parse_env_value) {
            return m;
        }
        if let Some(m) = fast_env.and_then(Self::parse_env_value) {
            return m;
        }
        Self::Slim
    }

    pub fn from_env() -> Self {
        let mode_env = std::env::var("DIVE_FAST_MODE").ok();
        let fast_env = std::env::var("DIVE_FAST").ok();
        Self::resolve_from_env_values(mode_env.as_deref(), fast_env.as_deref())
    }

    /// Whether the `dive-fast` LLM router runs ahead of `AgentSession`.
    pub fn uses_fast_router(self) -> bool {
        !matches!(self, Self::Direct)
    }

    /// Whether the `dive-compact` / `dive-compact-live` UIA control lane is allowed.
    pub fn allows_compact(self) -> bool {
        matches!(self, Self::Full)
    }

    /// Runtime op allowlist enforced by `fast.rs`.
    pub fn allows_op(self, op: &str) -> bool {
        match self {
            Self::Direct => false,
            Self::Slim => matches!(
                op,
                "ignore" | "cancel" | "refuse" | "open" | "launch" | "window"
            ),
            Self::Full => true,
        }
    }
}

/// Default base agent step budget before progress-aware extensions.
pub const DEFAULT_AGENT_BASE_STEPS: usize = 28;
/// Default ceiling for dynamically extended agent turns (`DIVE_MAX_EXTENDED_STEPS`).
pub const DEFAULT_MAX_EXTENDED_STEPS: usize = 64;
/// Hard upper bound for `DIVE_MAX_EXTENDED_STEPS`.
pub const MAX_ALLOWED_EXTENDED_STEPS: usize = 96;

fn default_max_extended_steps() -> usize {
    DEFAULT_MAX_EXTENDED_STEPS
}

/// Clamp `max_extended_steps` into `[DEFAULT_AGENT_BASE_STEPS..=MAX_ALLOWED_EXTENDED_STEPS]`.
pub fn clamp_max_extended_steps(steps: usize) -> usize {
    steps.clamp(DEFAULT_AGENT_BASE_STEPS, MAX_ALLOWED_EXTENDED_STEPS)
}

/// Streaming line-by-line Action DSL fast-lane policy (`DIVE_FAST_DSL`).
///
/// When enabled on pure-visual / canvas / real-time GUI surfaces, KV-Dive omits the
/// ~4.5K-token JSON tool schema, streams compact 6-10 token action lines (`click X Y`,
/// `drag X1 Y1 X2 Y2`, `stroke ...`, `type "..."`, `key ...`, `wait MS`, `done "..."`),
/// executes each action the instant its newline arrives, and escalates seamlessly back to
/// full structured `AgentSession` via `escalate "reason"` whenever Office/file/UIA tools
/// are needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastDslMode {
    #[default]
    Off,
    Auto,
    Force,
}

impl FastDslMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Force => "force",
        }
    }

    pub fn parse_env_value(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "no" | "disabled" => Some(Self::Off),
            "1" | "true" | "on" | "yes" | "auto" | "visual" => Some(Self::Auto),
            "force" | "always" | "all" => Some(Self::Force),
            _ => None,
        }
    }

    pub fn from_env() -> Self {
        std::env::var("DIVE_FAST_DSL")
            .ok()
            .and_then(|v| Self::parse_env_value(&v))
            .unwrap_or(Self::Off)
    }

    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Optional dual-tier routing configuration (Issue #17):
/// 1. Dual-endpoint / dual-model routing (`fastModel`, `fastUrl`, `fastApiKey`, `fastApiMode`)
///    routes routine low-ambiguity UI steps to a lightweight model while escalating planning,
///    errors, visual ambiguity, recovery, `final_verify` retries, and high-risk steps to the
///    primary strong model.
/// 2. Single-server adaptive thinking-budget tiering (`tieredThinking` / `DIVE_TIERED_THINKING=1`)
///    drops thinking budget on routine consecutive UI steps and raises it on complex/recovery steps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TieredRoutingConfig {
    #[serde(
        default,
        rename = "fastModel",
        alias = "fast_model",
        skip_serializing_if = "Option::is_none"
    )]
    pub fast_model: Option<String>,
    #[serde(
        default,
        rename = "fastUrl",
        alias = "fast_url",
        skip_serializing_if = "Option::is_none"
    )]
    pub fast_url: Option<String>,
    #[serde(
        default,
        rename = "fastApiKey",
        alias = "fast_api_key",
        skip_serializing_if = "Option::is_none"
    )]
    pub fast_api_key: Option<String>,
    #[serde(
        default,
        rename = "fastApiMode",
        alias = "fast_api_mode",
        skip_serializing_if = "Option::is_none"
    )]
    pub fast_api_mode: Option<LlmApiMode>,
    #[serde(default, rename = "tieredThinking", alias = "tiered_thinking")]
    pub tiered_thinking: bool,
    #[serde(
        default,
        rename = "tieredThinkLow",
        alias = "tiered_think_low",
        skip_serializing_if = "Option::is_none"
    )]
    pub tiered_think_low: Option<u32>,
    #[serde(
        default,
        rename = "tieredThinkHigh",
        alias = "tiered_think_high",
        skip_serializing_if = "Option::is_none"
    )]
    pub tiered_think_high: Option<u32>,
}

impl TieredRoutingConfig {
    /// Returns `true` when dual-model / dual-endpoint routing is configured.
    pub fn is_dual_model_enabled(&self) -> bool {
        self.fast_model
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .fast_url
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    /// Resolve effective fast endpoint URL, inheriting `primary_url` when only `fast_model` is set.
    pub fn effective_fast_url<'a>(&'a self, primary_url: &'a str) -> &'a str {
        self.fast_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(primary_url)
    }

    /// Resolve effective fast model name, inheriting `primary_model` when only `fast_url` is set.
    pub fn effective_fast_model<'a>(&'a self, primary_model: &'a str) -> &'a str {
        self.fast_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(primary_model)
    }

    /// Resolve effective fast wire protocol, inheriting `primary_mode` when unset.
    pub fn effective_fast_api_mode(&self, primary_mode: LlmApiMode) -> LlmApiMode {
        self.fast_api_mode.unwrap_or(primary_mode)
    }

    /// Resolve effective fast API key (explicit `fast_api_key`, or `primary_key` only when
    /// sharing the exact same endpoint URL).
    pub fn effective_fast_api_key(
        &self,
        primary_url: &str,
        primary_key: Option<&str>,
    ) -> Option<String> {
        if let Some(k) = self
            .fast_api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(k.to_string());
        }
        let eff_url = self.effective_fast_url(primary_url);
        if eff_url == primary_url {
            primary_key.map(|s| s.to_string())
        } else {
            None
        }
    }

    /// Returns `true` when either dual-model routing or single-server tiered thinking is active.
    pub fn is_active(&self) -> bool {
        self.is_dual_model_enabled() || self.tiered_thinking
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    pub model: String,
    pub kvmem_url: String,
    #[serde(default)]
    pub api_mode: LlmApiMode,
    #[serde(default)]
    pub api_key: Option<String>,
    pub defaults: HashMap<String, DefaultApp>,
    pub allow_apps: bool,
    pub allow_system_input: bool,
    pub folder_actions: bool,
    pub overlay_actions: bool,
    pub shell_actions: bool,
    pub fast_enabled: bool,
    #[serde(default)]
    pub fast_route_mode: FastRouteMode,
    #[serde(default)]
    pub fast_dsl_mode: FastDslMode,
    #[serde(default)]
    pub system_audio_enabled: bool,
    pub compact_enabled: bool,
    pub visual_enabled: bool,
    pub window_visual_refine: bool,
    pub verify_enabled: bool,
    pub kvcache_enabled: bool,
    pub screen_prewarm: bool,
    #[serde(default)]
    pub confirm_destructive: bool,
    pub visual_max_edge: u32,
    pub overlay_max_edge: u32,
    #[serde(default)]
    pub thinking_mode: ThinkingMode,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    #[serde(default = "default_thinking_budget", alias = "adaptive_think_budget")]
    pub thinking_budget: u32,
    #[serde(default)]
    pub tiered: TieredRoutingConfig,
    #[serde(default = "default_max_extended_steps")]
    pub max_extended_steps: usize,
    #[serde(default)]
    pub worker: Option<WorkerConfig>,
    #[serde(default)]
    pub async_worker: bool,
    #[serde(
        default,
        rename = "userHabits",
        alias = "user_habits",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub user_habits: Vec<String>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            kvmem_url: String::new(),
            api_mode: LlmApiMode::default(),
            api_key: None,
            defaults: HashMap::new(),
            allow_apps: false,
            allow_system_input: false,
            folder_actions: false,
            overlay_actions: false,
            shell_actions: false,
            fast_enabled: false,
            fast_route_mode: FastRouteMode::default(),
            fast_dsl_mode: FastDslMode::default(),
            system_audio_enabled: false,
            compact_enabled: false,
            visual_enabled: false,
            window_visual_refine: false,
            verify_enabled: false,
            kvcache_enabled: false,
            screen_prewarm: false,
            confirm_destructive: false,
            visual_max_edge: 0,
            overlay_max_edge: 0,
            thinking_mode: ThinkingMode::default(),
            thinking_effort: None,
            thinking_budget: DEFAULT_THINKING_BUDGET,
            tiered: TieredRoutingConfig::default(),
            max_extended_steps: DEFAULT_MAX_EXTENDED_STEPS,
            worker: None,
            async_worker: false,
            user_habits: Vec::new(),
        }
    }
}

impl EngineConfig {
    pub fn from_env_and_prefs(
        defaults: HashMap<String, DefaultApp>,
        allow_apps: bool,
        allow_system_input: bool,
    ) -> Self {
        let env_on = |k: &str| std::env::var(k).map(|v| v != "0").unwrap_or(true);
        let model = std::env::var("KVMEM_MODEL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("DIVE_MODEL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| "qwen4-35b-a3b".to_string());
        let kvmem_url = std::env::var("KVMEM_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("DIVE_KVMEM_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| "http://127.0.0.1:18200".to_string());
        let api_mode = LlmApiMode::from_env();
        let api_key = kv_client::api_key_env_vars_for_endpoint(&kvmem_url, api_mode)
            .into_iter()
            .find_map(|key| {
                std::env::var(key)
                    .ok()
                    .filter(|s| !s.trim().is_empty() && !kv_client::is_unexpanded_env_placeholder(s))
            });
        let visual_max_edge = std::env::var("DIVE_VISUAL_MAX_EDGE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1280);
        let overlay_max_edge = std::env::var("DIVE_OVERLAY_MAX_EDGE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1024);
        let thinking_mode = std::env::var("DIVE_THINK_MODE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| ThinkingMode::from_str_lossy(&s))
            .unwrap_or_default();
        let thinking_effort =
            normalize_thinking_effort(std::env::var("DIVE_THINK_EFFORT").ok().as_deref());
        let raw_budget = std::env::var("DIVE_THINK_BUDGET")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("DIVE_ADAPTIVE_THINK_BUDGET")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let thinking_budget = parse_thinking_budget(raw_budget.as_deref());
        let env_worker = std::env::var("KVDIVE_WORKER_CMD")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|cmd| {
                let args: Vec<String> = std::env::var("KVDIVE_WORKER_ARGS")
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                    .unwrap_or_default();
                let workdir = std::env::var("KVDIVE_WORKER_WORKDIR")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let timeout_sec = std::env::var("KVDIVE_WORKER_TIMEOUT_SEC")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(240);
                let proxy_port = std::env::var("KVDIVE_WORKER_PROXY_PORT")
                    .ok()
                    .and_then(|v| v.parse::<u16>().ok())
                    .filter(|&p| p > 0);
                let adapter = std::env::var("KVDIVE_WORKER_ADAPTER")
                    .ok()
                    .and_then(|v| WorkerAdapterKind::parse_strict(&v))
                    .unwrap_or_default();
                let use_kvmem_proxy = std::env::var("KVDIVE_WORKER_USE_PROXY")
                    .ok()
                    .and_then(|v| WorkerProxyPolicy::parse_strict(&v))
                    .unwrap_or_default();
                WorkerConfig {
                    cmd,
                    args,
                    workdir,
                    timeout_sec,
                    env: HashMap::new(),
                    show_terminal: false,
                    proxy_port,
                    adapter,
                    use_kvmem_proxy,
                    prompt_transport: WorkerPromptTransport::Auto,
                    enable_mcp_bridge: None,
                    persist_session: None,
                }
            });
        let fast_route_mode = FastRouteMode::from_env();
        let fast_enabled = fast_route_mode.uses_fast_router();
        let env_opt = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let fast_model = env_opt("DIVE_FAST_MODEL");
        let fast_url = env_opt("DIVE_FAST_URL").map(|s| s.trim_end_matches('/').to_string());
        let fast_api_key = env_opt("DIVE_FAST_API_KEY");
        let fast_api_mode =
            env_opt("DIVE_FAST_API_MODE").and_then(|s| LlmApiMode::parse_strict(&s));
        let tiered_thinking = std::env::var("DIVE_TIERED_THINKING")
            .ok()
            .map(|v| {
                let t = v.trim();
                t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("on")
            })
            .unwrap_or(false);
        let tiered_think_low = env_opt("DIVE_TIERED_THINK_LOW")
            .and_then(|v| v.parse::<u32>().ok())
            .map(|v| v.min(64));
        let tiered_think_high = env_opt("DIVE_TIERED_THINK_HIGH")
            .and_then(|v| v.parse::<u32>().ok())
            .map(|v| v.clamp(128, 4096));
        let tiered = TieredRoutingConfig {
            fast_model,
            fast_url,
            fast_api_key,
            fast_api_mode,
            tiered_thinking,
            tiered_think_low,
            tiered_think_high,
        };
        let max_extended_steps = env_opt("DIVE_MAX_EXTENDED_STEPS")
            .and_then(|v| v.parse::<usize>().ok())
            .map(clamp_max_extended_steps)
            .unwrap_or(DEFAULT_MAX_EXTENDED_STEPS);
        Self {
            model,
            kvmem_url,
            api_mode,
            api_key,
            defaults,
            allow_apps,
            allow_system_input,
            folder_actions: allow_apps && allow_system_input && env_on("DIVE_FILES"),
            overlay_actions: allow_apps && allow_system_input && env_on("DIVE_OVERLAY"),
            shell_actions: allow_apps && allow_system_input && env_on("DIVE_SHELL"),
            fast_enabled,
            fast_route_mode,
            fast_dsl_mode: FastDslMode::from_env(),
            system_audio_enabled: env_on("DIVE_SYSTEM_AUDIO"),
            compact_enabled: env_on("DIVE_COMPACT"),
            visual_enabled: env_on("DIVE_VISUAL"),
            window_visual_refine: env_on("DIVE_WINDOW_REFINE")
                && env_on("DIVE_WINDOW_VISUAL_REFINE"),
            verify_enabled: env_on("DIVE_VERIFY"),
            kvcache_enabled: env_on("DIVE_KVCACHE"),
            screen_prewarm: env_on("DIVE_SCREEN_PREWARM"),
            confirm_destructive: env_on("DIVE_CONFIRM_GATE"),
            visual_max_edge,
            overlay_max_edge,
            thinking_mode,
            thinking_effort,
            thinking_budget,
            tiered,
            max_extended_steps,
            worker: env_worker,
            async_worker: std::env::var("DIVE_ASYNC_WORKER")
                .map(|v| v == "1")
                .unwrap_or(false),
            user_habits: Vec::new(),
        }
    }

    /// Effective fast-router mode honoring legacy `fast_enabled: false` overrides.
    pub fn effective_fast_route_mode(&self) -> FastRouteMode {
        if !self.fast_enabled {
            FastRouteMode::Direct
        } else {
            self.fast_route_mode
        }
    }

    /// Whether the `dive-compact` UIA lane may be warmed or invoked.
    /// Always `false` in `Slim` and `Direct` modes so a KV cache slot is saved for `AgentSession`.
    pub fn effective_compact_enabled(&self) -> bool {
        self.compact_enabled && self.effective_fast_route_mode().allows_compact()
    }

    pub fn with_worker(mut self, worker: Option<WorkerConfig>) -> Self {
        if std::env::var("DIVE_WORKER").as_deref() == Ok("0") {
            self.worker = None;
            return self;
        }
        if self.worker.is_none() {
            let mut w = worker.filter(|w| !w.cmd.trim().is_empty());
            if let Some(ref mut wc) = w {
                if wc.proxy_port.is_none() {
                    wc.proxy_port = std::env::var("KVDIVE_WORKER_PROXY_PORT")
                        .ok()
                        .and_then(|v| v.parse::<u16>().ok())
                        .filter(|&p| p > 0);
                }
                if let Ok(raw) = std::env::var("KVDIVE_WORKER_ADAPTER") {
                    if let Some(parsed) = WorkerAdapterKind::parse_strict(&raw) {
                        wc.adapter = parsed;
                    }
                }
                if let Ok(raw) = std::env::var("KVDIVE_WORKER_USE_PROXY") {
                    if let Some(parsed) = WorkerProxyPolicy::parse_strict(&raw) {
                        wc.use_kvmem_proxy = parsed;
                    }
                }
            }
            self.worker = w;
        }
        self
    }

    pub fn with_async_worker(mut self, enabled: bool) -> Self {
        self.async_worker = enabled;
        self
    }

    pub fn with_worker_terminal(mut self, enabled: bool) -> Self {
        if let Some(ref mut w) = self.worker {
            w.show_terminal = enabled;
        }
        self
    }

    pub fn thinking_settings(&self) -> ThinkingSettings {
        ThinkingSettings {
            mode: self.thinking_mode,
            effort: self.thinking_effort.clone(),
            budget: self.thinking_budget,
        }
        .normalized()
    }
}

/// Default quiet-window duration (ms) for OS-native event-driven visual settle.
/// Validated across 1,065 real X11 (60 Hz) and Windows DXGI (165 Hz) GUI trials:
/// 25 ms bridges 60 Hz inter-frame intervals (max 23.1 ms) and occasional 165 Hz
/// dropped frames (max 18.3 ms) with 0% premature capture while avoiding excess lag.
pub const EVENT_SETTLE_QUIET_MS: u64 = 25;

/// Minimum dirty-rectangle area (px²) treated as a substantive UI paint during
/// event-driven settle; filters out 1×17 px text-caret blinks (`17 px²`).
pub const EVENT_SETTLE_MIN_DIRTY_AREA: i64 = 64;

/// Runtime opt-out switch for OS-native event-driven visual settle (`DIVE_EVENT_SETTLE=0`).
pub fn event_settle_enabled() -> bool {
    std::env::var("DIVE_EVENT_SETTLE").as_deref() != Ok("0")
}

/// Outcome returned by [`DesktopBackend::wait_for_visual_settle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualSettleOutcome {
    /// Target window emitted >= 1 substantive paint and then stayed quiet for `quiet_ms`.
    Settled {
        first_change_ms: u64,
        settled_ms: u64,
        change_events: u32,
    },
    /// Substantive paints kept arriving up to `max_wait_ms` (e.g., long CSS fade/animation).
    Capped {
        first_change_ms: u64,
        elapsed_ms: u64,
        change_events: u32,
    },
    /// No substantive paint arrived before `no_change_timeout_ms`.
    NoChange { elapsed_ms: u64 },
}

impl VisualSettleOutcome {
    pub fn observed_change(self) -> bool {
        matches!(
            self,
            VisualSettleOutcome::Settled { .. } | VisualSettleOutcome::Capped { .. }
        )
    }
}

/// Safety margin (in physical screen pixels) expanded around the active HUD rectangle
/// when deciding whether an automated pointer click or drag overlaps the HUD.
pub const HUD_CLICK_PASSTHROUGH_MARGIN_PX: i32 = 12;

/// Return `true` when `[left, top, right, bottom]` has positive width and height.
pub fn rect_is_non_empty(r: [i32; 4]) -> bool {
    r[2] > r[0] && r[3] > r[1]
}

/// Return `true` when two `[left, top, right, bottom]` screen rectangles overlap
/// with positive area.
pub fn rect_intersects(a: [i32; 4], b: [i32; 4]) -> bool {
    let l = a[0].max(b[0]);
    let t = a[1].max(b[1]);
    let r = a[2].min(b[2]);
    let bot = a[3].min(b[3]);
    r > l && bot > t
}

/// Expand a screen rectangle outward by `margin_px` using saturating integer arithmetic.
pub fn expand_rect(rect: [i32; 4], margin_px: i32) -> [i32; 4] {
    let m = margin_px.max(0);
    [
        rect[0].saturating_sub(m),
        rect[1].saturating_sub(m),
        rect[2].saturating_add(m),
        rect[3].saturating_add(m),
    ]
}

/// Return `true` when screen coordinate `(x, y)` falls inside `hud_rect` expanded by `margin_px`.
/// Works identically across negative-origin multi-monitor layouts and high-DPI physical coordinates.
pub fn point_overlaps_hud_rect(x: i32, y: i32, hud_rect: [i32; 4], margin_px: i32) -> bool {
    if !rect_is_non_empty(hud_rect) {
        return false;
    }
    let padded = expand_rect(hud_rect, margin_px);
    x >= padded[0] && x < padded[2] && y >= padded[1] && y < padded[3]
}

/// Return `true` when the inclusive bounding box spanning `(x1, y1)` to `(x2, y2)` (in either
/// order, including zero-height horizontal drags or zero-width vertical drags) overlaps
/// `hud_rect` expanded by `margin_px`.
pub fn rect_overlaps_hud_rect(
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    hud_rect: [i32; 4],
    margin_px: i32,
) -> bool {
    if !rect_is_non_empty(hud_rect) {
        return false;
    }
    let padded = expand_rect(hud_rect, margin_px);
    let span = [
        x1.min(x2),
        y1.min(y2),
        x1.max(x2).saturating_add(1),
        y1.max(y2).saturating_add(1),
    ];
    rect_intersects(span, padded)
}

/// Compute the inclusive `[min_x, min_y, max_x, max_y]` bounding box of a list of screen points.
pub fn points_bounding_box(points: &[(i32, i32)]) -> Option<[i32; 4]> {
    let &(first_x, first_y) = points.first()?;
    let mut min_x = first_x;
    let mut min_y = first_y;
    let mut max_x = first_x;
    let mut max_y = first_y;
    for &(x, y) in &points[1..] {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    Some([min_x, min_y, max_x, max_y])
}

/// Clip each dirty rectangle to `clip`, discard any rectangle fully contained in
/// `exclude` (e.g. an always-on-top HUD pill) and any rectangle whose area is below
/// `min_area` (e.g. blinking text carets), **before** computing the union bounding box.
///
/// Filtering per-rectangle before union prevents a distant caret blink from inflating
/// the dirty bounding box or falsely extending animation settle timers.
pub fn filter_and_union_dirty_rects(
    rects: &[[i32; 4]],
    clip: [i32; 4],
    exclude: Option<[i32; 4]>,
    min_area: i64,
) -> Option<[i32; 4]> {
    let mut union: Option<[i32; 4]> = None;
    for &raw in rects {
        if let Some(ex) = exclude {
            if raw[0] >= ex[0] && raw[1] >= ex[1] && raw[2] <= ex[2] && raw[3] <= ex[3] {
                continue;
            }
        }
        let l = raw[0].max(clip[0]);
        let t = raw[1].max(clip[1]);
        let r = raw[2].min(clip[2]);
        let b = raw[3].min(clip[3]);
        if r <= l || b <= t {
            continue;
        }
        let area = (r as i64 - l as i64) * (b as i64 - t as i64);
        if area < min_area {
            continue;
        }
        union = Some(match union {
            None => [l, t, r, b],
            Some(u) => [u[0].min(l), u[1].min(t), u[2].max(r), u[3].max(b)],
        });
    }
    union
}

/// Platform desktop operations abstracted cleanly so `kv-core` compiles and
/// runs full deterministic unit tests on macOS and Linux as well as Windows.
#[async_trait]
pub trait DesktopBackend: Send + Sync {
    async fn list_windows(
        &self,
        foreground_only: bool,
        with_frame: bool,
    ) -> Result<Vec<WindowInfo>>;
    async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool>;
    async fn send_keys(
        &self,
        target: &WindowInfo,
        chords: &[(String, Vec<String>)],
    ) -> Result<bool>;
    async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool>;
    async fn scroll_window(&self, target: &WindowInfo, delta_lines: i32) -> Result<bool>;
    async fn click_window_relative(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
    ) -> Result<bool>;
    async fn click_window_relative_button(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
        button: MouseButton,
    ) -> Result<bool> {
        if button == MouseButton::Left {
            self.click_window_relative(target, x_thousandths, y_thousandths)
                .await
        } else {
            Ok(false)
        }
    }
    async fn drag_window_relative(
        &self,
        _target: &WindowInfo,
        _from_x_thousandths: i32,
        _from_y_thousandths: i32,
        _to_x_thousandths: i32,
        _to_y_thousandths: i32,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Trace one or more continuous freehand mouse strokes (`[[x, y], ...]` in `0..1000`
    /// window-relative coordinates) with left button held throughout each stroke.
    async fn stroke_paths(
        &self,
        target: &WindowInfo,
        strokes: &[Vec<[i32; 2]>],
    ) -> Result<bool> {
        if strokes.is_empty() {
            return Ok(false);
        }
        let mut any_ok = false;
        for stroke in strokes {
            if stroke.len() < 2 {
                continue;
            }
            for win in stroke.windows(2) {
                let ok = self
                    .drag_window_relative(target, win[0][0], win[0][1], win[1][0], win[1][1])
                    .await?;
                any_ok |= ok;
            }
        }
        Ok(any_ok)
    }

    async fn read_uia(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot>;
    async fn invoke_uia(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool>;
    async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool>;
    async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool>;
    /// Inspect the UIA control located at screen coordinates `(x, y)` (e.g. after a `click_point`)
    /// and return a concise human-readable description including its live state (such as
    /// `[selected]` / `[on]`). Defaults to `None` on backends that do not implement hit-testing.
    async fn control_at_point(&self, _x: i32, _y: i32) -> Option<String> {
        None
    }

    async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String>;
    /// Optional fast path to capture a window directly as a downscaled 8-bit grayscale buffer
    /// `(width, height, luma_bytes)` without JPEG encoding/decoding. Backends that return
    /// `Ok(None)` fall back transparently to `capture_window` + JPEG decoding.
    async fn capture_window_gray(
        &self,
        _target: &WindowInfo,
        _max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        Ok(None)
    }
    /// Optional fast path to capture a window directly as a downscaled 24-bit RGB buffer
    /// `(width, height, rgb_bytes)` without an intermediate JPEG + base64 round-trip.
    /// Backends that return `Ok(None)` fall back transparently to `capture_window` + JPEG decoding.
    async fn capture_window_rgb(
        &self,
        _target: &WindowInfo,
        _max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        Ok(None)
    }
    /// Arm an OS-native visual-change watch (`XDamage` on Linux, `DXGI` on Windows)
    /// **before** injecting input so fast 3–10 ms paints are never missed.
    /// Returns `None` when unsupported or disabled (`DIVE_EVENT_SETTLE=0`).
    async fn begin_visual_watch(&self, _target: Option<&WindowInfo>) -> Option<u64> {
        None
    }
    /// Wait for the target window to finish painting using OS compositor damage/frame
    /// notifications (`quiet_ms` quiet window after the last substantive paint, bounded
    /// by `max_wait_ms` and `no_change_timeout_ms`). Returns `None` when unsupported so
    /// callers transparently fall back to sleep/poll verification.
    async fn wait_for_visual_settle(
        &self,
        _target: Option<&WindowInfo>,
        _watch_token: u64,
        _quiet_ms: u64,
        _max_wait_ms: u64,
        _no_change_timeout_ms: u64,
    ) -> Option<VisualSettleOutcome> {
        None
    }
    /// Capture a normalized `[x1, y1, x2, y2]` (`0..1000`) sub-rectangle of `target` at native
    /// resolution (capped only by `max_edge`), for fine layout inspection and sibling alignment.
    /// Defaults to cropping `capture_window(target, 0)` when a backend does not override it.
    async fn capture_window_region(
        &self,
        target: &WindowInfo,
        region_norm: [i32; 4],
        max_edge: u32,
    ) -> Result<String> {
        let full = self.capture_window(target, max_edge).await?;
        let Some((_, b64)) = full.split_once(";base64,") else {
            return Ok(full);
        };
        let Ok(bytes) =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64.trim())
        else {
            return Ok(full);
        };
        let Ok(dyn_img) = image::load_from_memory(&bytes) else {
            return Ok(full);
        };
        let rgb = dyn_img.to_rgb8();
        let (w, h) = rgb.dimensions();
        if w < 16 || h < 16 {
            return Ok(full);
        }
        let x1 = ((region_norm[0].clamp(0, 998) as f64) * (w as f64) / 1000.0).floor() as u32;
        let y1 = ((region_norm[1].clamp(0, 998) as f64) * (h as f64) / 1000.0).floor() as u32;
        let x2 = ((region_norm[2].clamp(x1 as i32 + 1, 1000) as f64) * (w as f64) / 1000.0)
            .ceil()
            .min(w as f64) as u32;
        let y2 = ((region_norm[3].clamp(y1 as i32 + 1, 1000) as f64) * (h as f64) / 1000.0)
            .ceil()
            .min(h as f64) as u32;
        let cw = x2.saturating_sub(x1).max(1);
        let ch = y2.saturating_sub(y1).max(1);
        let cropped = image::imageops::crop_imm(&rgb, x1, y1, cw, ch).to_image();
        let mut out = std::io::Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
        if enc.encode_image(&cropped).is_ok() {
            Ok(format!(
                "data:image/jpeg;base64,{}",
                base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    out.into_inner()
                )
            ))
        } else {
            Ok(full)
        }
    }
    async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture>;
    async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture>;
    async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult>;

    async fn list_apps(&self) -> Result<Vec<AppEntry>>;
    async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>>;
    async fn apply_folder(&self, folder_path: &str, op: &FolderOp) -> Result<String>;

    /// Execute a guarded local shell command inside the user's desktop session.
    /// Default returns unsupported for mock backends that do not implement shell execution.
    async fn run_command(
        &self,
        _command: &str,
        _cwd: Option<&str>,
        _timeout_ms: u64,
    ) -> Result<ShellCommandResult> {
        anyhow::bail!("local shell execution is not supported on this backend")
    }

    fn emit_halo(&self, _halo: &HaloTarget) {}

    fn clear_halo(&self) {}

    /// Optional hint of available physical RAM in MiB so heavy background captures
    /// (motion buffers, screen memory archiving) shed load gracefully under memory pressure.
    fn available_memory_mb(&self) -> Option<u64> {
        None
    }

    /// Request explicit local confirmation before executing a high-risk/destructive GUI action.
    /// Interactive desktop backends show a non-focus-stealing Confirm / Cancel / Stop overlay;
    /// headless/mock backends default to `Confirmed` unless overridden.
    async fn request_confirmation(&self, _req: &ConfirmRequest) -> ConfirmDecision {
        ConfirmDecision::Confirmed
    }
}

// Narrow capability sub-traits carved out of `DesktopBackend` so focused subsystems
// (`reanchor`, `verify`, `overlay`, `fast`) can depend on a minimal surface without
// coupling to all 37 desktop operations or colliding with `use kv_core::types::*`.
pub mod capabilities {
    use super::*;

#[async_trait]
pub trait WindowControl: Send + Sync {
    async fn list_windows(&self, foreground_only: bool, with_frame: bool)
        -> Result<Vec<WindowInfo>>;
    async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool>;
    async fn list_apps(&self) -> Result<Vec<AppEntry>>;
    async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>>;
}

#[async_trait]
pub trait InputDriver: Send + Sync {
    async fn send_keys(
        &self,
        target: &WindowInfo,
        chords: &[(String, Vec<String>)],
    ) -> Result<bool>;
    async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool>;
    async fn scroll_window(&self, target: &WindowInfo, delta_lines: i32) -> Result<bool>;
    async fn click_window_relative(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
    ) -> Result<bool>;
    async fn click_window_relative_button(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
        button: MouseButton,
    ) -> Result<bool>;
    async fn drag_window_relative(
        &self,
        target: &WindowInfo,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
    ) -> Result<bool>;
    async fn stroke_paths(
        &self,
        target: &WindowInfo,
        strokes: &[Vec<[i32; 2]>],
    ) -> Result<bool>;
}

#[async_trait]
pub trait CaptureBackend: Send + Sync {
    async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String>;
    async fn capture_window_gray(
        &self,
        target: &WindowInfo,
        max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>>;
    async fn capture_window_rgb(
        &self,
        target: &WindowInfo,
        max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>>;
    async fn capture_window_region(
        &self,
        target: &WindowInfo,
        region_norm: [i32; 4],
        max_edge: u32,
    ) -> Result<String>;
    async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture>;
    async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture>;
}

#[async_trait]
pub trait A11yBackend: Send + Sync {
    async fn read_uia(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot>;
    async fn invoke_uia(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool>;
    async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool>;
    async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool>;
    async fn control_at_point(&self, _x: i32, _y: i32) -> Option<String> {
        None
    }
}

#[async_trait]
pub trait ConfirmGate: Send + Sync {
    async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision;
}

/// Single transcribed speech segment captured from OS speaker loopback audio.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemAudioTranscript {
    pub seq: u64,
    pub age_ms: u64,
    pub duration_ms: u64,
    pub text: String,
}

/// Result returned by [`SystemAudioProvider::listen`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemAudioListenResult {
    pub active: bool,
    pub backend: String,
    pub is_playing: bool,
    pub listened_ms: u64,
    pub peak_rms: f32,
    pub segments: Vec<SystemAudioTranscript>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wav_base64: Option<String>,
}

/// OS-agnostic provider for desktop speaker-loopback transcription and on-demand listening.
/// Implemented in `kv-dive` via `kv-audio::SystemAudioMonitor` so `kv-core` stays free of
/// OS audio driver dependencies.
#[async_trait]
pub trait SystemAudioProvider: Send + Sync {
    fn is_active(&self) -> bool;
    fn backend_name(&self) -> &str;
    /// Non-blocking poll of any newly transcribed system-audio segments with `seq > last_seq`.
    fn poll_transcripts_since(&self, last_seq: u64) -> Vec<SystemAudioTranscript>;
    /// Recall recent transcripts (`duration_ms == 0`) or actively listen for `300..=10_000 ms`.
    async fn listen(
        &self,
        duration_ms: u64,
        recall_secs: u64,
        include_wav: bool,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<SystemAudioListenResult>;
}

#[async_trait]
impl<T: DesktopBackend + ?Sized> WindowControl for T {
    async fn list_windows(
        &self,
        foreground_only: bool,
        with_frame: bool,
    ) -> Result<Vec<WindowInfo>> {
        DesktopBackend::list_windows(self, foreground_only, with_frame).await
    }
    async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool> {
        DesktopBackend::window_action(self, target, action).await
    }
    async fn list_apps(&self) -> Result<Vec<AppEntry>> {
        DesktopBackend::list_apps(self).await
    }
    async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>> {
        DesktopBackend::launch_app(self, query, alt).await
    }
}

#[async_trait]
impl<T: DesktopBackend + ?Sized> InputDriver for T {
    async fn send_keys(
        &self,
        target: &WindowInfo,
        chords: &[(String, Vec<String>)],
    ) -> Result<bool> {
        DesktopBackend::send_keys(self, target, chords).await
    }
    async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool> {
        DesktopBackend::paste_text(self, target, text).await
    }
    async fn scroll_window(&self, target: &WindowInfo, delta_lines: i32) -> Result<bool> {
        DesktopBackend::scroll_window(self, target, delta_lines).await
    }
    async fn click_window_relative(&self, target: &WindowInfo, x: i32, y: i32) -> Result<bool> {
        DesktopBackend::click_window_relative(self, target, x, y).await
    }
    async fn click_window_relative_button(
        &self,
        target: &WindowInfo,
        x: i32,
        y: i32,
        button: MouseButton,
    ) -> Result<bool> {
        DesktopBackend::click_window_relative_button(self, target, x, y, button).await
    }
    async fn drag_window_relative(
        &self,
        target: &WindowInfo,
        fx: i32,
        fy: i32,
        tx: i32,
        ty: i32,
    ) -> Result<bool> {
        DesktopBackend::drag_window_relative(self, target, fx, fy, tx, ty).await
    }
    async fn stroke_paths(
        &self,
        target: &WindowInfo,
        strokes: &[Vec<[i32; 2]>],
    ) -> Result<bool> {
        DesktopBackend::stroke_paths(self, target, strokes).await
    }
}

#[async_trait]
impl<T: DesktopBackend + ?Sized> CaptureBackend for T {
    async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String> {
        DesktopBackend::capture_window(self, target, max_edge).await
    }
    async fn capture_window_gray(
        &self,
        target: &WindowInfo,
        max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        DesktopBackend::capture_window_gray(self, target, max_edge).await
    }
    async fn capture_window_rgb(
        &self,
        target: &WindowInfo,
        max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        DesktopBackend::capture_window_rgb(self, target, max_edge).await
    }
    async fn capture_window_region(
        &self,
        target: &WindowInfo,
        region_norm: [i32; 4],
        max_edge: u32,
    ) -> Result<String> {
        DesktopBackend::capture_window_region(self, target, region_norm, max_edge).await
    }
    async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture> {
        DesktopBackend::capture_screen(self, max_edge).await
    }
    async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture> {
        DesktopBackend::crop_screen(self, x, y, size).await
    }
}

#[async_trait]
impl<T: DesktopBackend + ?Sized> A11yBackend for T {
    async fn read_uia(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot> {
        DesktopBackend::read_uia(self, target, max_elements, max_depth, include_text).await
    }
    async fn invoke_uia(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool> {
        DesktopBackend::invoke_uia(self, target, key, select_only).await
    }
    async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool> {
        DesktopBackend::set_value_uia(self, target, key, text).await
    }
    async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool> {
        DesktopBackend::click_uia(self, target, key).await
    }
    async fn control_at_point(&self, x: i32, y: i32) -> Option<String> {
        DesktopBackend::control_at_point(self, x, y).await
    }
}

#[async_trait]
impl<T: DesktopBackend + ?Sized> ConfirmGate for T {
    async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision {
        DesktopBackend::request_confirmation(self, req).await
    }
}
}

pub use capabilities::{SystemAudioListenResult, SystemAudioProvider, SystemAudioTranscript};

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_adaptive_think_budget(raw: Option<&str>) -> u32 {
    parse_thinking_budget(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_think_budget_defaults_to_256_and_honors_explicit_zero() {
        assert_eq!(parse_adaptive_think_budget(None), 256);
        assert_eq!(parse_adaptive_think_budget(Some("")), 256);
        assert_eq!(parse_adaptive_think_budget(Some("invalid")), 256);
        assert_eq!(parse_adaptive_think_budget(Some("0")), 0);
        assert_eq!(parse_adaptive_think_budget(Some(" 0 ")), 0);
        assert_eq!(parse_adaptive_think_budget(Some("384")), 384);
        assert_eq!(parse_adaptive_think_budget(Some("4096")), 4096);
        assert_eq!(parse_adaptive_think_budget(Some("32768")), 32_768);
        assert_eq!(parse_adaptive_think_budget(Some("65536")), 32_768);
    }

    #[test]
    fn thinking_mode_serde_and_lossy_parsing() {
        assert_eq!(ThinkingMode::default(), ThinkingMode::Adaptive);
        for (raw, expected) in [
            ("adaptive", ThinkingMode::Adaptive),
            (" AUTO ", ThinkingMode::Adaptive),
            ("on", ThinkingMode::On),
            ("Always", ThinkingMode::On),
            ("off", ThinkingMode::Off),
            ("FALSE", ThinkingMode::Off),
            ("server", ThinkingMode::Server),
            ("passthrough", ThinkingMode::Server),
            ("unknown", ThinkingMode::Adaptive),
            ("", ThinkingMode::Adaptive),
        ] {
            assert_eq!(ThinkingMode::from_str_lossy(raw), expected, "raw={:?}", raw);
        }
        assert_eq!(ThinkingMode::parse_strict("bogus"), None);

        for (mode, wire) in [
            (ThinkingMode::Adaptive, "\"adaptive\""),
            (ThinkingMode::On, "\"on\""),
            (ThinkingMode::Off, "\"off\""),
            (ThinkingMode::Server, "\"server\""),
        ] {
            let s = serde_json::to_string(&mode).unwrap();
            assert_eq!(s, wire);
            let rt: ThinkingMode = serde_json::from_str(&s).unwrap();
            assert_eq!(rt, mode);
        }
    }

    #[test]
    fn thinking_effort_and_settings_normalize_cleanly() {
        assert_eq!(normalize_thinking_effort(None), None);
        assert_eq!(normalize_thinking_effort(Some("")), None);
        assert_eq!(normalize_thinking_effort(Some("   ")), None);
        assert_eq!(normalize_thinking_effort(Some("default")), None);
        assert_eq!(normalize_thinking_effort(Some("AUTO")), None);
        assert_eq!(normalize_thinking_effort(Some("bogus")), None);
        assert_eq!(normalize_thinking_effort(Some(" Low ")).as_deref(), Some("low"));
        assert_eq!(normalize_thinking_effort(Some("MEDIUM")).as_deref(), Some("medium"));
        assert_eq!(normalize_thinking_effort(Some("High")).as_deref(), Some("high"));
        assert_eq!(normalize_thinking_effort(Some(" XHigh ")).as_deref(), Some("xhigh"));

        let s = ThinkingSettings {
            mode: ThinkingMode::On,
            effort: Some(" HIGH ".into()),
            budget: 99_999,
        }
        .normalized();
        assert_eq!(s.mode, ThinkingMode::On);
        assert_eq!(s.effort.as_deref(), Some("high"));
        assert_eq!(s.budget, MAX_THINKING_BUDGET);
    }

    #[test]
    fn fast_route_mode_env_parsing_and_capabilities() {
        assert_eq!(FastRouteMode::default(), FastRouteMode::Slim);
        // Unset -> Slim
        assert_eq!(
            FastRouteMode::resolve_from_env_values(None, None),
            FastRouteMode::Slim
        );
        // Backward-compatible DIVE_FAST values
        for raw in ["0", "false", "FALSE", "off", "direct", "none"] {
            assert_eq!(
                FastRouteMode::resolve_from_env_values(None, Some(raw)),
                FastRouteMode::Direct,
                "DIVE_FAST={raw} must map to Direct"
            );
        }
        for raw in ["full", "FULL", "legacy", "all"] {
            assert_eq!(
                FastRouteMode::resolve_from_env_values(None, Some(raw)),
                FastRouteMode::Full,
                "DIVE_FAST={raw} must map to Full"
            );
        }
        for raw in ["slim", "1", "true", "on"] {
            assert_eq!(
                FastRouteMode::resolve_from_env_values(None, Some(raw)),
                FastRouteMode::Slim,
                "DIVE_FAST={raw} must map to Slim"
            );
        }
        // DIVE_FAST_MODE takes precedence over DIVE_FAST
        assert_eq!(
            FastRouteMode::resolve_from_env_values(Some("direct"), Some("full")),
            FastRouteMode::Direct
        );
        assert_eq!(
            FastRouteMode::resolve_from_env_values(Some("full"), Some("0")),
            FastRouteMode::Full
        );
        assert_eq!(
            FastRouteMode::resolve_from_env_values(Some("slim"), Some("0")),
            FastRouteMode::Slim
        );
        // Invalid DIVE_FAST_MODE falls back cleanly to valid DIVE_FAST or Slim
        assert_eq!(
            FastRouteMode::resolve_from_env_values(Some("bogus"), Some("full")),
            FastRouteMode::Full
        );
        assert_eq!(
            FastRouteMode::resolve_from_env_values(Some("bogus"), None),
            FastRouteMode::Slim
        );
        // Strict parser rejects booleans/aliases reserved for env vars
        assert_eq!(FastRouteMode::parse_strict("slim"), Some(FastRouteMode::Slim));
        assert_eq!(
            FastRouteMode::parse_strict("DIRECT"),
            Some(FastRouteMode::Direct)
        );
        assert_eq!(FastRouteMode::parse_strict("full"), Some(FastRouteMode::Full));
        assert_eq!(FastRouteMode::parse_strict("legacy"), None);
        assert_eq!(FastRouteMode::parse_strict("1"), None);

        // Capability and allowlist contracts
        assert!(FastRouteMode::Slim.uses_fast_router());
        assert!(!FastRouteMode::Slim.allows_compact());
        assert!(!FastRouteMode::Direct.uses_fast_router());
        assert!(!FastRouteMode::Direct.allows_compact());
        assert!(FastRouteMode::Full.uses_fast_router());
        assert!(FastRouteMode::Full.allows_compact());

        for op in ["ignore", "cancel", "refuse", "open", "launch", "window"] {
            assert!(FastRouteMode::Slim.allows_op(op), "Slim must allow {op}");
            assert!(!FastRouteMode::Direct.allows_op(op));
            assert!(FastRouteMode::Full.allows_op(op));
        }
        for op in [
            "keys", "controls", "folder", "mkdir", "rename", "copy", "desktop", "clarify",
            "delegate", "unknown",
        ] {
            assert!(!FastRouteMode::Slim.allows_op(op), "Slim must reject {op}");
        }

        // Legacy EngineConfig { fast_enabled: false, .. } forces Direct & disables compact
        let mut cfg = EngineConfig {
            fast_enabled: false,
            fast_route_mode: FastRouteMode::Full,
            compact_enabled: true,
            ..Default::default()
        };
        assert_eq!(cfg.effective_fast_route_mode(), FastRouteMode::Direct);
        assert!(!cfg.effective_compact_enabled());
        cfg.fast_enabled = true;
        assert_eq!(cfg.effective_fast_route_mode(), FastRouteMode::Full);
        assert!(cfg.effective_compact_enabled());
        cfg.fast_route_mode = FastRouteMode::Slim;
        assert!(!cfg.effective_compact_enabled());
    }
}

#[cfg(test)]
mod visual_settle_tests {
    use super::*;

    #[test]
    fn dirty_rect_filter_drops_caret_before_union() {
        let clip = [0, 0, 1280, 800];
        let caret = [120, 68, 121, 85];
        let scroll_area = [20, 200, 1250, 628];
        let merged = filter_and_union_dirty_rects(
            &[caret, scroll_area],
            clip,
            None,
            EVENT_SETTLE_MIN_DIRTY_AREA,
        );
        assert_eq!(merged, Some(scroll_area));
        assert_eq!(
            filter_and_union_dirty_rects(&[caret], clip, None, EVENT_SETTLE_MIN_DIRTY_AREA),
            None
        );
    }

    #[test]
    fn dirty_rect_filter_excludes_hud_and_clips_to_window() {
        let clip = [100, 100, 900, 700];
        let hud = [700, 20, 1100, 140];
        let hud_pill_paint = [720, 30, 1080, 130];
        let win_paint = [50, 200, 400, 300];
        let merged = filter_and_union_dirty_rects(
            &[hud_pill_paint, win_paint],
            clip,
            Some(hud),
            EVENT_SETTLE_MIN_DIRTY_AREA,
        );
        assert_eq!(merged, Some([100, 200, 400, 300]));
    }

    #[test]
    fn rect_intersects_handles_touching_and_overlapping_edges() {
        assert!(!rect_intersects([0, 0, 100, 100], [100, 0, 200, 100]));
        assert!(rect_intersects([0, 0, 100, 100], [99, 50, 200, 150]));
    }

    #[test]
    fn hud_click_passthrough_geometry_handles_margin_dpi_multimonitor_and_drags() {
        let hud = [1500, 20, 1900, 240];
        let m = HUD_CLICK_PASSTHROUGH_MARGIN_PX;

        // Interior and exact edges
        assert!(point_overlaps_hud_rect(1700, 130, hud, m));
        assert!(point_overlaps_hud_rect(1500, 20, hud, m));
        // Within 12px margin outside HUD
        assert!(point_overlaps_hud_rect(1488, 130, hud, m));
        assert!(point_overlaps_hud_rect(1911, 251, hud, m));
        // Just outside 12px margin -> zero overhead
        assert!(!point_overlaps_hud_rect(1487, 130, hud, m));
        assert!(!point_overlaps_hud_rect(1912, 130, hud, m));
        assert!(!point_overlaps_hud_rect(1700, 252, hud, m));
        assert!(!point_overlaps_hud_rect(500, 500, hud, m));

        // Empty/hidden HUD rect never overlaps
        assert!(!point_overlaps_hud_rect(0, 0, [0, 0, 0, 0], m));
        assert!(!rect_overlaps_hud_rect(0, 0, 100, 100, [0, 0, 0, 0], m));
        assert!(!point_overlaps_hud_rect(100, 100, [200, 200, 100, 100], m));

        // Negative-origin multi-monitor physical coordinates (left external display)
        let left_mon_hud = [-420, -1060, -20, -820];
        assert!(point_overlaps_hud_rect(-432, -900, left_mon_hud, m));
        assert!(!point_overlaps_hud_rect(-433, -900, left_mon_hud, m));
        assert!(rect_overlaps_hud_rect(-600, -900, -10, -900, left_mon_hud, m));

        // High-DPI 4K / 200% coordinates (e.g. 3840x2160)
        let hidpi_hud = [3020, 36, 3804, 620];
        assert!(point_overlaps_hud_rect(3008, 400, hidpi_hud, m));
        assert!(!point_overlaps_hud_rect(3007, 400, hidpi_hud, m));

        // Zero-height horizontal drag & reversed vertical drag crossing HUD
        assert!(rect_overlaps_hud_rect(1200, 130, 1800, 130, hud, m));
        assert!(rect_overlaps_hud_rect(1800, 130, 1200, 130, hud, m));
        assert!(rect_overlaps_hud_rect(1600, 400, 1600, 100, hud, m));
        assert!(!rect_overlaps_hud_rect(100, 130, 1400, 130, hud, m));

        // Diagonal drag whose bounding box clips HUD corner
        assert!(rect_overlaps_hud_rect(1400, 300, 1550, 200, hud, m));

        // Extreme coordinate overflow safety
        assert!(!point_overlaps_hud_rect(
            i32::MIN,
            i32::MIN,
            [i32::MAX - 100, i32::MAX - 100, i32::MAX, i32::MAX],
            m
        ));
        assert!(rect_overlaps_hud_rect(
            i32::MAX - 5,
            i32::MAX - 5,
            i32::MAX,
            i32::MAX,
            [i32::MAX - 100, i32::MAX - 100, i32::MAX, i32::MAX],
            m
        ));

        // Stroke path bounding box
        assert_eq!(points_bounding_box(&[]), None);
        assert_eq!(
            points_bounding_box(&[(300, 400), (-50, 900), (1520, 120)]),
            Some([-50, 120, 1520, 900])
        );
    }

    #[test]
    fn worker_adapter_kind_serde_matches_as_str_and_accepts_aliases() {
        for kind in [
            WorkerAdapterKind::Auto,
            WorkerAdapterKind::Dsh,
            WorkerAdapterKind::ClaudeCode,
            WorkerAdapterKind::Codex,
            WorkerAdapterKind::Antigravity,
            WorkerAdapterKind::OpenCode,
            WorkerAdapterKind::Generic,
        ] {
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
            let roundtrip: WorkerAdapterKind = serde_json::from_str(&json).unwrap();
            assert_eq!(roundtrip, kind);
        }
        for (raw, expected) in [
            ("\"opencode\"", WorkerAdapterKind::OpenCode),
            ("\"open-code\"", WorkerAdapterKind::OpenCode),
            ("\"open_code\"", WorkerAdapterKind::OpenCode),
            ("\"agy\"", WorkerAdapterKind::Antigravity),
            ("\"antigravity\"", WorkerAdapterKind::Antigravity),
            ("\"claude\"", WorkerAdapterKind::ClaudeCode),
            ("\"claude-code\"", WorkerAdapterKind::ClaudeCode),
            ("\"codex\"", WorkerAdapterKind::Codex),
            ("\"dsh\"", WorkerAdapterKind::Dsh),
        ] {
            let parsed: WorkerAdapterKind = serde_json::from_str(raw).unwrap();
            assert_eq!(parsed, expected, "raw={}", raw);
        }
    }
}
