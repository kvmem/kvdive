//! Cross-platform HUD state hub + localhost SSE/HTTP server for the shared macOS-style
//! lightweight web frontend (Windows WebView2, Linux GTK3/WebKit2, and browser fallback).

use crate::types::{
    ActivityEvent, ActivityKind, ConfirmDecision, HudEvent, HudKvMetrics, WorkerHudStatus,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

const HUD_HTML: &str = include_str!("../assets/hud/index.html");
const MAX_STEP_ROWS: usize = 32;
const MAX_HISTORY_ENTRIES: usize = 6;
const COLLAPSE_SHORT_MS: u64 = 2200;
const COLLAPSE_RICH_MS: u64 = 8000;

fn default_api_mode() -> String {
    "openai_compatible".into()
}

fn default_thinking_mode() -> String {
    "adaptive".into()
}

fn default_thinking_budget() -> u32 {
    crate::types::DEFAULT_THINKING_BUDGET
}

fn default_fast_route_mode() -> String {
    "slim".into()
}

fn default_dock_corner() -> String {
    "top-right".into()
}

fn default_asr_backend() -> String {
    "auto".into()
}

fn default_asr_lang() -> String {
    "auto".into()
}

fn default_true() -> bool {
    true
}

/// Redacted summary of one user-saved endpoint profile surfaced to the HUD Settings drawer.
/// Raw API keys are NEVER sent over localhost HTTP/SSE.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudEndpointProfileView {
    pub name: String,
    pub url: String,
    #[serde(default = "default_api_mode")]
    pub api_mode: String,
    pub model: String,
    #[serde(default)]
    pub has_api_key: bool,
    #[serde(default)]
    pub active: bool,
}

/// Summary of one first-class slow-brain CLI detected (or supported) on the local host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudDetectedWorkerView {
    pub adapter: String,
    pub display_name: String,
    pub binary: String,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub mcp_mode: String,
}

/// Compact summary of one persisted slow-brain long-horizon session surfaced in HUD.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudWorkerSessionView {
    pub scope_key: String,
    pub session_id: String,
    pub adapter: String,
    pub cmd: String,
    pub workdir: String,
    pub turns: u32,
    #[serde(default)]
    pub last_summary: String,
    #[serde(default)]
    pub updated_at_epoch_sec: u64,
}

/// Runtime settings snapshot surfaced to the HUD Settings drawer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudSettingsState {
    pub kvmem_url: String,
    #[serde(default = "default_api_mode")]
    pub api_mode: String,
    pub model: String,
    pub has_api_key: bool,
    pub endpoint_ok: bool,
    pub endpoint_detail: String,
    #[serde(default = "default_thinking_mode")]
    pub thinking_mode: String,
    #[serde(default)]
    pub thinking_effort: String,
    #[serde(default = "default_thinking_budget")]
    pub thinking_budget: u32,
    pub voice_available: bool,
    pub voice_backend: String,
    pub voice_mode: String,
    pub voice_session_active: bool,
    pub ptt_shortcut: String,
    pub echo_suppress: String,
    pub loopback_active: bool,
    #[serde(default)]
    pub echo_bypass_headphones: bool,
    #[serde(default)]
    pub media_paused: bool,
    pub voice_idle_sec: u64,
    pub input_device: String,
    pub active_mic_name: String,
    pub available_mics: Vec<String>,
    #[serde(default = "default_asr_backend")]
    pub asr_backend: String,
    #[serde(default)]
    pub asr_url: String,
    #[serde(default)]
    pub asr_model: String,
    #[serde(default)]
    pub has_asr_api_key: bool,
    #[serde(default = "default_asr_lang")]
    pub asr_lang: String,
    #[serde(default)]
    pub asr_hotwords: String,
    #[serde(default)]
    pub asr_sensevoice_available: bool,
    #[serde(default)]
    pub asr_qwen3_available: bool,
    pub confirm_destructive: bool,
    #[serde(default = "default_fast_route_mode")]
    pub fast_route_mode: String,
    pub sound_enabled: bool,
    #[serde(default = "default_dock_corner")]
    pub dock_corner: String,
    pub autostart_supported: bool,
    pub autostart_enabled: bool,
    #[serde(default)]
    pub saved_endpoints: Vec<HudEndpointProfileView>,
    #[serde(default)]
    pub user_habits: String,
    #[serde(default)]
    pub onboarding_done: bool,
    #[serde(default)]
    pub worker_enabled: bool,
    #[serde(default)]
    pub worker_adapter: String,
    #[serde(default)]
    pub worker_display_name: String,
    #[serde(default)]
    pub worker_cmd: String,
    #[serde(default)]
    pub worker_workdir: String,
    #[serde(default)]
    pub worker_persist_session: bool,
    #[serde(default)]
    pub worker_mcp_mode: String,
    #[serde(default)]
    pub worker_session_scope: String,
    #[serde(default)]
    pub detected_workers: Vec<HudDetectedWorkerView>,
    #[serde(default)]
    pub worker_sessions: Vec<HudWorkerSessionView>,
}

impl Default for HudSettingsState {
    fn default() -> Self {
        Self {
            kvmem_url: "http://127.0.0.1:18200".into(),
            api_mode: default_api_mode(),
            model: "qwen4-35b-a3b".into(),
            has_api_key: false,
            endpoint_ok: false,
            endpoint_detail: "检测中…".into(),
            thinking_mode: default_thinking_mode(),
            thinking_effort: String::new(),
            thinking_budget: default_thinking_budget(),
            voice_available: false,
            voice_backend: "文字模式".into(),
            voice_mode: "session".into(),
            voice_session_active: false,
            ptt_shortcut: "Alt+V".into(),
            echo_suppress: "aec".into(),
            loopback_active: false,
            echo_bypass_headphones: false,
            media_paused: false,
            voice_idle_sec: 180,
            input_device: String::new(),
            active_mic_name: String::new(),
            available_mics: Vec::new(),
            asr_backend: default_asr_backend(),
            asr_url: String::new(),
            asr_model: String::new(),
            has_asr_api_key: false,
            asr_lang: default_asr_lang(),
            asr_hotwords: String::new(),
            asr_sensevoice_available: false,
            asr_qwen3_available: false,
            confirm_destructive: true,
            fast_route_mode: default_fast_route_mode(),
            sound_enabled: true,
            dock_corner: default_dock_corner(),
            autostart_supported: cfg!(windows),
            autostart_enabled: false,
            saved_endpoints: Vec::new(),
            user_habits: String::new(),
            onboarding_done: false,
            worker_enabled: false,
            worker_adapter: "off".into(),
            worker_display_name: "未启用".into(),
            worker_cmd: String::new(),
            worker_workdir: "~/KV-Dive-Workspace".into(),
            worker_persist_session: true,
            worker_mcp_mode: String::new(),
            worker_session_scope: String::new(),
            detected_workers: Vec::new(),
            worker_sessions: Vec::new(),
        }
    }
}

/// Partial update sent by the HUD Settings drawer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudSettingsPatch {
    #[serde(default)]
    pub voice_mode: Option<String>,
    #[serde(default)]
    pub echo_suppress: Option<String>,
    #[serde(default)]
    pub voice_idle_sec: Option<u64>,
    #[serde(default)]
    pub input_device: Option<String>,
    #[serde(default)]
    pub asr_backend: Option<String>,
    #[serde(default)]
    pub asr_url: Option<String>,
    #[serde(default)]
    pub asr_model: Option<String>,
    #[serde(default)]
    pub asr_api_key: Option<String>,
    #[serde(default)]
    pub asr_lang: Option<String>,
    #[serde(default)]
    pub asr_hotwords: Option<String>,
    #[serde(default)]
    pub confirm_destructive: Option<bool>,
    #[serde(default)]
    pub fast_route_mode: Option<String>,
    #[serde(default)]
    pub sound_enabled: Option<bool>,
    #[serde(default)]
    pub dock_corner: Option<String>,
    #[serde(default)]
    pub autostart_enabled: Option<bool>,
    #[serde(default)]
    pub kvmem_url: Option<String>,
    #[serde(default)]
    pub api_mode: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub thinking_mode: Option<String>,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    #[serde(default)]
    pub thinking_budget: Option<u32>,
    #[serde(default)]
    pub user_habits: Option<String>,
    #[serde(default)]
    pub onboarding_done: Option<bool>,
}

/// Unified user/system HUD signal shared across Windows and Linux runtimes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HudSignal {
    Stop,
    Mute,
    ToggleSound,
    Takeover,
    CancelWorkers,
    OpenWorkspace,
    OpenFile(String),
    SubmitPrompt(String),
    ToggleVoiceSession,
    PttState(bool),
    HudInteracting(bool),
    ToggleAutostart,
    UpdateSettings(Box<HudSettingsPatch>),
    SaveEndpointProfile {
        name: String,
        url: String,
        api_mode: String,
        model: String,
        api_key: Option<String>,
    },
    SwitchEndpointProfile {
        name: String,
    },
    DeleteEndpointProfile {
        name: String,
    },
    UpdateWorker {
        enabled: bool,
        adapter: String,
        cmd: String,
        workdir: String,
        persist_session: bool,
    },
    ResetWorkerSessions {
        workdir: Option<String>,
    },
    StartVoiceTest,
    CancelVoiceTest,
    RunRoutine {
        id: String,
        params: BTreeMap<String, String>,
    },
    SaveLastRoutine {
        id: String,
        name: Option<String>,
    },
    UndoSnapshot(Option<String>),
    RefreshPanels,
    ProbeHealth,
    PowerResume,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudStep {
    pub kind: ActivityKind,
    pub elapsed_ms: u64,
    pub summary: String,
    pub detail: String,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudHistoryItem {
    pub id: u64,
    pub state: String,
    pub label: String,
    pub prompt: String,
    pub reply: String,
    pub elapsed_ms: Option<u64>,
    #[serde(default)]
    pub kv_hit_pct: Option<u8>,
    pub steps: Vec<HudStep>,
    pub artifacts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudConfirmView {
    pub action_label: String,
    pub detail: String,
    pub remaining_secs: u64,
}

/// Compact parameter metadata for one HUD routine card.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudRoutineParamView {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub default_value: String,
    #[serde(default)]
    pub required: bool,
}

/// Summary of a built-in or user routine surfaced inside the HUD drawer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudRoutineView {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub confirm_before_run: bool,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub params: Vec<HudRoutineParamView>,
    #[serde(default)]
    pub step_count: usize,
}

/// Sanitized audit trail entry surfaced in the HUD Undo & Safety timeline.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudAuditEntryView {
    pub ts_utc: String,
    pub action: String,
    pub outcome: String,
    pub summary: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub snapshot_id: String,
}

/// Summary of one pre-edit file rollback snapshot surfaced in the HUD Undo panel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudUndoSnapshotView {
    pub id: String,
    pub created_utc: String,
    #[serde(default)]
    pub reason: String,
    pub file_count: usize,
    pub total_bytes: u64,
    #[serde(default)]
    pub files: Vec<String>,
}

/// Inline status banner returned after executing an Undo snapshot restore from the HUD.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudUndoFeedback {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub snapshot_id: String,
    #[serde(default)]
    pub restored_count: usize,
}

/// Live result / state of the in-Settings 3-second voice & ASR self-test.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HudVoiceTestState {
    pub active: bool,
    /// `"listening" | "transcribing" | "done" | "empty" | "error"`
    pub status: String,
    #[serde(default)]
    pub raw_text: String,
    #[serde(default)]
    pub repaired_text: String,
    #[serde(default)]
    pub asr_ms: u64,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub hints: Vec<String>,
    #[serde(default)]
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudSnapshot {
    pub seq: u64,
    pub state: String,
    pub label: String,
    pub detail: String,
    pub prompt: String,
    pub reply: String,
    pub elapsed_ms: Option<u64>,
    pub turn_active: bool,
    pub recently_finished: bool,
    pub audio_level: f32,
    #[serde(default)]
    pub mic_level: f32,
    #[serde(default)]
    pub kv_hit_pct: Option<u8>,
    #[serde(default)]
    pub kv_prompt_tokens: u64,
    #[serde(default)]
    pub kv_cached_tokens: u64,
    #[serde(default)]
    pub step_count: usize,
    pub steps: Vec<HudStep>,
    pub artifacts: Vec<String>,
    pub history: Vec<HudHistoryItem>,
    pub worker: Option<WorkerHudStatus>,
    pub confirm: Option<HudConfirmView>,
    pub drawer_open: bool,
    pub spotlight_open: bool,
    pub spotlight_shortcut: String,
    pub sound_enabled: bool,
    #[serde(default)]
    pub hud_paused: bool,
    #[serde(default)]
    pub voice_test: Option<HudVoiceTestState>,
    #[serde(default)]
    pub routines: Vec<HudRoutineView>,
    #[serde(default)]
    pub undo_snapshots: Vec<HudUndoSnapshotView>,
    #[serde(default)]
    pub undo_feedback: Option<HudUndoFeedback>,
    #[serde(default)]
    pub audit_entries: Vec<HudAuditEntryView>,
    pub settings: HudSettingsState,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HudUiAction {
    Mute,
    ToggleSound,
    Stop,
    CancelWorkers,
    OpenWorkspace,
    OpenFile { path: String },
    SubmitPrompt { text: String },
    ConfirmDecision { decision: String },
    DrawerChanged { open: bool },
    SpotlightChanged { open: bool },
    HudInteracting { active: bool },
    UpdateSettings(Box<HudSettingsPatch>),
    SaveEndpointProfile {
        name: String,
        url: String,
        #[serde(default = "default_api_mode")]
        api_mode: String,
        model: String,
        #[serde(default)]
        api_key: Option<String>,
    },
    SwitchEndpointProfile {
        name: String,
    },
    DeleteEndpointProfile {
        name: String,
    },
    UpdateWorker {
        #[serde(default)]
        enabled: bool,
        #[serde(default)]
        adapter: String,
        #[serde(default)]
        cmd: String,
        #[serde(default)]
        workdir: String,
        #[serde(default = "default_true")]
        persist_session: bool,
    },
    ResetWorkerSessions {
        #[serde(default)]
        workdir: Option<String>,
    },
    StartVoiceTest,
    CancelVoiceTest,
    RunRoutine {
        id: String,
        #[serde(default)]
        params: BTreeMap<String, String>,
    },
    SaveLastRoutine {
        id: String,
        #[serde(default)]
        name: Option<String>,
    },
    UndoSnapshot {
        #[serde(default)]
        id: Option<String>,
    },
    RefreshPanels,
    ProbeHealth,
    Quit,
}

struct PendingConfirmView {
    action_label: String,
    detail: String,
    deadline: Instant,
}

struct HudHubInner {
    seq: u64,
    next_hist_id: u64,
    state: String,
    label: String,
    detail: String,
    prompt: String,
    reply: String,
    turn_started: Option<Instant>,
    final_elapsed_ms: Option<u64>,
    finished_at: Option<Instant>,
    audio_level: f32,
    last_audio_bump: Option<Instant>,
    kv_metrics: HudKvMetrics,
    steps: VecDeque<HudStep>,
    artifacts: Vec<String>,
    history: VecDeque<HudHistoryItem>,
    worker: Option<WorkerHudStatus>,
    confirm: Option<PendingConfirmView>,
    drawer_open: bool,
    spotlight_open: bool,
    spotlight_shortcut: String,
    sound_enabled: bool,
    hud_paused: bool,
    hud_interacting_requested: bool,
    voice_test: Option<HudVoiceTestState>,
    routines: Vec<HudRoutineView>,
    undo_snapshots: Vec<HudUndoSnapshotView>,
    undo_feedback: Option<HudUndoFeedback>,
    audit_entries: Vec<HudAuditEntryView>,
    settings: HudSettingsState,
}

impl Default for HudHubInner {
    fn default() -> Self {
        Self {
            seq: 1,
            next_hist_id: 1,
            state: "ready".into(),
            label: "KV-Dive".into(),
            detail: String::new(),
            prompt: String::new(),
            reply: String::new(),
            turn_started: None,
            final_elapsed_ms: None,
            finished_at: None,
            audio_level: 0.0,
            last_audio_bump: None,
            kv_metrics: HudKvMetrics::default(),
            steps: VecDeque::new(),
            artifacts: Vec::new(),
            history: VecDeque::new(),
            worker: None,
            confirm: None,
            drawer_open: false,
            spotlight_open: false,
            spotlight_shortcut: "Alt+Space".into(),
            sound_enabled: true,
            hud_paused: false,
            hud_interacting_requested: false,
            voice_test: None,
            routines: Vec::new(),
            undo_snapshots: Vec::new(),
            undo_feedback: None,
            audit_entries: Vec::new(),
            settings: HudSettingsState::default(),
        }
    }
}

/// Callback invoked whenever a UI button/input emits an action (runs inside Tokio runtime).
pub type ConfirmResolver = Arc<dyn Fn(ConfirmDecision) + Send + Sync>;

#[derive(Clone)]
pub struct HudHub {
    inner: Arc<Mutex<HudHubInner>>,
    ver_tx: Arc<watch::Sender<u64>>,
    sse_clients: Arc<AtomicUsize>,
    port: u16,
    token: String,
    shutdown_tx: Arc<watch::Sender<bool>>,
}

struct SseClientGuard {
    sse_clients: Arc<AtomicUsize>,
    inner: Arc<Mutex<HudHubInner>>,
    ver_tx: Arc<watch::Sender<u64>>,
    signal_tx: mpsc::UnboundedSender<HudSignal>,
}

impl SseClientGuard {
    fn enter(
        sse_clients: Arc<AtomicUsize>,
        inner: Arc<Mutex<HudHubInner>>,
        ver_tx: Arc<watch::Sender<u64>>,
        signal_tx: mpsc::UnboundedSender<HudSignal>,
    ) -> Self {
        sse_clients.fetch_add(1, Ordering::SeqCst);
        Self {
            sse_clients,
            inner,
            ver_tx,
            signal_tx,
        }
    }
}

impl Drop for SseClientGuard {
    fn drop(&mut self) {
        let prev = self.sse_clients.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            let should_resume = {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let was_active = g.hud_paused || g.hud_interacting_requested;
                g.hud_interacting_requested = false;
                if g.hud_paused {
                    g.hud_paused = false;
                    g.seq = g.seq.saturating_add(1);
                    let _ = self.ver_tx.send(g.seq);
                }
                was_active
            };
            if should_resume {
                let _ = self.signal_tx.send(HudSignal::HudInteracting(false));
            }
        }
    }
}

fn is_active_turn_state(state: &str) -> bool {
    matches!(
        state,
        "listening" | "preview" | "transcribing" | "thinking" | "acting"
    )
}

/// Extract clean workspace / report file paths mentioned in a reply or worker summary
/// so the HUD can surface clickable macOS-style attachment chips.
pub fn extract_artifact_paths(text: &str, explicit: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |cand: &str| {
        let trimmed = cand
            .trim()
            .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '，' | '。' | '；' | ',' | '.'));
        if trimmed.is_empty() || trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return;
        }
        let low = trimmed.to_ascii_lowercase();
        let valid_ext = [
            ".md", ".html", ".htm", ".pdf", ".docx", ".pptx", ".xlsx", ".csv", ".png", ".jpg",
            ".jpeg", ".svg", ".txt", ".json",
        ]
        .iter()
        .any(|ext| low.ends_with(ext));
        if valid_ext && !out.iter().any(|x| x == trimmed) && out.len() < 5 {
            out.push(trimmed.to_string());
        }
    };

    for p in explicit {
        push_unique(p);
    }

    // Match backticked paths, Windows drive paths, Unix home/abs paths, or relative dir/file.ext
    for raw_tok in text.split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '（' | '）' | '，' | '。' | '：')) {
        if raw_tok.contains('/') || raw_tok.contains('\\') {
            push_unique(raw_tok);
        }
    }
    out
}

fn generate_token() -> String {
    use sha2::{Digest, Sha256};
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    let r1 = h1.finish();
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u128(nanos);
    let r2 = h2.finish();

    let mut hasher = Sha256::new();
    hasher.update(r1.to_le_bytes());
    hasher.update(r2.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(pid.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(b"kv-dive-hud-hub-v1");
    let digest = hasher.finalize();
    digest[..16].iter().map(|b| format!("{:02x}", b)).collect()
}

impl HudHub {
    /// Start the localhost SSE/HTTP server for the cross-platform HUD frontend.
    /// Must be called from a Tokio runtime context (or passes an existing `Handle`).
    pub fn start_with_handle(
        rt: &tokio::runtime::Handle,
        signal_tx: mpsc::UnboundedSender<HudSignal>,
        confirm_resolver: Option<ConfirmResolver>,
    ) -> anyhow::Result<Self> {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        std_listener.set_nonblocking(true)?;
        let port = std_listener.local_addr()?.port();
        let token = generate_token();

        let inner = Arc::new(Mutex::new(HudHubInner::default()));
        let (ver_tx, _ver_rx) = watch::channel(1u64);
        let ver_tx = Arc::new(ver_tx);
        let sse_clients = Arc::new(AtomicUsize::new(0));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let shutdown_tx = Arc::new(shutdown_tx);

        let inner_srv = inner.clone();
        let ver_srv = ver_tx.clone();
        let sse_srv = sse_clients.clone();
        let tok_srv = token.clone();
        let sig_srv = signal_tx;
        let conf_srv = confirm_resolver;

        rt.spawn(async move {
            let Ok(listener) = TcpListener::from_std(std_listener) else {
                return;
            };
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        let Ok((stream, _addr)) = accept_res else {
                            continue;
                        };
                        let inner_c = inner_srv.clone();
                        let ver_c = ver_srv.clone();
                        let sse_c = sse_srv.clone();
                        let tok_c = tok_srv.clone();
                        let sig_c = sig_srv.clone();
                        let conf_c = conf_srv.clone();
                        let shut_c = shutdown_rx.clone();
                        tokio::spawn(async move {
                            let _ = handle_http_conn(stream, inner_c, ver_c, sse_c, tok_c, sig_c, conf_c, shut_c).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            inner,
            ver_tx,
            sse_clients,
            port,
            token,
            shutdown_tx,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Build the authenticated localhost URL for a native WebView shell (`win` or `linux`).
    pub fn url_for_platform(&self, platform: &str) -> String {
        format!(
            "http://127.0.0.1:{}/?token={}&platform={}",
            self.port, self.token, platform
        )
    }

    fn bump(&self, g: &mut HudHubInner) {
        g.seq = g.seq.saturating_add(1);
        let _ = self.ver_tx.send(g.seq);
    }

    pub fn snapshot(&self) -> HudSnapshot {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        snapshot_from_inner(&g)
    }

    pub fn update(&self, ev: &HudEvent) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.state = ev.state.clone();
        g.label = ev.label.clone();
        g.detail = ev.detail.clone();
        if matches!(ev.state.as_str(), "listening" | "preview" | "transcribing") {
            g.finished_at = None;
            g.reply.clear();
            g.artifacts.clear();
            if ev.state == "preview" {
                g.prompt = ev.detail.clone();
            } else if ev.state == "listening" {
                g.prompt.clear();
                g.steps.clear();
                g.turn_started = Some(Instant::now());
                g.final_elapsed_ms = None;
            }
        } else if matches!(ev.state.as_str(), "muted" | "standby" | "takeover") {
            g.turn_started = None;
            g.finished_at = None;
            if ev.state == "muted" {
                g.audio_level = 0.0;
            }
            g.steps.clear();
            g.prompt.clear();
            g.reply.clear();
            g.artifacts.clear();
        }
        self.bump(&mut g);
    }

    pub fn set_audio_level(&self, level: f32) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let clamped = level.clamp(0.0, 1.0);
        let dropping_to_zero = clamped <= 0.01 && g.audio_level > 0.01;
        let throttled = g
            .last_audio_bump
            .is_some_and(|t| t.elapsed() < Duration::from_millis(80));
        if dropping_to_zero || (!throttled && (g.audio_level - clamped).abs() >= 0.03) {
            g.audio_level = if clamped <= 0.01 { 0.0 } else { clamped };
            g.last_audio_bump = Some(Instant::now());
            self.bump(&mut g);
        }
    }

    pub fn set_kv_metrics(&self, metrics: HudKvMetrics) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.kv_metrics != metrics {
            g.kv_metrics = metrics;
            self.bump(&mut g);
        }
    }

    pub fn begin_turn(&self, prompt: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.state = "thinking".into();
        g.label = "思考中".into();
        g.detail.clear();
        g.prompt = prompt.trim().chars().take(300).collect();
        g.reply.clear();
        g.artifacts.clear();
        g.steps.clear();
        g.kv_metrics = HudKvMetrics::default();
        g.audio_level = 0.0;
        g.turn_started = Some(Instant::now());
        g.final_elapsed_ms = None;
        g.finished_at = None;
        self.bump(&mut g);
    }

    pub fn push_activity(&self, ev: &ActivityEvent) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = g.steps.back_mut() {
            prev.done = true;
        }
        match ev.kind {
            ActivityKind::Thinking => {
                g.state = "thinking".into();
                g.label = "思考中".into();
            }
            ActivityKind::Observe => {
                g.state = "thinking".into();
                g.label = "观察界面".into();
            }
            ActivityKind::Action => {
                g.state = "acting".into();
                g.label = "操作中".into();
            }
            ActivityKind::Done => {
                g.state = "ready".into();
                g.label = "已完成".into();
            }
            ActivityKind::Info => {}
        }
        g.steps.push_back(HudStep {
            kind: ev.kind,
            elapsed_ms: ev.elapsed_ms,
            summary: ev.summary.clone(),
            detail: ev.detail.trim().chars().take(240).collect(),
            done: matches!(ev.kind, ActivityKind::Done),
        });
        while g.steps.len() > MAX_STEP_ROWS {
            g.steps.pop_front();
        }
        self.bump(&mut g);
    }

    pub fn finish_turn(
        &self,
        state: &str,
        label: &str,
        reply: &str,
        elapsed_ms: u64,
        explicit_artifacts: &[String],
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for row in &mut g.steps {
            row.done = true;
        }
        let full_reply: String = reply.trim().chars().take(4000).collect();
        let artifacts = extract_artifact_paths(&full_reply, explicit_artifacts);
        let first_line = full_reply
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        g.state = state.into();
        g.label = label.into();
        g.detail = if first_line.is_empty() {
            "等待语音指令…".into()
        } else {
            first_line.chars().take(48).collect()
        };
        g.reply = full_reply.clone();
        g.artifacts = artifacts.clone();
        g.final_elapsed_ms = Some(elapsed_ms);
        g.turn_started = None;
        g.audio_level = 0.0;
        g.finished_at = Some(Instant::now());
        if !g.prompt.is_empty() || !full_reply.is_empty() || !g.steps.is_empty() {
            let id = g.next_hist_id;
            g.next_hist_id = g.next_hist_id.saturating_add(1);
            let item = HudHistoryItem {
                id,
                state: state.into(),
                label: label.into(),
                prompt: g.prompt.clone(),
                reply: full_reply,
                elapsed_ms: Some(elapsed_ms),
                kv_hit_pct: g.kv_metrics.kv_hit_pct,
                steps: g.steps.iter().cloned().collect(),
                artifacts,
            };
            g.history.push_front(item);
            while g.history.len() > MAX_HISTORY_ENTRIES {
                g.history.pop_back();
            }
        }
        self.bump(&mut g);
    }

    pub fn set_worker_status(&self, status: Option<WorkerHudStatus>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.worker != status {
            g.worker = status;
            self.bump(&mut g);
        }
    }

    pub fn set_confirm(&self, action_label: &str, detail: &str, deadline: Instant) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.confirm = Some(PendingConfirmView {
            action_label: action_label.to_string(),
            detail: detail.to_string(),
            deadline,
        });
        self.bump(&mut g);
    }

    pub fn clear_confirm(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.confirm.take().is_some() {
            self.bump(&mut g);
        }
    }

    pub fn set_drawer_open(&self, open: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.drawer_open != open {
            g.drawer_open = open;
            if open {
                g.spotlight_open = false;
            }
            self.bump(&mut g);
        }
    }

    pub fn set_spotlight_open(&self, open: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.spotlight_open != open {
            g.spotlight_open = open;
            if open {
                g.drawer_open = false;
            }
            self.bump(&mut g);
        }
    }

    pub fn toggle_spotlight(&self) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next = !g.spotlight_open;
        g.spotlight_open = next;
        if next {
            g.drawer_open = false;
        }
        self.bump(&mut g);
        next
    }

    pub fn set_spotlight_shortcut(&self, shortcut: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.spotlight_shortcut != shortcut {
            g.spotlight_shortcut = shortcut.to_string();
            self.bump(&mut g);
        }
    }

    pub fn set_sound_enabled(&self, enabled: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.sound_enabled != enabled || g.settings.sound_enabled != enabled {
            g.sound_enabled = enabled;
            g.settings.sound_enabled = enabled;
            self.bump(&mut g);
        }
    }

    pub fn set_hud_paused(&self, paused: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if paused {
            g.hud_interacting_requested = true;
        }
        if g.hud_paused != paused {
            g.hud_paused = paused;
            self.bump(&mut g);
        }
    }

    pub fn active_sse_clients(&self) -> usize {
        self.sse_clients.load(Ordering::Acquire)
    }

    pub fn set_settings(&self, settings: HudSettingsState) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.settings != settings || g.sound_enabled != settings.sound_enabled {
            g.sound_enabled = settings.sound_enabled;
            g.settings = settings;
            self.bump(&mut g);
        }
    }

    pub fn set_voice_test(&self, state: Option<HudVoiceTestState>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.voice_test != state {
            g.voice_test = state;
            self.bump(&mut g);
        }
    }

    pub fn set_routines(&self, routines: Vec<HudRoutineView>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.routines != routines {
            g.routines = routines;
            self.bump(&mut g);
        }
    }

    pub fn set_undo_snapshots(&self, snapshots: Vec<HudUndoSnapshotView>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.undo_snapshots != snapshots {
            g.undo_snapshots = snapshots;
            self.bump(&mut g);
        }
    }

    pub fn set_undo_feedback(&self, feedback: Option<HudUndoFeedback>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.undo_feedback != feedback {
            g.undo_feedback = feedback;
            self.bump(&mut g);
        }
    }

    pub fn set_audit_entries(&self, entries: Vec<HudAuditEntryView>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.audit_entries != entries {
            g.audit_entries = entries;
            self.bump(&mut g);
        }
    }

    pub fn is_drawer_open(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drawer_open
    }

    pub fn history_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .history
            .len()
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

fn snapshot_from_inner(g: &HudHubInner) -> HudSnapshot {
    let turn_active = is_active_turn_state(&g.state);
    let elapsed_ms = if turn_active {
        g.turn_started.map(|t| t.elapsed().as_millis() as u64)
    } else {
        g.final_elapsed_ms
    };
    let collapse_ms = if g.artifacts.is_empty() && g.reply.chars().count() <= 48 {
        COLLAPSE_SHORT_MS
    } else {
        COLLAPSE_RICH_MS
    };
    let recently_finished = g
        .finished_at
        .map(|t| t.elapsed() < Duration::from_millis(collapse_ms))
        .unwrap_or(false);
    let confirm = g.confirm.as_ref().map(|c| {
        let rem = c
            .deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f32()
            .ceil()
            .max(0.0) as u64;
        HudConfirmView {
            action_label: c.action_label.clone(),
            detail: c.detail.clone(),
            remaining_secs: rem,
        }
    });
    HudSnapshot {
        seq: g.seq,
        state: g.state.clone(),
        label: g.label.clone(),
        detail: g.detail.clone(),
        prompt: g.prompt.clone(),
        reply: g.reply.clone(),
        elapsed_ms,
        turn_active,
        recently_finished,
        audio_level: g.audio_level,
        mic_level: g.audio_level,
        kv_hit_pct: g.kv_metrics.kv_hit_pct,
        kv_prompt_tokens: g.kv_metrics.prompt_tokens,
        kv_cached_tokens: g.kv_metrics.cached_tokens,
        step_count: g.steps.len().max(g.kv_metrics.llm_steps),
        steps: g.steps.iter().cloned().collect(),
        artifacts: g.artifacts.clone(),
        history: g.history.iter().cloned().collect(),
        worker: g.worker.clone(),
        confirm,
        drawer_open: g.drawer_open,
        spotlight_open: g.spotlight_open,
        spotlight_shortcut: g.spotlight_shortcut.clone(),
        sound_enabled: g.sound_enabled,
        hud_paused: g.hud_paused,
        voice_test: g.voice_test.clone(),
        routines: g.routines.clone(),
        undo_snapshots: g.undo_snapshots.clone(),
        undo_feedback: g.undo_feedback.clone(),
        audit_entries: g.audit_entries.clone(),
        settings: g.settings.clone(),
    }
}

fn query_param<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let (_, q) = target.split_once('?')?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v);
            }
        }
    }
    None
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status,
        content_type,
        body.len()
    );
    stream.write_all(hdr.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

#[allow(clippy::too_many_arguments)]
async fn handle_http_conn(
    stream: tokio::net::TcpStream,
    inner: Arc<Mutex<HudHubInner>>,
    ver_tx: Arc<watch::Sender<u64>>,
    sse_clients: Arc<AtomicUsize>,
    token: String,
    signal_tx: mpsc::UnboundedSender<HudSignal>,
    confirm_resolver: Option<ConfirmResolver>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).await? == 0 {
        return Ok(());
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");

    let mut content_len: usize = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0).min(65536);
            }
        }
    }

    let path = target.split('?').next().unwrap_or("/");
    let provided_tok = query_param(target, "token").unwrap_or("");
    if provided_tok != token {
        let mut s = reader.into_inner();
        let _ = write_http_response(&mut s, "403 Forbidden", "text/plain", b"forbidden").await;
        return Ok(());
    }

    match (method, path) {
        ("GET", "/") => {
            let mut s = reader.into_inner();
            write_http_response(
                &mut s,
                "200 OK",
                "text/html; charset=utf-8",
                HUD_HTML.as_bytes(),
            )
            .await?;
        }
        ("GET", "/api/state") => {
            let snap = {
                let g = inner.lock().unwrap_or_else(|e| e.into_inner());
                snapshot_from_inner(&g)
            };
            let body = serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec());
            let mut s = reader.into_inner();
            write_http_response(&mut s, "200 OK", "application/json", &body).await?;
        }
        ("POST", "/api/action") => {
            let mut body_buf = vec![0u8; content_len];
            if content_len > 0 {
                reader.read_exact(&mut body_buf).await?;
            }
            if let Ok(act) = serde_json::from_slice::<HudUiAction>(&body_buf) {
                match act {
                    HudUiAction::Mute => {
                        let _ = signal_tx.send(HudSignal::Mute);
                    }
                    HudUiAction::ToggleSound => {
                        let _ = signal_tx.send(HudSignal::ToggleSound);
                    }
                    HudUiAction::Stop => {
                        if let Some(ref res) = confirm_resolver {
                            res(ConfirmDecision::Stopped);
                        }
                        let _ = signal_tx.send(HudSignal::Stop);
                    }
                    HudUiAction::CancelWorkers => {
                        let _ = signal_tx.send(HudSignal::CancelWorkers);
                    }
                    HudUiAction::OpenWorkspace => {
                        let _ = signal_tx.send(HudSignal::OpenWorkspace);
                    }
                    HudUiAction::OpenFile { path } => {
                        let trimmed = path.trim();
                        if !trimmed.is_empty() {
                            let _ = signal_tx.send(HudSignal::OpenFile(trimmed.to_string()));
                        }
                    }
                    HudUiAction::SubmitPrompt { text } => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            {
                                let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                                if g.spotlight_open {
                                    g.spotlight_open = false;
                                    g.seq = g.seq.saturating_add(1);
                                    let _ = ver_tx.send(g.seq);
                                }
                            }
                            let _ = signal_tx.send(HudSignal::SubmitPrompt(trimmed.to_string()));
                        }
                    }
                    HudUiAction::ConfirmDecision { decision } => {
                        let dec = match decision.as_str() {
                            "confirmed" => ConfirmDecision::Confirmed,
                            "stopped" => {
                                let _ = signal_tx.send(HudSignal::Stop);
                                ConfirmDecision::Stopped
                            }
                            _ => ConfirmDecision::Cancelled,
                        };
                        if let Some(ref res) = confirm_resolver {
                            res(dec);
                        }
                    }
                    HudUiAction::DrawerChanged { open } => {
                        let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                        if g.drawer_open != open {
                            g.drawer_open = open;
                            if open {
                                g.spotlight_open = false;
                            }
                            g.seq = g.seq.saturating_add(1);
                            let _ = ver_tx.send(g.seq);
                        }
                    }
                    HudUiAction::SpotlightChanged { open } => {
                        let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                        if g.spotlight_open != open {
                            g.spotlight_open = open;
                            if open {
                                g.drawer_open = false;
                            }
                            g.seq = g.seq.saturating_add(1);
                            let _ = ver_tx.send(g.seq);
                        }
                    }
                    HudUiAction::HudInteracting { active } => {
                        {
                            let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
                            g.hud_interacting_requested = active;
                        }
                        let _ = signal_tx.send(HudSignal::HudInteracting(active));
                    }
                    HudUiAction::UpdateSettings(patch) => {
                        let _ = signal_tx.send(HudSignal::UpdateSettings(patch));
                    }
                    HudUiAction::SaveEndpointProfile {
                        name,
                        url,
                        api_mode,
                        model,
                        api_key,
                    } => {
                        let name = name.trim().to_string();
                        let url = url.trim().trim_end_matches('/').to_string();
                        let model = model.trim().to_string();
                        if !name.is_empty() && !url.is_empty() && !model.is_empty() {
                            let api_key = api_key
                                .map(|k| k.trim().to_string())
                                .filter(|k| !k.is_empty());
                            let _ = signal_tx.send(HudSignal::SaveEndpointProfile {
                                name,
                                url,
                                api_mode: api_mode.trim().to_string(),
                                model,
                                api_key,
                            });
                        }
                    }
                    HudUiAction::SwitchEndpointProfile { name } => {
                        let trimmed = name.trim();
                        if !trimmed.is_empty() {
                            let _ = signal_tx.send(HudSignal::SwitchEndpointProfile {
                                name: trimmed.to_string(),
                            });
                        }
                    }
                    HudUiAction::DeleteEndpointProfile { name } => {
                        let trimmed = name.trim();
                        if !trimmed.is_empty() {
                            let _ = signal_tx.send(HudSignal::DeleteEndpointProfile {
                                name: trimmed.to_string(),
                            });
                        }
                    }
                    HudUiAction::UpdateWorker {
                        enabled,
                        adapter,
                        cmd,
                        workdir,
                        persist_session,
                    } => {
                        let _ = signal_tx.send(HudSignal::UpdateWorker {
                            enabled,
                            adapter: adapter.trim().to_string(),
                            cmd: cmd.trim().to_string(),
                            workdir: workdir.trim().to_string(),
                            persist_session,
                        });
                    }
                    HudUiAction::ResetWorkerSessions { workdir } => {
                        let cleaned = workdir
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let _ = signal_tx.send(HudSignal::ResetWorkerSessions { workdir: cleaned });
                    }
                    HudUiAction::StartVoiceTest => {
                        let _ = signal_tx.send(HudSignal::StartVoiceTest);
                    }
                    HudUiAction::CancelVoiceTest => {
                        let _ = signal_tx.send(HudSignal::CancelVoiceTest);
                    }
                    HudUiAction::RunRoutine { id, params } => {
                        let trimmed = id.trim();
                        if !trimmed.is_empty() {
                            let _ = signal_tx.send(HudSignal::RunRoutine {
                                id: trimmed.to_string(),
                                params,
                            });
                        }
                    }
                    HudUiAction::SaveLastRoutine { id, name } => {
                        let trimmed = id.trim();
                        if !trimmed.is_empty() {
                            let cleaned_name = name
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            let _ = signal_tx.send(HudSignal::SaveLastRoutine {
                                id: trimmed.to_string(),
                                name: cleaned_name,
                            });
                        }
                    }
                    HudUiAction::UndoSnapshot { id } => {
                        let cleaned = id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let _ = signal_tx.send(HudSignal::UndoSnapshot(cleaned));
                    }
                    HudUiAction::RefreshPanels => {
                        let _ = signal_tx.send(HudSignal::RefreshPanels);
                    }
                    HudUiAction::ProbeHealth => {
                        let _ = signal_tx.send(HudSignal::ProbeHealth);
                    }
                    HudUiAction::Quit => {
                        let _ = signal_tx.send(HudSignal::Quit);
                    }
                }
            }
            let mut s = reader.into_inner();
            write_http_response(&mut s, "200 OK", "application/json", b"{\"ok\":true}").await?;
        }
        ("GET", "/api/events") => {
            let _sse_guard = SseClientGuard::enter(
                sse_clients,
                inner.clone(),
                ver_tx.clone(),
                signal_tx.clone(),
            );
            let mut s = reader.into_inner();
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
            s.write_all(hdr.as_bytes()).await?;
            let mut ver_rx = ver_tx.subscribe();
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_payload = String::new();
            let mut idle_ticks: u32 = 0;
            let mut eof_buf = [0u8; 16];

            loop {
                let payload = {
                    let g = inner.lock().unwrap_or_else(|e| e.into_inner());
                    let snap = snapshot_from_inner(&g);
                    serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into())
                };
                if payload != last_payload {
                    let frame = format!("data: {}\n\n", payload);
                    if s.write_all(frame.as_bytes()).await.is_err() || s.flush().await.is_err() {
                        break;
                    }
                    last_payload = payload;
                    idle_ticks = 0;
                } else {
                    idle_ticks = idle_ticks.saturating_add(1);
                    if idle_ticks >= 24 {
                        if s.write_all(b": ping\n\n").await.is_err() || s.flush().await.is_err() {
                            break;
                        }
                        idle_ticks = 0;
                    }
                }

                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    read_res = s.read(&mut eof_buf) => {
                        match read_res {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                    res = ver_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                    }
                    _ = tick.tick() => {}
                }
            }
        }
        _ => {
            let mut s = reader.into_inner();
            write_http_response(&mut s, "404 Not Found", "text/plain", b"not found").await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_artifact_paths_finds_explicit_and_markdown_files_without_urls() {
        let text = "报告已写入 `output/market_2026.md`，参考 https://example.com/demo.html 和 reports\\chart.png。";
        let files = extract_artifact_paths(text, &["D:\\work\\summary.html".into()]);
        assert_eq!(files[0], "D:\\work\\summary.html");
        assert!(files.iter().any(|f| f == "output/market_2026.md"));
        assert!(files.iter().any(|f| f == "reports\\chart.png"));
        assert!(!files.iter().any(|f| f.contains("https://")));
    }

    #[tokio::test]
    async fn hud_hub_serves_html_state_and_dispatches_authenticated_actions() {
        let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
        let hub = HudHub::start_with_handle(&tokio::runtime::Handle::current(), sig_tx, None)
            .expect("start hub");
        hub.begin_turn("帮我调研 AI 基础设施趋势");
        hub.set_audio_level(0.72);
        hub.set_kv_metrics(HudKvMetrics {
            kv_hit_pct: Some(97),
            prompt_tokens: 4000,
            cached_tokens: 3880,
            llm_steps: 2,
        });
        hub.push_activity(&ActivityEvent {
            kind: ActivityKind::Observe,
            elapsed_ms: 350,
            summary: "读取当前界面".into(),
            detail: "检测到浏览器标签页".into(),
        });
        let mid_snap = hub.snapshot();
        assert!((mid_snap.mic_level - 0.72).abs() < 0.01);
        assert_eq!(mid_snap.audio_level, mid_snap.mic_level);
        assert_eq!(mid_snap.kv_hit_pct, Some(97));
        assert_eq!(mid_snap.kv_cached_tokens, 3880);
        assert_eq!(mid_snap.kv_prompt_tokens, 4000);
        assert_eq!(mid_snap.step_count, 2);
        hub.finish_turn(
            "ready",
            "已完成",
            "## 调研结论\n\n已写入 `output/ai_infra.md`。",
            2150,
            &[],
        );

        let client = reqwest::Client::new();
        // Unauthorized request rejected with 403
        let r_unauth = client
            .get(format!("http://127.0.0.1:{}/api/state?token=wrong", hub.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), 403);

        // Authorized HTML & JSON state
        let html = client
            .get(hub.url_for_platform("win"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(html.contains("KV-Dive HUD"));

        let snap: HudSnapshot = client
            .get(format!(
                "http://127.0.0.1:{}/api/state?token={}",
                hub.port(),
                hub.token()
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snap.history.len(), 1);
        assert_eq!(snap.history[0].kv_hit_pct, Some(97));
        assert_eq!(snap.kv_hit_pct, Some(97));
        assert_eq!(snap.settings.dock_corner, "top-right");
        assert_eq!(snap.artifacts, vec!["output/ai_infra.md".to_string()]);

        // Action dispatch (submit_prompt + open_file)
        let r_act = client
            .post(format!(
                "http://127.0.0.1:{}/api/action?token={}",
                hub.port(),
                hub.token()
            ))
            .json(&serde_json::json!({ "type": "submit_prompt", "text": "打开计算器" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_act.status(), 200);
        let sig = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sig, HudSignal::SubmitPrompt("打开计算器".into()));

        // Settings update + health probe actions
        assert_eq!(snap.settings.fast_route_mode, "slim");
        let r_set = client
            .post(format!(
                "http://127.0.0.1:{}/api/action?token={}",
                hub.port(),
                hub.token()
            ))
            .json(&serde_json::json!({
                "type": "update_settings",
                "voice_mode": "ptt",
                "confirm_destructive": false,
                "thinking_mode": "on",
                "thinking_effort": "high",
                "thinking_budget": 2048,
                "fast_route_mode": "direct",
                "dock_corner": "bottom-left"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_set.status(), 200);
        let sig2 = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sig2,
            HudSignal::UpdateSettings(Box::new(HudSettingsPatch {
                voice_mode: Some("ptt".into()),
                confirm_destructive: Some(false),
                thinking_mode: Some("on".into()),
                thinking_effort: Some("high".into()),
                thinking_budget: Some(2048),
                fast_route_mode: Some("direct".into()),
                dock_corner: Some("bottom-left".into()),
                ..Default::default()
            }))
        );

        // Verify HudSettingsState defaults and round-trip serialization with thinking fields
        let def_settings = HudSettingsState::default();
        assert_eq!(def_settings.thinking_mode, "adaptive");
        assert_eq!(def_settings.thinking_effort, "");
        assert_eq!(def_settings.thinking_budget, 256);
        let mut custom_settings = def_settings.clone();
        custom_settings.thinking_mode = "server".into();
        custom_settings.thinking_effort = "xhigh".into();
        custom_settings.thinking_budget = 0;
        let roundtrip: HudSettingsState =
            serde_json::from_value(serde_json::to_value(&custom_settings).unwrap()).unwrap();
        assert_eq!(roundtrip, custom_settings);

        let r_probe = client
            .post(format!(
                "http://127.0.0.1:{}/api/action?token={}",
                hub.port(),
                hub.token()
            ))
            .json(&serde_json::json!({ "type": "probe_health" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_probe.status(), 200);
        let sig3 = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sig3, HudSignal::ProbeHealth);

        // Endpoint profile save / switch / delete actions (strictly generic URLs)
        let action_ep = format!(
            "http://127.0.0.1:{}/api/action?token={}",
            hub.port(),
            hub.token()
        );
        let r_save_ep = client
            .post(&action_ep)
            .json(&serde_json::json!({
                "type": "save_endpoint_profile",
                "name": "Local GPU",
                "url": "http://127.0.0.1:18200/",
                "api_mode": "openai_compatible",
                "model": "qwen4-35b-a3b"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_save_ep.status(), 200);
        let sig_save = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sig_save,
            HudSignal::SaveEndpointProfile {
                name: "Local GPU".into(),
                url: "http://127.0.0.1:18200".into(),
                api_mode: "openai_compatible".into(),
                model: "qwen4-35b-a3b".into(),
                api_key: None,
            }
        );

        let r_sw_ep = client
            .post(&action_ep)
            .json(&serde_json::json!({
                "type": "switch_endpoint_profile",
                "name": "Local GPU"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_sw_ep.status(), 200);
        let sig_sw = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sig_sw,
            HudSignal::SwitchEndpointProfile {
                name: "Local GPU".into()
            }
        );

        let r_del_ep = client
            .post(&action_ep)
            .json(&serde_json::json!({
                "type": "delete_endpoint_profile",
                "name": "Local GPU"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_del_ep.status(), 200);
        let sig_del = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sig_del,
            HudSignal::DeleteEndpointProfile {
                name: "Local GPU".into()
            }
        );

        hub.shutdown();
    }

    #[tokio::test]
    async fn hud_interacting_action_and_last_sse_disconnect_auto_resume() {
        let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
        let hub = HudHub::start_with_handle(&tokio::runtime::Handle::current(), sig_tx, None)
            .expect("start hub");
        let client = reqwest::Client::new();
        let action_url = format!(
            "http://127.0.0.1:{}/api/action?token={}",
            hub.port(),
            hub.token()
        );
        let state_url = format!(
            "http://127.0.0.1:{}/api/state?token={}",
            hub.port(),
            hub.token()
        );

        // Open two raw TCP SSE connections to verify ref-counted last-client disconnect guard
        let open_sse = || async {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", hub.port()))
                .await
                .unwrap();
            let req = format!(
                "GET /api/events?token={} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                hub.token()
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut buf = [0u8; 256];
            let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0);
            stream
        };

        let sse1 = open_sse().await;
        let sse2 = open_sse().await;
        assert_eq!(hub.active_sse_clients(), 2);

        // Dispatch hud_interacting=true and reflect hud_paused in snapshot
        let r_on = client
            .post(&action_url)
            .json(&serde_json::json!({ "type": "hud_interacting", "active": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_on.status(), 200);
        let sig = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sig, HudSignal::HudInteracting(true));
        hub.set_hud_paused(true);

        let snap: HudSnapshot = client
            .get(&state_url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(snap.hud_paused);

        // Dropping the first of two SSE clients must NOT prematurely resume
        drop(sse1);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(hub.active_sse_clients(), 1);
        assert!(hub.snapshot().hud_paused);
        assert!(sig_rx.try_recv().is_err());

        // Dropping the LAST SSE client must automatically emit HudInteracting(false) and clear hud_paused
        drop(sse2);
        let resume_sig = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resume_sig, HudSignal::HudInteracting(false));
        assert!(!hub.snapshot().hud_paused);
        assert_eq!(hub.active_sse_clients(), 0);

        // Explicit hud_interacting=false action also parses cleanly
        let r_off = client
            .post(&action_url)
            .json(&serde_json::json!({ "type": "hud_interacting", "active": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_off.status(), 200);
        let sig_off = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sig_off, HudSignal::HudInteracting(false));

        // Voice self-test actions & state snapshot roundtrip
        let r_vt = client
            .post(&action_url)
            .json(&serde_json::json!({ "type": "start_voice_test" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_vt.status(), 200);
        let sig_vt = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sig_vt, HudSignal::StartVoiceTest);

        hub.set_voice_test(Some(HudVoiceTestState {
            active: false,
            status: "done".into(),
            raw_text: "打开 k v dive".into(),
            repaired_text: "打开 KV-Dive".into(),
            asr_ms: 142,
            backend: "SenseVoice-Small (CPU ONNX)".into(),
            hints: vec!["k v dive → KV-Dive".into()],
            error: String::new(),
        }));
        let snap_vt: HudSnapshot = client
            .get(&state_url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let vt = snap_vt.voice_test.expect("voice_test state");
        assert_eq!(vt.repaired_text, "打开 KV-Dive");
        assert_eq!(vt.asr_ms, 142);

        let r_vtc = client
            .post(&action_url)
            .json(&serde_json::json!({ "type": "cancel_voice_test" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_vtc.status(), 200);
        let sig_vtc = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sig_vtc, HudSignal::CancelVoiceTest);

        // Routines + Undo panels actions & state snapshot roundtrip
        hub.set_routines(vec![HudRoutineView {
            id: "morning-briefing".into(),
            name: "Morning Briefing".into(),
            description: "Compile notes".into(),
            source: "builtin".into(),
            confirm_before_run: false,
            triggers: vec!["morning briefing".into()],
            params: vec![HudRoutineParamView {
                name: "focus_topic".into(),
                description: "Topic".into(),
                default_value: "Q4".into(),
                required: false,
            }],
            step_count: 2,
        }]);
        hub.set_undo_snapshots(vec![HudUndoSnapshotView {
            id: "snap-1-0001".into(),
            created_utc: "2026-12-31T06:00:00Z".into(),
            reason: "hud_routine:morning-briefing".into(),
            file_count: 1,
            total_bytes: 512,
            files: vec!["briefing.md".into()],
        }]);
        hub.set_undo_feedback(Some(HudUndoFeedback {
            ok: true,
            message: "已恢复 1 个文件".into(),
            snapshot_id: "snap-1-0001".into(),
            restored_count: 1,
        }));
        let snap_panels: HudSnapshot = client
            .get(&state_url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snap_panels.routines.len(), 1);
        assert_eq!(snap_panels.routines[0].id, "morning-briefing");
        assert_eq!(snap_panels.undo_snapshots.len(), 1);
        assert_eq!(snap_panels.undo_feedback.unwrap().restored_count, 1);

        let r_run = client
            .post(&action_url)
            .json(&serde_json::json!({
                "type": "run_routine",
                "id": "morning-briefing",
                "params": { "focus_topic": "AI" }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_run.status(), 200);
        let sig_run = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sig_run,
            HudSignal::RunRoutine {
                id: "morning-briefing".into(),
                params: BTreeMap::from([("focus_topic".into(), "AI".into())]),
            }
        );

        let r_undo = client
            .post(&action_url)
            .json(&serde_json::json!({ "type": "undo_snapshot", "id": "snap-1-0001" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_undo.status(), 200);
        let sig_undo = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sig_undo, HudSignal::UndoSnapshot(Some("snap-1-0001".into())));

        let r_ref = client
            .post(&action_url)
            .json(&serde_json::json!({ "type": "refresh_panels" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_ref.status(), 200);
        let sig_ref = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sig_ref, HudSignal::RefreshPanels);

        let r_w = client
            .post(&action_url)
            .json(&serde_json::json!({
                "type": "update_worker",
                "enabled": true,
                "adapter": "antigravity",
                "cmd": "agy",
                "workdir": "~/KV-Dive-Workspace",
                "persist_session": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_w.status(), 200);
        let sig_w = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sig_w,
            HudSignal::UpdateWorker {
                enabled: true,
                adapter: "antigravity".into(),
                cmd: "agy".into(),
                workdir: "~/KV-Dive-Workspace".into(),
                persist_session: true,
            }
        );

        let r_rs = client
            .post(&action_url)
            .json(&serde_json::json!({
                "type": "reset_worker_sessions",
                "workdir": "/tmp/ws"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_rs.status(), 200);
        let sig_rs = tokio::time::timeout(Duration::from_secs(2), sig_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sig_rs,
            HudSignal::ResetWorkerSessions {
                workdir: Some("/tmp/ws".into()),
            }
        );

        hub.shutdown();
    }
}
