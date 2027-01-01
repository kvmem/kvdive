//! Pluggable slow-brain CLI agent delegation with process-group full-duplex cancellation,
//! workspace artifact diffing, and automatic browser preview for generated HTML/reports.

use crate::planner::worker_adapter::{
    adapter_for_kind, is_stale_session_error, resolve_adapter, resolve_adapter_kind,
    TempMcpConfigGuard, WorkerEvent,
};
use crate::runtime::memory::{EntityKind, EntityStatus, SessionMemory};
use crate::types::{WorkerAdapterKind, WorkerConfig};
use kv_client::KvMemClient;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;

const MAX_PERSISTED_WORKER_SESSIONS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerOutcome {
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub timed_out: bool,
    #[serde(default)]
    pub stalled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_reason: Option<String>,
    pub elapsed_ms: u64,
    pub workdir: String,
    pub summary: String,
    pub created_files: Vec<String>,
    pub opened_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub resumed_session: bool,
    #[serde(default)]
    pub stale_session_reset: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedWorkerSession {
    pub scope_key: String,
    pub session_id: String,
    pub adapter: String,
    pub cmd: String,
    pub workdir: String,
    pub updated_at_epoch_sec: u64,
    pub turns: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PersistedWorkerSessionFile {
    version: u32,
    #[serde(default)]
    sessions: HashMap<String, PersistedWorkerSession>,
}

/// Canonical per-user persistent worker session store path, co-located with `settings.json`
/// (automatically isolated when `KVDIVE_SETTINGS` or `KVDIVE_WORKER_SESSIONS_FILE` is set).
pub fn default_worker_sessions_path() -> PathBuf {
    if let Some(explicit) =
        std::env::var_os("KVDIVE_WORKER_SESSIONS_FILE").filter(|v| !v.is_empty())
    {
        return PathBuf::from(explicit);
    }
    let settings = crate::prefs::default_user_settings_path();
    match settings.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("worker-sessions.json"),
        _ => PathBuf::from("worker-sessions.json"),
    }
}

fn normalized_cmd_stem(cmd: &str) -> String {
    let trimmed = cmd.trim();
    let basename = Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    basename
        .strip_suffix(".exe")
        .or_else(|| basename.strip_suffix(".cmd"))
        .or_else(|| basename.strip_suffix(".bat"))
        .or_else(|| basename.strip_suffix(".sh"))
        .unwrap_or(&basename)
        .to_string()
}

fn canonical_workdir_key(workdir: &Path) -> String {
    std::fs::canonicalize(workdir)
        .unwrap_or_else(|_| workdir.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/")
}

/// Scope key partitioning persisted slow-brain sessions by `(adapter, cmd, canonical_workdir)`
/// so session IDs never collide across different CLIs or different working directories.
pub fn worker_session_scope_key(cfg: &WorkerConfig, workdir: &Path) -> String {
    let adapter = resolve_adapter_kind(cfg);
    format!(
        "{}::{}::{}",
        adapter.as_str(),
        normalized_cmd_stem(&cfg.cmd),
        canonical_workdir_key(workdir)
    )
}

fn now_epoch_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug)]
struct WorkerSessionStore {
    path: Option<PathBuf>,
    sessions: HashMap<String, PersistedWorkerSession>,
}

impl WorkerSessionStore {
    fn open(path: Option<PathBuf>) -> Self {
        let mut sessions = HashMap::new();
        if let Some(ref p) = path {
            if let Ok(raw) = std::fs::read_to_string(p) {
                let clean = raw.trim_start_matches('\u{feff}');
                if let Ok(parsed) = serde_json::from_str::<PersistedWorkerSessionFile>(clean) {
                    sessions = parsed.sessions;
                }
            }
        }
        Self { path, sessions }
    }

    fn get(&self, scope_key: &str) -> Option<PersistedWorkerSession> {
        self.sessions.get(scope_key).cloned()
    }

    fn upsert(
        &mut self,
        scope_key: String,
        session_id: String,
        cfg: &WorkerConfig,
        workdir: &Path,
        summary: &str,
    ) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        let prev_turns = self
            .sessions
            .get(&scope_key)
            .filter(|e| e.session_id == sid)
            .map(|e| e.turns)
            .unwrap_or(0);
        let entry = PersistedWorkerSession {
            scope_key: scope_key.clone(),
            session_id: sid.to_string(),
            adapter: resolve_adapter_kind(cfg).as_str().to_string(),
            cmd: normalized_cmd_stem(&cfg.cmd),
            workdir: canonical_workdir_key(workdir),
            updated_at_epoch_sec: now_epoch_sec(),
            turns: prev_turns.saturating_add(1),
            last_summary: clip_str(summary.trim(), 160),
        };
        self.sessions.insert(scope_key, entry);
        self.prune_lru();
        self.flush();
    }

    fn remove(&mut self, scope_key: &str) -> bool {
        let removed = self.sessions.remove(scope_key).is_some();
        if removed {
            self.flush();
        }
        removed
    }

    fn reset(&mut self, workdir_filter: Option<&str>) -> usize {
        let before = self.sessions.len();
        match workdir_filter.map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all")) {
            Some(dir_raw) => {
                let target = canonical_workdir_key(&expand_path(dir_raw));
                self.sessions.retain(|_, v| v.workdir != target);
            }
            None => self.sessions.clear(),
        }
        let removed = before.saturating_sub(self.sessions.len());
        if removed > 0 {
            self.flush();
        }
        removed
    }

    fn list(&self) -> Vec<PersistedWorkerSession> {
        let mut out: Vec<PersistedWorkerSession> = self.sessions.values().cloned().collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.updated_at_epoch_sec));
        out
    }

    fn prune_lru(&mut self) {
        if self.sessions.len() <= MAX_PERSISTED_WORKER_SESSIONS {
            return;
        }
        let mut keys: Vec<(String, u64)> = self
            .sessions
            .iter()
            .map(|(k, v)| (k.clone(), v.updated_at_epoch_sec))
            .collect();
        keys.sort_by_key(|(_, ts)| *ts);
        let drop_n = self.sessions.len() - MAX_PERSISTED_WORKER_SESSIONS;
        for (k, _) in keys.into_iter().take(drop_n) {
            self.sessions.remove(&k);
        }
    }

    fn flush(&self) {
        let Some(ref path) = self.path else {
            return;
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let payload = PersistedWorkerSessionFile {
            version: 1,
            sessions: self.sessions.clone(),
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&payload) else {
            return;
        };
        static TMP_NONCE: AtomicU64 = AtomicU64::new(1);
        let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), nonce));
        #[cfg(unix)]
        let write_ok = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)
                .and_then(|mut f| f.write_all(&bytes))
                .is_ok()
        };
        #[cfg(not(unix))]
        let write_ok = std::fs::write(&tmp, &bytes).is_ok();
        if write_ok {
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::remove_file(path);
                let _ = std::fs::rename(&tmp, path);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// RAII lease preventing two concurrent KV-Dive worker invocations from adopting the
/// exact same persisted session scope simultaneously (avoids external `session.lock` fights).
struct SessionScopeLease {
    in_flight: Arc<std::sync::Mutex<HashSet<String>>>,
    scope_key: Option<String>,
}

impl SessionScopeLease {
    fn try_acquire(in_flight: &Arc<std::sync::Mutex<HashSet<String>>>, scope_key: &str) -> Self {
        let acquired = in_flight
            .lock()
            .map(|mut set| set.insert(scope_key.to_string()))
            .unwrap_or(false);
        Self {
            in_flight: Arc::clone(in_flight),
            scope_key: acquired.then(|| scope_key.to_string()),
        }
    }

    fn owns_scope(&self) -> bool {
        self.scope_key.is_some()
    }
}

impl Drop for SessionScopeLease {
    fn drop(&mut self) {
        if let Some(ref k) = self.scope_key {
            if let Ok(mut set) = self.in_flight.lock() {
                set.remove(k);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundJobInfo {
    pub job_id: String,
    pub task_preview: String,
    pub workdir: String,
    pub status: String,
    pub elapsed_ms: u64,
    pub created_files: Vec<String>,
    pub opened_file: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub live_stage: String,
    #[serde(default)]
    pub recent_steps: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub resumed_session: bool,
}

/// Runtime watchdog thresholds for early-stopping stuck, looping, or silent workers.
#[derive(Debug, Clone, Copy)]
pub struct WorkerStallPolicy {
    pub silence_sec: u64,
    pub max_consecutive_tool_errors: u32,
    pub loop_repeat_threshold: usize,
    pub no_progress_sec: u64,
    pub no_progress_min_steps: u64,
}

impl Default for WorkerStallPolicy {
    fn default() -> Self {
        Self {
            silence_sec: 120,
            max_consecutive_tool_errors: 5,
            loop_repeat_threshold: 4,
            no_progress_sec: 240,
            no_progress_min_steps: 12,
        }
    }
}

impl WorkerStallPolicy {
    pub fn from_env() -> Self {
        let mut p = Self::default();
        if let Ok(v) = std::env::var("DIVE_WORKER_SILENCE_SEC") {
            if let Ok(n) = v.trim().parse::<u64>() {
                p.silence_sec = n;
            }
        }
        if let Ok(v) = std::env::var("DIVE_WORKER_MAX_TOOL_ERRORS") {
            if let Ok(n) = v.trim().parse::<u32>() {
                p.max_consecutive_tool_errors = n;
            }
        }
        if let Ok(v) = std::env::var("DIVE_WORKER_LOOP_REPEAT") {
            if let Ok(n) = v.trim().parse::<usize>() {
                p.loop_repeat_threshold = n;
            }
        }
        if let Ok(v) = std::env::var("DIVE_WORKER_NO_PROGRESS_SEC") {
            if let Ok(n) = v.trim().parse::<u64>() {
                p.no_progress_sec = n;
            }
        }
        p
    }
}

#[derive(Debug, Clone)]
pub struct WorkerWatchdogSnapshot {
    pub silence_sec: u64,
    pub step_count: u64,
    pub tool_error_streak: u32,
    pub loop_tool: Option<String>,
    pub desktop_actions: u64,
    pub productive_actions: u64,
}

#[derive(Debug)]
struct WorkerWatchdogState {
    last_activity_at: Instant,
    step_count: u64,
    tool_error_streak: u32,
    /// `(full_args_fingerprint, human_display_label)` so distinct multi-line commands
    /// sharing a boilerplate prefix (e.g. `cd ... && python3 << 'EOF'\nimport ...`) never
    /// collide as false-positive loops while truly identical retries are still caught.
    recent_tool_sigs: VecDeque<(String, String)>,
    desktop_actions: u64,
    productive_actions: u64,
}

impl Default for WorkerWatchdogState {
    fn default() -> Self {
        Self {
            last_activity_at: Instant::now(),
            step_count: 0,
            tool_error_streak: 0,
            recent_tool_sigs: VecDeque::new(),
            desktop_actions: 0,
            productive_actions: 0,
        }
    }
}

/// Evaluate whether a running worker should be early-stopped for a stall, error storm,
/// or repetitive loop. Pure helper for deterministic testing.
pub fn evaluate_worker_stall(
    policy: WorkerStallPolicy,
    elapsed_sec: u64,
    snap: &WorkerWatchdogSnapshot,
    workspace_changed: bool,
) -> Option<String> {
    if policy.silence_sec > 0 && snap.silence_sec >= policy.silence_sec {
        return Some(format!(
            "后台连续 {}s 无输出或工具活动，疑似卡死，已提前止损",
            snap.silence_sec
        ));
    }
    if policy.max_consecutive_tool_errors > 0
        && snap.tool_error_streak >= policy.max_consecutive_tool_errors
    {
        return Some(format!(
            "连续 {} 次工具调用失败，已提前止损",
            snap.tool_error_streak
        ));
    }
    if policy.loop_repeat_threshold > 0 {
        if let Some(ref sig) = snap.loop_tool {
            return Some(format!(
                "检测到重复工具调用死循环（{}），已提前止损",
                clip_str(sig, 48)
            ));
        }
    }
    if policy.no_progress_sec > 0
        && elapsed_sec >= policy.no_progress_sec
        && snap.step_count >= policy.no_progress_min_steps
        && snap.desktop_actions == 0
        && snap.productive_actions == 0
        && !workspace_changed
    {
        return Some(format!(
            "已执行 {} 步且超过 {}s 仍无文件或桌面进展，已提前止损",
            snap.step_count, elapsed_sec
        ));
    }
    None
}

/// Thread-safe live execution progress updated in real time as the external worker
/// streams NDJSON events, stdout lines, or MCP desktop bridge calls.
#[derive(Debug, Default)]
pub struct WorkerLiveProgress {
    stage: std::sync::Mutex<String>,
    steps: std::sync::Mutex<VecDeque<String>>,
    watchdog: std::sync::Mutex<WorkerWatchdogState>,
}

impl WorkerLiveProgress {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_stage(&self, stage: String) {
        if stage.trim().is_empty() {
            return;
        }
        if let Ok(mut g) = self.stage.lock() {
            *g = stage;
        }
    }

    pub fn push_step(&self, step: String) {
        if step.trim().is_empty() {
            return;
        }
        if let Ok(mut g) = self.steps.lock() {
            if g.len() >= 8 {
                g.pop_front();
            }
            g.push_back(step);
        }
    }

    pub fn touch_activity(&self) {
        if let Ok(mut w) = self.watchdog.lock() {
            w.last_activity_at = Instant::now();
        }
    }

    pub fn note_step(&self, step: u64) {
        if let Ok(mut w) = self.watchdog.lock() {
            w.last_activity_at = Instant::now();
            w.step_count = w.step_count.max(step);
        }
    }

    pub fn note_tool_call(&self, fingerprint: String, display_label: String) {
        if let Ok(mut w) = self.watchdog.lock() {
            w.last_activity_at = Instant::now();
            if w.recent_tool_sigs.len() >= 6 {
                w.recent_tool_sigs.pop_front();
            }
            w.recent_tool_sigs.push_back((fingerprint, display_label));
        }
    }

    pub fn note_productive_action(&self) {
        if let Ok(mut w) = self.watchdog.lock() {
            w.last_activity_at = Instant::now();
            w.productive_actions = w.productive_actions.saturating_add(1);
        }
    }

    pub fn note_tool_result(&self, ok: bool) {
        if let Ok(mut w) = self.watchdog.lock() {
            w.last_activity_at = Instant::now();
            if ok {
                w.tool_error_streak = 0;
            } else {
                w.tool_error_streak = w.tool_error_streak.saturating_add(1);
            }
        }
    }

    /// Record a live desktop observation/actuation dispatched via the in-process MCP bridge.
    pub fn note_desktop_action(&self, label: &str, ok: bool, _mutating: bool) {
        let step_line = if ok {
            format!("桌面 · {}", clip_str(label, 68))
        } else {
            format!("桌面异常 · {}", clip_str(label, 64))
        };
        self.set_stage(step_line.clone());
        self.push_step(step_line);
        if let Ok(mut w) = self.watchdog.lock() {
            w.last_activity_at = Instant::now();
            if ok {
                w.tool_error_streak = 0;
                // Count any successful live MCP desktop interaction (observation or actuation)
                // so a desktop-connected worker iterating on external/unsaved files is not
                // misclassified as a blind disconnected spinner.
                w.desktop_actions = w.desktop_actions.saturating_add(1);
            }
        }
    }

    pub fn watchdog_snapshot(&self, loop_threshold: usize) -> WorkerWatchdogSnapshot {
        let w = self.watchdog.lock().unwrap_or_else(|e| e.into_inner());
        let mut loop_tool = None;
        if loop_threshold > 0 && w.recent_tool_sigs.len() >= loop_threshold {
            let mut counts: HashMap<&str, usize> = HashMap::new();
            for (fp, label) in &w.recent_tool_sigs {
                let c = counts.entry(fp.as_str()).or_insert(0);
                *c += 1;
                if *c >= loop_threshold {
                    loop_tool = Some(label.clone());
                    break;
                }
            }
        }
        WorkerWatchdogSnapshot {
            silence_sec: w.last_activity_at.elapsed().as_secs(),
            step_count: w.step_count,
            tool_error_streak: w.tool_error_streak,
            loop_tool,
            desktop_actions: w.desktop_actions,
            productive_actions: w.productive_actions,
        }
    }

    pub fn snapshot(&self) -> (String, Vec<String>) {
        let stage = self.stage.lock().map(|g| g.clone()).unwrap_or_default();
        let steps = self
            .steps
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default();
        (stage, steps)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerCompletionEvent {
    pub job_id: String,
    pub task_preview: String,
    pub outcome: WorkerOutcome,
}

pub type WorkerCompletionSink = Arc<dyn Fn(WorkerCompletionEvent) + Send + Sync>;

struct RunningJob {
    job_id: String,
    task_preview: String,
    workdir: String,
    started_at: Instant,
    queued: Arc<AtomicBool>,
    cancel: CancellationToken,
    progress: Arc<WorkerLiveProgress>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

struct CompletedJobEntry {
    info: BackgroundJobInfo,
    finished_at: Instant,
}

/// Manages non-blocking background slow-brain worker jobs so KV-Dive's fast
/// voice/GUI brain returns in ~1s while heavy office/coding pipelines run asynchronously.
///
/// Serializes slow-brain executions through `exec_gate` (default concurrency = 1,
/// configurable via `DIVE_WORKER_CONCURRENCY`) so multiple background workers never
/// contend for a single local GPU or thrash KVMem prefix caches.
pub struct BackgroundWorkerManager {
    next_id: AtomicU64,
    exec_gate: Arc<Semaphore>,
    running: Mutex<HashMap<String, RunningJob>>,
    recent: Mutex<VecDeque<CompletedJobEntry>>,
    completion_sink: Mutex<Option<WorkerCompletionSink>>,
    proxy_base_url: Mutex<Option<String>>,
    mcp_bridge: Mutex<Option<(String, String)>>,
    foreground_gate: std::sync::Mutex<Option<Arc<crate::planner::worker_proxy::ForegroundGate>>>,
    session_store: Arc<std::sync::Mutex<WorkerSessionStore>>,
    in_flight_sessions: Arc<std::sync::Mutex<HashSet<String>>>,
    session_memory: std::sync::Mutex<Option<Arc<Mutex<SessionMemory>>>>,
}

impl Default for BackgroundWorkerManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundWorkerManager {
    pub fn new() -> Self {
        let concurrency = std::env::var("DIVE_WORKER_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 4);
        Self::with_session_store_path(concurrency, Some(default_worker_sessions_path()))
    }

    pub fn with_concurrency(max_concurrent: usize) -> Self {
        Self::with_session_store_path(max_concurrent, None)
    }

    pub fn with_session_store_path(max_concurrent: usize, path: Option<PathBuf>) -> Self {
        Self {
            next_id: AtomicU64::new(1),
            exec_gate: Arc::new(Semaphore::new(max_concurrent.clamp(1, 4))),
            running: Mutex::new(HashMap::new()),
            recent: Mutex::new(VecDeque::new()),
            completion_sink: Mutex::new(None),
            proxy_base_url: Mutex::new(None),
            mcp_bridge: Mutex::new(None),
            foreground_gate: std::sync::Mutex::new(None),
            session_store: Arc::new(std::sync::Mutex::new(WorkerSessionStore::open(path))),
            in_flight_sessions: Arc::new(std::sync::Mutex::new(HashSet::new())),
            session_memory: std::sync::Mutex::new(None),
        }
    }

    pub fn set_session_memory(&self, memory: Arc<Mutex<SessionMemory>>) {
        if let Ok(mut g) = self.session_memory.lock() {
            *g = Some(memory);
        }
    }

    pub fn list_persisted_sessions(&self) -> Vec<PersistedWorkerSession> {
        self.session_store
            .lock()
            .map(|s| s.list())
            .unwrap_or_default()
    }

    pub fn reset_persisted_sessions(&self, workdir_filter: Option<&str>) -> usize {
        self.session_store
            .lock()
            .map(|mut s| s.reset(workdir_filter))
            .unwrap_or(0)
    }

    fn lookup_persisted_session_id(&self, scope_key: &str) -> Option<String> {
        self.session_store
            .lock()
            .ok()
            .and_then(|s| s.get(scope_key))
            .map(|e| e.session_id)
    }

    fn save_persisted_session(
        &self,
        scope_key: String,
        session_id: String,
        cfg: &WorkerConfig,
        workdir: &Path,
        summary: &str,
    ) {
        if let Ok(mut s) = self.session_store.lock() {
            s.upsert(scope_key, session_id, cfg, workdir, summary);
        }
    }

    fn invalidate_persisted_session(&self, scope_key: &str) {
        if let Ok(mut s) = self.session_store.lock() {
            s.remove(scope_key);
        }
    }

    async fn enrich_task_with_handoff(&self, task: &str, resumed_session: bool) -> String {
        if task.contains("[KV-Dive live desktop context") {
            return task.to_string();
        }
        let mem_arc = self.session_memory.lock().ok().and_then(|g| g.clone());
        let Some(mem_arc) = mem_arc else {
            return task.to_string();
        };
        let handoff = mem_arc
            .lock()
            .await
            .render_for_worker_handoff(resumed_session);
        match handoff {
            Some(ctx) => format!("{}\n\n[User task]\n{}", ctx, task),
            None => task.to_string(),
        }
    }

    async fn record_sync_outcome_in_memory(&self, task: &str, outcome: &WorkerOutcome) {
        let mem_arc = self.session_memory.lock().ok().and_then(|g| g.clone());
        let Some(mem_arc) = mem_arc else {
            return;
        };
        let mut mem = mem_arc.lock().await;
        let turn_id = mem.next_turn_id();
        for p in &outcome.created_files {
            mem.observe_path(
                p,
                EntityKind::WorkerOutput,
                None,
                EntityStatus::Produced,
                turn_id,
            );
        }
        if let Some(ref opened) = outcome.opened_file {
            mem.observe_path(
                opened,
                EntityKind::WorkerOutput,
                None,
                EntityStatus::Open,
                turn_id,
            );
        }
        let preview: String = task
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(80)
            .collect();
        let status = if outcome.cancelled {
            "cancelled"
        } else if outcome.stalled {
            "stalled"
        } else if outcome.timed_out {
            "timed_out"
        } else if outcome.ok {
            "completed"
        } else {
            "failed"
        };
        let note = format!(
            "worker sync {} ({:.1}s{}): {}",
            status,
            outcome.elapsed_ms as f64 / 1000.0,
            if outcome.resumed_session {
                ", resumed"
            } else {
                ""
            },
            clip_str(
                outcome
                    .stall_reason
                    .as_deref()
                    .unwrap_or(outcome.summary.trim()),
                160
            )
        );
        mem.record_episode(
            turn_id,
            &preview,
            "worker",
            None,
            None,
            vec![note],
            &outcome.summary,
        );
    }

    pub fn set_foreground_gate(&self, gate: Arc<crate::planner::worker_proxy::ForegroundGate>) {
        if let Ok(mut g) = self.foreground_gate.lock() {
            *g = Some(gate);
        }
    }

    /// Temporarily suspend the calling foreground turn's `ForegroundGate` slot while
    /// synchronously awaiting a delegated slow-brain worker so the worker's proxied
    /// LLM calls and MCP desktop writes do not self-deadlock for 20s per step.
    pub fn suspend_foreground(
        &self,
    ) -> Option<crate::planner::worker_proxy::ForegroundSuspendGuard> {
        let gate = self.foreground_gate.lock().ok()?.as_ref()?.clone();
        Some(gate.suspend_foreground())
    }

    pub async fn set_proxy_base_url(&self, url: Option<String>) {
        *self.proxy_base_url.lock().await = url;
    }

    pub async fn set_mcp_bridge(&self, bridge: Option<(String, String)>) {
        *self.mcp_bridge.lock().await = bridge;
    }

    /// Forward a desktop tool event from the in-process MCP worker bridge into the
    /// currently executing (non-queued) background job's live HUD progress & watchdog.
    pub fn note_active_desktop_tool(&self, label: &str, ok: bool, mutating: bool) {
        if let Ok(map) = self.running.try_lock() {
            if let Some(job) = map
                .values()
                .find(|j| !j.queued.load(Ordering::Acquire))
                .or_else(|| map.values().next())
            {
                job.progress.note_desktop_action(label, ok, mutating);
            }
        }
    }

    pub async fn proxy_base_url(&self) -> Option<String> {
        self.proxy_base_url.lock().await.clone()
    }

    pub async fn mcp_bridge(&self) -> Option<(String, String)> {
        self.mcp_bridge.lock().await.clone()
    }

    pub async fn set_completion_sink(&self, sink: WorkerCompletionSink) {
        *self.completion_sink.lock().await = Some(sink);
    }

    pub async fn running_count(&self) -> usize {
        self.running.lock().await.len()
    }

    pub async fn spawn_job(
        self: &Arc<Self>,
        cfg: WorkerConfig,
        task: String,
        workdir_override: Option<String>,
        open_output: bool,
        kv: KvMemClient,
    ) -> Result<BackgroundJobInfo, String> {
        self.spawn_job_with_options(cfg, task, workdir_override, open_output, false, kv)
            .await
    }

    pub async fn spawn_job_with_options(
        self: &Arc<Self>,
        cfg: WorkerConfig,
        task: String,
        workdir_override: Option<String>,
        open_output: bool,
        new_session: bool,
        kv: KvMemClient,
    ) -> Result<BackgroundJobInfo, String> {
        let (_program, validated_workdir) =
            validate_worker_launch(&cfg, workdir_override.as_deref())?;
        let resolved_dir = validated_workdir.to_string_lossy().into_owned();
        let scope_key = worker_session_scope_key(&cfg, &validated_workdir);
        let persist_enabled = cfg.persist_session_enabled();
        let proxy_url_bg = self.proxy_base_url.lock().await.clone();
        let mcp_bridge_bg = self.mcp_bridge.lock().await.clone();

        // When a concurrency slot is immediately free, spawn the OS child synchronously BEFORE
        // returning `Ok(BackgroundJobInfo)` so launch errors (e.g. EACCES/ENOENT/bad workdir)
        // surface immediately to the caller instead of being swallowed behind an async "running" reply.
        let immediate_launch = if let Ok(permit) = Arc::clone(&self.exec_gate).try_acquire_owned() {
            let lease = SessionScopeLease::try_acquire(&self.in_flight_sessions, &scope_key);
            let resume_sid = if persist_enabled && !new_session && lease.owns_scope() {
                self.lookup_persisted_session_id(&scope_key)
            } else {
                None
            };
            let enriched_task = self
                .enrich_task_with_handoff(&task, resume_sid.is_some())
                .await;
            let spawned = spawn_worker_child(
                &cfg,
                &enriched_task,
                &validated_workdir,
                proxy_url_bg.as_deref(),
                mcp_bridge_bg.as_ref().map(|(u, t)| (u.as_str(), t.as_str())),
                resume_sid.as_deref(),
            )?;
            Some((permit, lease, resume_sid, enriched_task, spawned))
        } else {
            None
        };
        let will_queue = immediate_launch.is_none();
        let initial_resumed = immediate_launch
            .as_ref()
            .is_some_and(|(_, _, sid, _, _)| sid.is_some());
        let initial_sid = immediate_launch
            .as_ref()
            .and_then(|(_, _, sid, _, _)| sid.clone());

        let id_num = self.next_id.fetch_add(1, Ordering::Relaxed);
        let job_id = format!("bg-{}", id_num);
        let preview: String = task
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(64)
            .collect();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let queued = Arc::new(AtomicBool::new(will_queue));
        let queued_run = Arc::clone(&queued);
        let progress = Arc::new(WorkerLiveProgress::new());
        if will_queue {
            progress.set_stage("排队等待前一个后台任务完成（单卡串行防抢占）…".into());
        } else if initial_resumed {
            progress.set_stage("已续接上次后台大脑会话，正在执行…".into());
        } else {
            progress.set_stage("已启动，正在初始化…".into());
        }
        let progress_run = Arc::clone(&progress);
        let mgr = Arc::clone(self);
        let gate_bg = Arc::clone(&self.exec_gate);
        let fg_gate_bg = self
            .foreground_gate
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let job_id_bg = job_id.clone();
        let preview_bg = preview.clone();
        let dir_bg = resolved_dir.clone();
        let validated_workdir_bg = validated_workdir.clone();
        let scope_key_bg = scope_key.clone();

        {
            let mut map = self.running.lock().await;
            map.insert(
                job_id.clone(),
                RunningJob {
                    job_id: job_id.clone(),
                    task_preview: preview.clone(),
                    workdir: resolved_dir.clone(),
                    started_at: Instant::now(),
                    queued: Arc::clone(&queued),
                    cancel,
                    progress,
                    handle: None,
                },
            );
        }

        let handle = tokio::spawn(async move {
            let outcome = if let Some((_permit, _lease, resume_sid, enriched_task, pre_spawned)) =
                immediate_launch
            {
                queued_run.store(false, Ordering::Relaxed);
                let (mut out, startup_steps, stderr_lines) = run_worker_from_spawned_with_meta(
                    &cfg,
                    &enriched_task,
                    pre_spawned,
                    open_output,
                    &kv,
                    cancel_run.clone(),
                    None,
                    Some(progress_run.clone()),
                    Some(job_id_bg.as_str()),
                    fg_gate_bg.clone(),
                    resume_sid.is_some(),
                )
                .await;
                if should_retry_stale_session(
                    resume_sid.as_deref(),
                    &out,
                    startup_steps,
                    &stderr_lines,
                ) {
                    tracing::warn!(
                        "background worker {} stale session {:?} in {}; resetting and retrying fresh",
                        job_id_bg,
                        resume_sid,
                        validated_workdir_bg.display()
                    );
                    mgr.invalidate_persisted_session(&scope_key_bg);
                    progress_run.set_stage("旧会话已失效，正在自动新开后台大脑会话…".into());
                    let fresh_task = mgr.enrich_task_with_handoff(&task, false).await;
                    out = run_worker_detailed(
                        &cfg,
                        &fresh_task,
                        workdir_override.as_deref(),
                        open_output,
                        &kv,
                        cancel_run,
                        None,
                        Some(progress_run.clone()),
                        Some(job_id_bg.as_str()),
                        proxy_url_bg.as_deref(),
                        mcp_bridge_bg.as_ref().map(|(u, t)| (u.as_str(), t.as_str())),
                        fg_gate_bg.clone(),
                        None,
                    )
                    .await;
                    out.stale_session_reset = true;
                }
                if persist_enabled && out.ok && _lease.owns_scope() {
                    if let Some(ref sid) = out.session_id {
                        mgr.save_persisted_session(
                            scope_key_bg.clone(),
                            sid.clone(),
                            &cfg,
                            &validated_workdir_bg,
                            &out.summary,
                        );
                    }
                }
                out
            } else {
                queued_run.store(true, Ordering::Relaxed);
                progress_run
                    .set_stage("排队等待前一个后台任务完成（单卡串行防抢占）…".into());
                let permit_opt = tokio::select! {
                    _ = cancel_run.cancelled() => None,
                    acquired = Arc::clone(&gate_bg).acquire_owned() => {
                        match acquired {
                            Ok(p) => {
                                queued_run.store(false, Ordering::Relaxed);
                                progress_run.set_stage("排队结束，开始执行…".into());
                                Some(p)
                            }
                            Err(_) => None,
                        }
                    }
                };
                if let Some(_permit) = permit_opt {
                    let lease = SessionScopeLease::try_acquire(&mgr.in_flight_sessions, &scope_key_bg);
                    let resume_sid = if persist_enabled && !new_session && lease.owns_scope() {
                        mgr.lookup_persisted_session_id(&scope_key_bg)
                    } else {
                        None
                    };
                    let enriched_task = mgr
                        .enrich_task_with_handoff(&task, resume_sid.is_some())
                        .await;
                    let (mut out, startup_steps, stderr_lines) = run_worker_detailed_with_meta(
                        &cfg,
                        &enriched_task,
                        workdir_override.as_deref(),
                        open_output,
                        &kv,
                        cancel_run.clone(),
                        None,
                        Some(progress_run.clone()),
                        Some(job_id_bg.as_str()),
                        proxy_url_bg.as_deref(),
                        mcp_bridge_bg.as_ref().map(|(u, t)| (u.as_str(), t.as_str())),
                        fg_gate_bg.clone(),
                        resume_sid.as_deref(),
                    )
                    .await;
                    if should_retry_stale_session(
                        resume_sid.as_deref(),
                        &out,
                        startup_steps,
                        &stderr_lines,
                    ) {
                        tracing::warn!(
                            "queued worker {} stale session {:?} in {}; resetting and retrying fresh",
                            job_id_bg,
                            resume_sid,
                            validated_workdir_bg.display()
                        );
                        mgr.invalidate_persisted_session(&scope_key_bg);
                        progress_run.set_stage("旧会话已失效，正在自动新开后台大脑会话…".into());
                        let fresh_task = mgr.enrich_task_with_handoff(&task, false).await;
                        out = run_worker_detailed(
                            &cfg,
                            &fresh_task,
                            workdir_override.as_deref(),
                            open_output,
                            &kv,
                            cancel_run,
                            None,
                            Some(progress_run.clone()),
                            Some(job_id_bg.as_str()),
                            proxy_url_bg.as_deref(),
                            mcp_bridge_bg.as_ref().map(|(u, t)| (u.as_str(), t.as_str())),
                            fg_gate_bg.clone(),
                            None,
                        )
                        .await;
                        out.stale_session_reset = true;
                    }
                    if persist_enabled && out.ok && lease.owns_scope() {
                        if let Some(ref sid) = out.session_id {
                            mgr.save_persisted_session(
                                scope_key_bg.clone(),
                                sid.clone(),
                                &cfg,
                                &validated_workdir_bg,
                                &out.summary,
                            );
                        }
                    }
                    out
                } else {
                    WorkerOutcome {
                        ok: false,
                        exit_code: None,
                        cancelled: true,
                        timed_out: false,
                        stalled: false,
                        stall_reason: None,
                        elapsed_ms: 0,
                        workdir: dir_bg.clone(),
                        summary: "后台任务在排队阶段已取消。".into(),
                        created_files: vec![],
                        opened_file: None,
                        session_id: None,
                        resumed_session: false,
                        stale_session_reset: false,
                    }
                }
            };
            let status = if outcome.cancelled {
                "cancelled"
            } else if outcome.stalled {
                "stalled"
            } else if outcome.timed_out {
                "timed_out"
            } else if outcome.ok {
                "completed"
            } else {
                "failed"
            }
            .to_string();
            let (live_stage, recent_steps) = progress_run.snapshot();
            let info = BackgroundJobInfo {
                job_id: job_id_bg.clone(),
                task_preview: preview_bg.clone(),
                workdir: if outcome.workdir.is_empty() {
                    dir_bg
                } else {
                    outcome.workdir.clone()
                },
                status,
                elapsed_ms: outcome.elapsed_ms,
                created_files: outcome.created_files.clone(),
                opened_file: outcome.opened_file.clone(),
                summary: outcome.summary.chars().take(600).collect(),
                live_stage,
                recent_steps,
                session_id: outcome.session_id.clone(),
                resumed_session: outcome.resumed_session,
            };
            {
                let mut map = mgr.running.lock().await;
                map.remove(&job_id_bg);
            }
            {
                let mut rec = mgr.recent.lock().await;
                if rec.len() >= 6 {
                    rec.pop_front();
                }
                rec.push_back(CompletedJobEntry {
                    info,
                    finished_at: Instant::now(),
                });
            }
            let sink = mgr.completion_sink.lock().await.clone();
            if let Some(cb) = sink {
                cb(WorkerCompletionEvent {
                    job_id: job_id_bg,
                    task_preview: preview_bg,
                    outcome,
                });
            }
        });

        {
            let mut map = self.running.lock().await;
            if let Some(entry) = map.get_mut(&job_id) {
                entry.handle = Some(handle);
            }
        }

        Ok(BackgroundJobInfo {
            job_id,
            task_preview: preview,
            workdir: resolved_dir,
            status: if will_queue { "queued" } else { "running" }.into(),
            elapsed_ms: 0,
            created_files: vec![],
            opened_file: None,
            summary: String::new(),
            live_stage: if will_queue {
                "排队等待前一个后台任务完成（单卡串行防抢占）…"
            } else if initial_resumed {
                "已续接上次后台大脑会话，正在执行…"
            } else {
                "已启动，正在初始化…"
            }
            .into(),
            recent_steps: vec![],
            session_id: initial_sid,
            resumed_session: initial_resumed,
        })
    }

    /// Execute a synchronous slow-brain delegation through the same persistent session store,
    /// stale-session recovery, and short↔long `SessionMemory` handoff pipeline as async jobs.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_sync_job(
        &self,
        cfg: &WorkerConfig,
        task: &str,
        workdir_override: Option<&str>,
        open_output: bool,
        new_session: bool,
        kv: &KvMemClient,
        cancel: CancellationToken,
        on_progress: Option<&(dyn Fn(u64) + Send + Sync)>,
    ) -> WorkerOutcome {
        let (_program, validated_workdir) = match validate_worker_launch(cfg, workdir_override) {
            Ok(v) => v,
            Err(summary) => {
                let dir_str = workdir_override
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(expand_path)
                    .unwrap_or_else(|| resolve_workdir(cfg))
                    .to_string_lossy()
                    .into_owned();
                return WorkerOutcome {
                    ok: false,
                    exit_code: None,
                    cancelled: false,
                    timed_out: false,
                    stalled: false,
                    stall_reason: None,
                    elapsed_ms: 0,
                    workdir: dir_str,
                    summary,
                    created_files: vec![],
                    opened_file: None,
                    session_id: None,
                    resumed_session: false,
                    stale_session_reset: false,
                };
            }
        };

        let _permit = match tokio::select! {
            _ = cancel.cancelled() => None,
            p = Arc::clone(&self.exec_gate).acquire_owned() => p.ok(),
        } {
            Some(p) => p,
            None => {
                return WorkerOutcome {
                    ok: false,
                    exit_code: None,
                    cancelled: true,
                    timed_out: false,
                    stalled: false,
                    stall_reason: None,
                    elapsed_ms: 0,
                    workdir: validated_workdir.to_string_lossy().into_owned(),
                    summary: "已中断后台任务。".into(),
                    created_files: vec![],
                    opened_file: None,
                    session_id: None,
                    resumed_session: false,
                    stale_session_reset: false,
                };
            }
        };

        let proxy_url = self.proxy_base_url().await;
        let mcp_bridge = self.mcp_bridge().await;
        let _fg_suspend = self.suspend_foreground();
        let scope_key = worker_session_scope_key(cfg, &validated_workdir);
        let persist_enabled = cfg.persist_session_enabled();
        let lease = SessionScopeLease::try_acquire(&self.in_flight_sessions, &scope_key);
        let resume_sid = if persist_enabled && !new_session && lease.owns_scope() {
            self.lookup_persisted_session_id(&scope_key)
        } else {
            None
        };
        let enriched_task = self
            .enrich_task_with_handoff(task, resume_sid.is_some())
            .await;
        let (mut outcome, startup_steps, stderr_lines) = run_worker_detailed_with_meta(
            cfg,
            &enriched_task,
            workdir_override,
            open_output,
            kv,
            cancel.clone(),
            on_progress,
            None,
            None,
            proxy_url.as_deref(),
            mcp_bridge.as_ref().map(|(u, t)| (u.as_str(), t.as_str())),
            None,
            resume_sid.as_deref(),
        )
        .await;
        if should_retry_stale_session(
            resume_sid.as_deref(),
            &outcome,
            startup_steps,
            &stderr_lines,
        ) {
            tracing::warn!(
                "sync worker stale session {:?} in {}; resetting and retrying fresh",
                resume_sid,
                validated_workdir.display()
            );
            self.invalidate_persisted_session(&scope_key);
            let fresh_task = self.enrich_task_with_handoff(task, false).await;
            outcome = run_worker_detailed(
                cfg,
                &fresh_task,
                workdir_override,
                open_output,
                kv,
                cancel,
                on_progress,
                None,
                None,
                proxy_url.as_deref(),
                mcp_bridge.as_ref().map(|(u, t)| (u.as_str(), t.as_str())),
                None,
                None,
            )
            .await;
            outcome.stale_session_reset = true;
        }
        if persist_enabled && outcome.ok && lease.owns_scope() {
            if let Some(ref sid) = outcome.session_id {
                self.save_persisted_session(
                    scope_key,
                    sid.clone(),
                    cfg,
                    &validated_workdir,
                    &outcome.summary,
                );
            }
        }
        self.record_sync_outcome_in_memory(task, &outcome).await;
        outcome
    }

    pub async fn list_jobs(&self) -> Vec<BackgroundJobInfo> {
        let mut out = Vec::new();
        {
            let map = self.running.lock().await;
            let mut running_vec: Vec<&RunningJob> = map.values().collect();
            running_vec.sort_by_key(|a| a.started_at);
            for j in running_vec {
                let (live_stage, recent_steps) = j.progress.snapshot();
                let status = if j.queued.load(Ordering::Relaxed) {
                    "queued"
                } else {
                    "running"
                };
                out.push(BackgroundJobInfo {
                    job_id: j.job_id.clone(),
                    task_preview: j.task_preview.clone(),
                    workdir: j.workdir.clone(),
                    status: status.into(),
                    elapsed_ms: j.started_at.elapsed().as_millis() as u64,
                    created_files: vec![],
                    opened_file: None,
                    summary: String::new(),
                    live_stage,
                    recent_steps,
                    session_id: None,
                    resumed_session: false,
                });
            }
        }
        {
            let rec = self.recent.lock().await;
            for entry in rec.iter().rev() {
                out.push(entry.info.clone());
            }
        }
        out
    }

    /// Concise summary injected into `[Desktop context]` so the fast brain knows
    /// about active/recent background jobs and any persisted slow-brain sessions for `worker_cfg`.
    pub async fn context_summary(&self) -> Option<String> {
        self.context_summary_for(None).await
    }

    pub async fn context_summary_for(&self, worker_cfg: Option<&WorkerConfig>) -> Option<String> {
        let mut lines = Vec::new();
        let mut parts = Vec::new();
        {
            let map = self.running.lock().await;
            let mut running_vec: Vec<&RunningJob> = map.values().collect();
            running_vec.sort_by_key(|a| a.started_at);
            for j in running_vec {
                let (stage, _) = j.progress.snapshot();
                let stage_tag = if stage.is_empty() {
                    String::new()
                } else {
                    format!(" | stage: {}", stage)
                };
                let state = if j.queued.load(Ordering::Relaxed) {
                    "queued"
                } else {
                    "running"
                };
                parts.push(format!(
                    "[{} {} {}s in {}{}: \"{}\"]",
                    j.job_id,
                    state,
                    j.started_at.elapsed().as_secs(),
                    j.workdir,
                    stage_tag,
                    j.task_preview
                ));
            }
        }
        {
            let rec = self.recent.lock().await;
            for entry in rec.iter().rev().take(2) {
                if entry.finished_at.elapsed() <= Duration::from_secs(600) {
                    let files = if entry.info.created_files.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " files={}",
                            entry
                                .info
                                .created_files
                                .iter()
                                .take(3)
                                .cloned()
                                .collect::<Vec<_>>()
                                .join(",")
                        )
                    };
                    parts.push(format!(
                        "[{} {} {}s ago in {}{}]",
                        entry.info.job_id,
                        entry.info.status,
                        entry.finished_at.elapsed().as_secs(),
                        entry.info.workdir,
                        files
                    ));
                }
            }
        }
        if !parts.is_empty() {
            lines.push(format!("Background worker jobs: {}", parts.join(" | ")));
        }
        if let Some(cfg) = worker_cfg.filter(|c| c.persist_session_enabled()) {
            let adapter_str = resolve_adapter_kind(cfg).as_str();
            let cmd_stem = normalized_cmd_stem(&cfg.cmd);
            let matched: Vec<String> = self
                .list_persisted_sessions()
                .into_iter()
                .filter(|s| s.adapter == adapter_str && s.cmd == cmd_stem)
                .take(2)
                .map(|s| {
                    let short_sid = clip_str(&s.session_id, 20);
                    let tail = if s.last_summary.is_empty() {
                        String::new()
                    } else {
                        format!(" last=\"{}\"", clip_str(&s.last_summary, 72))
                    };
                    format!(
                        "[{} {} in {} ({} turns){}]",
                        s.adapter, short_sid, s.workdir, s.turns, tail
                    )
                })
                .collect();
            if !matched.is_empty() {
                lines.push(format!(
                    "Persistent slow-brain sessions (auto-resumed on delegate_worker): {}",
                    matched.join(" | ")
                ));
            }
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }

    pub async fn cancel_job(&self, job_id: Option<&str>, _kv: &KvMemClient) -> Vec<String> {
        let mut cancelled_ids = Vec::new();
        let mut handles = Vec::new();
        {
            let mut map = self.running.lock().await;
            let keys: Vec<String> = match job_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(id) => {
                    if map.contains_key(id) {
                        vec![id.to_string()]
                    } else {
                        vec![]
                    }
                }
                None => map.keys().cloned().collect(),
            };
            for k in keys {
                if let Some(mut job) = map.remove(&k) {
                    job.cancel.cancel();
                    if let Some(h) = job.handle.take() {
                        handles.push(h);
                    }
                    cancelled_ids.push(k);
                }
            }
        }
        if !cancelled_ids.is_empty() {
            // Killing each targeted worker's process group closes only its own HTTP socket
            // cleanly without aborting unrelated external tenants (e.g. sibling workers or Web UI).
            // Global emergency stop (`stop_and_reset_all`) explicitly broadcasts `scope="all"`.
            for mut h in handles {
                if tokio::time::timeout(Duration::from_millis(800), &mut h)
                    .await
                    .is_err()
                {
                    h.abort();
                }
            }
        }
        cancelled_ids
    }

    pub async fn await_all(&self, timeout: Duration) -> Vec<BackgroundJobInfo> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.running.lock().await.is_empty() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        self.list_jobs().await
    }
}

impl Drop for BackgroundWorkerManager {
    fn drop(&mut self) {
        if let Ok(mut map) = self.running.try_lock() {
            for (_, mut job) in map.drain() {
                job.cancel.cancel();
                if let Some(h) = job.handle.take() {
                    h.abort();
                }
            }
        }
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

pub fn expand_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        home_dir().join(rest)
    } else if trimmed == "~" {
        home_dir()
    } else {
        PathBuf::from(trimmed)
    }
}

fn resolve_workdir(cfg: &WorkerConfig) -> PathBuf {
    cfg.workdir
        .as_deref()
        .map(expand_path)
        .unwrap_or_else(|| home_dir().join("KV-Dive-Workspace"))
}

/// Resolve the active workspace directory path without creating or opening it.
pub fn default_workspace_dir(cfg: Option<&WorkerConfig>) -> PathBuf {
    cfg.map(resolve_workdir)
        .unwrap_or_else(|| home_dir().join("KV-Dive-Workspace"))
}

/// Resolve (and ensure existence of) the slow-brain workspace directory and open it
/// in the system file explorer.
pub fn open_worker_workspace(cfg: Option<&WorkerConfig>) -> bool {
    let dir = cfg
        .map(resolve_workdir)
        .unwrap_or_else(|| home_dir().join("KV-Dive-Workspace"));
    let _ = std::fs::create_dir_all(&dir);
    open_in_default_viewer(&dir)
}

/// Safely open a generated artifact file (absolute or relative to the slow-brain workspace)
/// in the system default application. Refuses path traversal (`..`).
fn is_blocked_open_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "exe"
            | "msi"
            | "bat"
            | "cmd"
            | "com"
            | "ps1"
            | "vbs"
            | "vbe"
            | "js"
            | "jse"
            | "wsf"
            | "wsh"
            | "scr"
            | "pif"
            | "sh"
            | "bash"
            | "zsh"
            | "appimage"
            | "run"
    )
}

pub fn open_workspace_file(cfg: Option<&WorkerConfig>, raw_path: &str) -> bool {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let workdir = cfg
        .map(resolve_workdir)
        .unwrap_or_else(|| home_dir().join("KV-Dive-Workspace"));
    let expanded = expand_path(trimmed);
    let is_abs = expanded.is_absolute();
    let candidate = if is_abs {
        expanded.clone()
    } else {
        // Reject parent traversal on relative paths
        if expanded
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return false;
        }
        workdir.join(&expanded)
    };
    if is_blocked_open_extension(&candidate) {
        return false;
    }
    if candidate.is_file() {
        return open_in_default_viewer(&candidate);
    }
    // Also check workdir/output/<filename> when a short path was referenced
    if !is_abs {
        let alt = workdir.join("output").join(&expanded);
        if !is_blocked_open_extension(&alt) && alt.is_file() {
            return open_in_default_viewer(&alt);
        }
    }
    false
}

#[cfg(windows)]
fn is_windows_batch_cmd(program: &std::ffi::OsStr) -> bool {
    let low = program.to_string_lossy().to_ascii_lowercase();
    if low.ends_with(".cmd") || low.ends_with(".bat") {
        return true;
    }
    if low.contains('\\') || low.contains('/') || low.ends_with(".exe") {
        return false;
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        if dir.join(format!("{}.exe", low)).is_file() {
            return false;
        }
        if dir.join(format!("{}.cmd", low)).is_file() || dir.join(format!("{}.bat", low)).is_file()
        {
            return true;
        }
    }
    false
}

/// Returns true if a directory inside `workdir` is transient/runtime noise rather than a
/// workspace output directory (build artifacts, caches, VCS metadata, or an embedded browser
/// profile root detected structurally by standard state/lock files).
fn is_ignored_snapshot_dir(path: &Path, name: &str) -> bool {
    if name.starts_with('.')
        || matches!(
            name,
            "node_modules"
                | "target"
                | "__pycache__"
                | "venv"
                | "Cache"
                | "Code Cache"
                | "GPUCache"
                | "GrShaderCache"
                | "GraphiteDawnCache"
                | "DawnCache"
                | "ShaderCache"
                | "Crash Reports"
                | "Safe Browsing"
                | "BrowserMetrics"
                | "Session Storage"
                | "Local Storage"
                | "IndexedDB"
                | "Service Worker"
                | "extensions_crx_cache"
                | "WidevineCdm"
        )
    {
        return true;
    }
    // Structurally detect browser user-data profile directories (e.g. a sibling temporary
    // browser profile launched inside the workspace) so background profile writes like
    // History/Top Sites/Cookies journals are never misreported as worker deliverables.
    if path.join("Local State").is_file()
        || path.join("First Run").is_file()
        || path.join("SingletonLock").exists()
        || path.join("prefs.js").is_file()
        || path.join("compatibility.ini").is_file()
    {
        return true;
    }
    let default_dir = path.join("Default");
    default_dir.is_dir()
        && (default_dir.join("Preferences").is_file()
            || default_dir.join("History").is_file()
            || default_dir.join("Cookies").is_file())
}

/// Returns true if a filename is a transient database journal, lock, swap, bytecode, or
/// in-progress download artifact that should never be counted as a user deliverable.
fn is_ignored_snapshot_file(name: &str) -> bool {
    if name.starts_with('.')
        || name.starts_with("Singleton")
        || matches!(name, "LOCK" | "LOG" | "LOG.old" | "CURRENT")
        || name.starts_with("MANIFEST-")
    {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.ends_with("-journal")
        || lower.ends_with("-wal")
        || lower.ends_with("-shm")
        || lower.ends_with(".lock")
        || lower.ends_with(".lck")
        || lower.ends_with(".tmp")
        || lower.ends_with(".temp")
        || lower.ends_with(".part")
        || lower.ends_with(".crdownload")
        || lower.ends_with(".pyc")
        || lower.ends_with(".pyo")
        || lower.ends_with(".swp")
        || lower.ends_with(".swo")
        || lower.ends_with('~')
}

fn snapshot_files(root: &Path, max_depth: usize) -> HashMap<PathBuf, (u64, Option<SystemTime>)> {
    let mut out = HashMap::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > max_depth {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                if is_ignored_snapshot_dir(&path, name) {
                    continue;
                }
                stack.push((path, depth + 1));
            } else if meta.is_file() {
                if is_ignored_snapshot_file(name) {
                    continue;
                }
                out.insert(path, (meta.len(), meta.modified().ok()));
            }
        }
    }
    out
}

fn is_viewable_artifact(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "html" | "htm" | "svg" | "pdf" | "pptx" | "docx" | "xlsx" | "png" | "jpg" | "jpeg"
            )
        })
        .unwrap_or(false)
}

fn artifact_rank(path: &Path) -> u8 {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => 0,
        Some("pdf" | "svg") => 1,
        Some("pptx" | "docx" | "xlsx") => 2,
        Some("png" | "jpg" | "jpeg") => 3,
        Some("md" | "txt" | "csv") => 4,
        _ => 5,
    }
}

#[cfg(unix)]
fn ensure_readable_for_viewer(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.is_file() {
            let mode = meta.permissions().mode();
            if mode & 0o044 != 0o044 {
                let _ =
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o644));
            }
        }
    }
}

pub(crate) fn open_in_default_viewer(path: &Path) -> bool {
    #[cfg(unix)]
    ensure_readable_for_viewer(path);
    let target = path.to_string_lossy().into_owned();
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(&target);
        // Ensure Snap/Flatpak desktop handlers (e.g. Ubuntu Snap Firefox) remain visible
        // to `xdg-open`/`gio` even when launched from a minimal shell without desktop XDG_DATA_DIRS.
        let mut dirs: Vec<String> = std::env::var("XDG_DATA_DIRS")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.split(':').map(|x| x.to_string()).collect())
            .unwrap_or_else(|| vec!["/usr/local/share".into(), "/usr/share".into()]);
        for extra in ["/var/lib/snapd/desktop", "/var/lib/flatpak/exports/share"] {
            if Path::new(extra).is_dir() && !dirs.iter().any(|d| d == extra) {
                dirs.push(extra.to_string());
            }
        }
        c.env("XDG_DATA_DIRS", dirs.join(":"));
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(&target);
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", &target])
            .creation_flags(0x0800_0000);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(unix)]
extern "C" {
    #[link_name = "kill"]
    fn posix_kill(pid: i32, sig: i32) -> i32;
}

/// Ensures the isolated worker process group is terminated even if `run_worker`
/// is cancelled via `JoinHandle::abort()` (dropping the future mid-flight).
struct PgKillGuard(Option<u32>);

impl PgKillGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PgKillGuard {
    fn drop(&mut self) {
        let Some(pid) = self.0.take() else {
            return;
        };
        #[cfg(unix)]
        if pid > 1 && pid <= i32::MAX as u32 {
            unsafe {
                posix_kill(-(pid as i32), 9);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(0x0800_0000)
                .spawn();
        }
    }
}

async fn kill_worker_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(unix)]
        if pid > 1 && pid <= i32::MAX as u32 {
            let pgid = -(pid as i32);
            // SIGTERM (15) then SIGKILL (9) to the isolated worker process group (set via process_group(0))
            unsafe {
                posix_kill(pgid, 15);
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            unsafe {
                posix_kill(pgid, 9);
            }
        }
        #[cfg(windows)]
        {
            let mut killer = Command::new("taskkill");
            killer
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            killer.creation_flags(0x0800_0200);
            let _ = killer.status().await;
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

fn clip_str(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Apply normalized `WorkerEvent`s from any pluggable `WorkerAdapter` into live HUD
/// progress, SHA-256 loop detection, productive-action counters, optional session ID
/// tracking, and formatted terminal display lines.
pub fn apply_worker_events(
    events: &[WorkerEvent],
    progress: Option<&WorkerLiveProgress>,
    captured_session_id: Option<&std::sync::Mutex<Option<String>>>,
) -> Vec<String> {
    let mut display_lines = Vec::new();
    for ev in events {
        match ev {
            WorkerEvent::SessionId { id } => {
                if let Some(slot) = captured_session_id {
                    if let Ok(mut g) = slot.lock() {
                        *g = Some(id.clone());
                    }
                }
            }
            WorkerEvent::StepStart { step } => {
                if let Some(p) = progress {
                    p.note_step(*step);
                    p.set_stage(format!("正在执行第 {} 步…", step));
                }
                display_lines.push(format!(
                    "\x1b[36m── 第 {} 步 ──────────────────────────────────────────────\x1b[0m",
                    step
                ));
            }
            WorkerEvent::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
            } => {
                display_lines.push(format!(
                    "\x1b[90m   [本步结束 in={} out={} cache={}]\x1b[0m",
                    input_tokens, output_tokens, cache_read_tokens
                ));
            }
            WorkerEvent::Thinking { text } => {
                let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if !one_line.is_empty() {
                    if let Some(p) = progress {
                        p.set_stage(format!("思考: {}", clip_str(&one_line, 60)));
                    }
                    display_lines.push(format!(
                        "\x1b[90m💭 [思考] {}\x1b[0m",
                        clip_str(&one_line, 360)
                    ));
                }
            }
            WorkerEvent::ToolCall {
                name,
                args_json,
                summary,
                is_productive,
            } => {
                if let Some(p) = progress {
                    use sha2::{Digest, Sha256};
                    let mut hasher = Sha256::new();
                    hasher.update(name.as_bytes());
                    hasher.update([0u8]);
                    hasher.update(args_json.as_bytes());
                    let digest = hasher.finalize();
                    let mut fp = String::with_capacity(16);
                    for b in digest.iter().take(8) {
                        fp.push_str(&format!("{:02x}", b));
                    }
                    let short_label = clip_str(summary, 84);
                    p.note_tool_call(fp, short_label.clone());
                    if *is_productive {
                        p.note_productive_action();
                    }
                    p.set_stage(format!("执行 {}", clip_str(summary, 72)));
                    p.push_step(short_label);
                }
                display_lines.push(format!("\x1b[33m🔧 [工具] {}\x1b[0m", summary));
            }
            WorkerEvent::ToolResult { ok, snippet } => {
                if let Some(p) = progress {
                    p.note_tool_result(*ok);
                }
                let formatted = snippet
                    .lines()
                    .take(4)
                    .map(|l| clip_str(l.trim_end(), 120))
                    .collect::<Vec<_>>()
                    .join("\n   ");
                if !*ok {
                    display_lines.push(format!(
                        "\x1b[31m✗ [失败]\x1b[0m {}",
                        clip_str(&formatted, 260)
                    ));
                } else if formatted.is_empty() {
                    display_lines.push("\x1b[32m✓ [完成]\x1b[0m".into());
                } else {
                    display_lines.push(format!("\x1b[32m✓ [结果]\x1b[0m {}", formatted));
                }
            }
            WorkerEvent::AssistantText { text } => {
                if let Some(p) = progress {
                    p.set_stage("整理回复与交付结果…".into());
                }
                display_lines.push(format!("\x1b[1;37m💬 {}\x1b[0m", text));
            }
            WorkerEvent::FinalSummary { session_id, .. } => {
                if let (Some(sid), Some(slot)) = (session_id, captured_session_id) {
                    if let Ok(mut g) = slot.lock() {
                        *g = Some(sid.clone());
                    }
                }
            }
            WorkerEvent::Error { message } => {
                if let Some(p) = progress {
                    p.set_stage(format!("异常: {}", clip_str(message, 60)));
                }
                display_lines.push(format!(
                    "\x1b[31m⚠ [异常] {}\x1b[0m",
                    clip_str(message, 240)
                ));
            }
            WorkerEvent::PlainLine { text } => {
                if let Some(p) = progress {
                    p.touch_activity();
                    p.set_stage(clip_str(text, 72));
                }
                display_lines.push(text.clone());
            }
        }
    }
    display_lines
}

/// Format one raw stdout line from a worker (using DSH / generic NDJSON event conventions)
/// into an optional human-readable terminal display line, updating live stage/steps in real time.
pub fn parse_worker_stream_line(
    raw: &str,
    progress: Option<&WorkerLiveProgress>,
) -> Option<String> {
    let events = adapter_for_kind(WorkerAdapterKind::Dsh).parse_stream_line(raw);
    let lines = apply_worker_events(&events, progress, None);
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

/// Optional foreground terminal window that streams live slow-brain thoughts and tool calls
/// so the user can watch the coding/office agent work in real time on desktop.
struct LiveTerminalViewer {
    log_path: PathBuf,
    done_path: PathBuf,
    file: std::sync::Mutex<std::fs::File>,
}

impl LiveTerminalViewer {
    fn open(job_label: &str, workdir: &str, task: &str) -> Option<Arc<Self>> {
        let ts_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let short = format!("{}-{:x}", std::process::id(), ts_ms & 0xffff_ffff);
        let tmp = std::env::temp_dir();
        let log_path = tmp.join(format!("kvdive-worker-{}-{}.log", job_label, short));
        let done_path = tmp.join(format!("kvdive-worker-{}-{}.done", job_label, short));
        let mut f = std::fs::File::create(&log_path).ok()?;
        let _ = writeln!(
            f,
            "\x1b[1;36m╔══════════════════════════════════════════════════════════════╗\x1b[0m"
        );
        let _ = writeln!(
            f,
            "\x1b[1;36m║  KV-Dive 慢脑实时执行视窗 · {:<33}║\x1b[0m",
            job_label
        );
        let _ = writeln!(
            f,
            "\x1b[1;36m╚══════════════════════════════════════════════════════════════╝\x1b[0m"
        );
        let _ = writeln!(f, "\x1b[90m工作目录: {}\x1b[0m", workdir);
        let _ = writeln!(f, "\x1b[90m任务要求: {}\x1b[0m", clip_str(task.trim(), 220));
        let _ = writeln!(
            f,
            "\x1b[90m────────────────────────────────────────────────────────────────\x1b[0m"
        );
        let _ = f.flush();

        let title = format!("KV-Dive 慢脑实况 · {}", job_label);
        Self::spawn_terminal(&title, &log_path, &done_path);

        Some(Arc::new(Self {
            log_path,
            done_path,
            file: std::sync::Mutex::new(f),
        }))
    }

    fn spawn_terminal(title: &str, log_path: &Path, done_path: &Path) {
        #[cfg(target_os = "linux")]
        {
            let log_s = log_path.to_string_lossy().replace('\'', "'\\''");
            let done_s = done_path.to_string_lossy().replace('\'', "'\\''");
            let script = format!(
                "tail -n +1 -f '{}' & tp=$!; while [ ! -f '{}' ]; do sleep 0.25; done; sleep 0.35; kill $tp 2>/dev/null || true; echo ''; read -r -p '按回车关闭此视窗...' _",
                log_s, done_s
            );
            let try_gnome = std::process::Command::new("gnome-terminal")
                .args([
                    "--title",
                    title,
                    "--geometry=106x30+780+60",
                    "--",
                    "bash",
                    "-c",
                    &script,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if try_gnome.is_ok() {
                return;
            }
            for (term, flag) in [("xfce4-terminal", "-e"), ("konsole", "-e"), ("xterm", "-e")] {
                if std::process::Command::new(term)
                    .args(["-T", title, flag, &format!("bash -c \"{}\"", script)])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .is_ok()
                {
                    return;
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let log_s = log_path.to_string_lossy().replace('\'', "''");
            let done_s = done_path.to_string_lossy().replace('\'', "''");
            let title_s = title.replace('\'', "''");
            let ps = format!(
                "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
                 $Host.UI.RawUI.WindowTitle = '{}'; \
                 $pos = 0; \
                 while ($true) {{ \
                   if (Test-Path '{}') {{ \
                     $fs = [System.IO.File]::Open('{}', 'Open', 'Read', 'ReadWrite'); \
                     try {{ \
                       $fs.Seek($pos, 'Begin') | Out-Null; \
                       $sr = New-Object System.IO.StreamReader($fs, [System.Text.Encoding]::UTF8); \
                       $chunk = $sr.ReadToEnd(); \
                       $pos = $fs.Position; \
                       if ($chunk) {{ [Console]::Write($chunk) }} \
                     }} finally {{ $fs.Close() }} \
                   }} \
                   if (Test-Path '{}') {{ Start-Sleep -Milliseconds 350; break }} \
                   Start-Sleep -Milliseconds 250 \
                 }}; \
                 Write-Host ''; Read-Host '按回车关闭此视窗'",
                title_s, log_s, log_s, done_s
            );
            // CREATE_NEW_CONSOLE (0x0000_0010) opens a dedicated visible console window
            // without inheriting/redirecting stdio to null.
            let _ = std::process::Command::new("powershell")
                .args(["-NoProfile", "-Command", &ps])
                .creation_flags(0x0000_0010)
                .spawn();
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = (title, log_path, done_path);
        }
    }

    fn write_line(&self, line: &str) {
        if let Ok(mut f) = self.file.lock() {
            let _ = writeln!(f, "{}", line);
            let _ = f.flush();
        }
    }

    fn finish(&self, outcome: &WorkerOutcome) {
        let secs = outcome.elapsed_ms as f64 / 1000.0;
        let banner = if outcome.cancelled {
            format!("\x1b[33m═══ 任务已取消 ({:.1}s) ═══\x1b[0m", secs)
        } else if outcome.timed_out {
            format!("\x1b[31m═══ 任务超时中止 ({:.1}s) ═══\x1b[0m", secs)
        } else if outcome.ok {
            format!("\x1b[1;32m═══ 任务完成 ({:.1}s) ═══\x1b[0m", secs)
        } else {
            format!(
                "\x1b[1;31m═══ 任务执行异常 ({:.1}s, exit={:?}) ═══\x1b[0m",
                secs, outcome.exit_code
            )
        };
        if let Ok(mut f) = self.file.lock() {
            let _ = writeln!(f, "\n{}", banner);
            if !outcome.created_files.is_empty() {
                let _ = writeln!(
                    f,
                    "\x1b[36m产出文件:\x1b[0m {}",
                    outcome.created_files.join(", ")
                );
            }
            if let Some(ref opened) = outcome.opened_file {
                let _ = writeln!(f, "\x1b[36m已打开:\x1b[0m {}", opened);
            }
            if !outcome.summary.trim().is_empty() {
                let _ = writeln!(f, "\n{}", clip_str(outcome.summary.trim(), 1200));
            }
            let _ = f.flush();
        }
        let _ = std::fs::write(&self.done_path, b"done");
        let _ = &self.log_path;
    }
}

/// Extract a clean human-readable summary from either JSON/NDJSON or plain-text worker output.
pub fn extract_worker_summary(stdout_lines: &[String], stderr_lines: &[String]) -> String {
    extract_worker_summary_for_adapter(WorkerAdapterKind::Dsh, stdout_lines, stderr_lines)
}

/// Extract a clean human-readable summary using the resolved slow-brain adapter.
pub fn extract_worker_summary_for_adapter(
    adapter_kind: WorkerAdapterKind,
    stdout_lines: &[String],
    stderr_lines: &[String],
) -> String {
    adapter_for_kind(adapter_kind).extract_summary(stdout_lines, stderr_lines)
}

/// Execute an external slow-brain CLI agent inside an isolated workspace directory.
/// Supports full-duplex cancellation (kills process group + interrupts local KVMem),
/// optional target directory override (`workdir_override`), bounded execution timeout,
/// and automatic opening of created viewable deliverables.
pub async fn run_worker(
    cfg: &WorkerConfig,
    task: &str,
    open_output: bool,
    kv: &KvMemClient,
    cancel: CancellationToken,
) -> WorkerOutcome {
    run_worker_with_options(cfg, task, None, open_output, kv, cancel, None).await
}

pub async fn run_worker_with_options(
    cfg: &WorkerConfig,
    task: &str,
    workdir_override: Option<&str>,
    open_output: bool,
    kv: &KvMemClient,
    cancel: CancellationToken,
    on_progress: Option<&(dyn Fn(u64) + Send + Sync)>,
) -> WorkerOutcome {
    run_worker_detailed(
        cfg,
        task,
        workdir_override,
        open_output,
        kv,
        cancel,
        on_progress,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
}

/// Validate worker command & workdir accessibility synchronously BEFORE spawning so
/// non-existent or non-enterable directories (e.g. `0700` dirs that pass `is_dir()` via
/// `stat()` but fail `chdir()` with `EACCES`) and non-executable scripts fail fast with
/// clear diagnostics.
pub fn validate_worker_launch(
    cfg: &WorkerConfig,
    workdir_override: Option<&str>,
) -> Result<(std::ffi::OsString, PathBuf), String> {
    let explicit_override = workdir_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_path);
    let workdir = if let Some(dir) = explicit_override {
        if !dir.is_dir() {
            return Err(format!(
                "error: requested workdir '{}' does not exist; verify the exact directory path before calling delegate_worker",
                dir.display()
            ));
        }
        if let Err(e) = std::fs::read_dir(&dir) {
            return Err(format!(
                "error: requested workdir '{}' is not accessible ({}); verify permissions or omit workdir to use the default workspace",
                dir.display(),
                e
            ));
        }
        dir
    } else {
        let default_dir = resolve_workdir(cfg);
        if let Err(e) = std::fs::create_dir_all(&default_dir) {
            return Err(format!(
                "Failed to prepare workspace {}: {}",
                default_dir.display(),
                e
            ));
        }
        if let Err(e) = std::fs::read_dir(&default_dir) {
            return Err(format!(
                "Workspace directory '{}' is not accessible: {}",
                default_dir.display(),
                e
            ));
        }
        default_dir
    };

    let cmd_trimmed = cfg.cmd.trim();
    if cmd_trimmed.is_empty() {
        return Err("Worker command in settings.json is empty".into());
    }
    let cmd_path = expand_path(cmd_trimmed);
    let is_path_like = cmd_trimmed.starts_with("~/")
        || cmd_trimmed.starts_with("~\\")
        || cmd_trimmed.contains('/')
        || cmd_trimmed.contains('\\')
        || cmd_trimmed.starts_with('.');
    let program = if cmd_trimmed.starts_with("~/") || cmd_trimmed.starts_with("~\\") {
        cmd_path.as_os_str().to_os_string()
    } else {
        std::ffi::OsString::from(cmd_trimmed)
    };
    if is_path_like {
        let p = Path::new(&program);
        let meta = std::fs::metadata(p).map_err(|e| {
            format!(
                "Failed to spawn worker '{}' (resolved='{}', workdir='{}'): {}",
                cfg.cmd,
                p.display(),
                workdir.display(),
                e
            )
        })?;
        if meta.is_dir() {
            return Err(format!(
                "Failed to spawn worker '{}' (resolved='{}', workdir='{}'): command path is a directory, not an executable",
                cfg.cmd,
                p.display(),
                workdir.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode();
            if (mode & 0o111) == 0 {
                return Err(format!(
                    "Failed to spawn worker '{}' (resolved='{}', workdir='{}'): file is not executable (mode {:o}); run chmod +x",
                    cfg.cmd,
                    p.display(),
                    workdir.display(),
                    mode & 0o777
                ));
            }
        }
    }
    Ok((program, workdir))
}

struct PreSpawnedWorker {
    child: tokio::process::Child,
    workdir: PathBuf,
    before: HashMap<PathBuf, (u64, Option<SystemTime>)>,
    adapter_kind: WorkerAdapterKind,
    _temp_mcp_guard: Option<TempMcpConfigGuard>,
}

fn should_retry_stale_session(
    resume_sid: Option<&str>,
    outcome: &WorkerOutcome,
    startup_steps: u64,
    stderr_lines: &[String],
) -> bool {
    resume_sid.is_some()
        && !outcome.ok
        && !outcome.cancelled
        && !outcome.timed_out
        && !outcome.stalled
        && outcome.created_files.is_empty()
        && startup_steps == 0
        && is_stale_session_error(&outcome.summary, stderr_lines)
}

fn spawn_worker_child(
    cfg: &WorkerConfig,
    task: &str,
    workdir: &Path,
    proxy_base_url: Option<&str>,
    mcp_bridge: Option<(&str, &str)>,
    resume_session_id: Option<&str>,
) -> Result<PreSpawnedWorker, String> {
    let before = snapshot_files(workdir, 3);
    let workdir_str = workdir.to_string_lossy().into_owned();
    let adapter = resolve_adapter(cfg);
    let prepared = adapter.prepare_launch(
        cfg,
        task,
        workdir,
        proxy_base_url,
        mcp_bridge,
        resume_session_id,
    )?;
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut resolved_args = prepared.args;

    let cmd_trimmed = cfg.cmd.trim();
    let cmd_path = expand_path(cmd_trimmed);
    let program = if cmd_trimmed.starts_with("~/") || cmd_trimmed.starts_with("~\\") {
        cmd_path.as_os_str().to_os_string()
    } else {
        std::ffi::OsString::from(cmd_trimmed)
    };
    // On Windows, spawning `.cmd`/`.bat` shims (e.g. npm-global `dsh.cmd`) rejects raw
    // CR/LF characters in arguments under Rust's CVE-2024-24576 guard; flatten newlines cleanly.
    #[cfg(windows)]
    if is_windows_batch_cmd(&program) {
        for arg in &mut resolved_args {
            if arg.contains('\n') || arg.contains('\r') {
                *arg = arg.replace("\r\n", " ").replace(['\r', '\n'], " ");
            }
        }
    }
    let uses_stdin = prepared.stdin_prompt.is_some();
    let mut cmd = Command::new(&program);
    cmd.args(&resolved_args)
        .current_dir(workdir)
        .envs(&cfg.env)
        .stdin(if uses_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in prepared.env_overrides {
        cmd.env(k, v);
    }

    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "Failed to spawn worker '{}' (resolved='{}', workdir='{}'): {}",
            cfg.cmd,
            Path::new(&program).display(),
            workdir_str,
            e
        )
    })?;

    if let Some(prompt_text) = prepared.stdin_prompt {
        if let Some(mut stdin_pipe) = child.stdin.take() {
            tokio::spawn(async move {
                let _ = stdin_pipe.write_all(prompt_text.as_bytes()).await;
                let _ = stdin_pipe.shutdown().await;
            });
        }
    }

    Ok(PreSpawnedWorker {
        child,
        workdir: workdir.to_path_buf(),
        before,
        adapter_kind: prepared.adapter_kind,
        _temp_mcp_guard: prepared.temp_mcp_guard,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn run_worker_with_proxy(
    cfg: &WorkerConfig,
    task: &str,
    workdir_override: Option<&str>,
    open_output: bool,
    kv: &KvMemClient,
    cancel: CancellationToken,
    on_progress: Option<&(dyn Fn(u64) + Send + Sync)>,
    proxy_base_url: Option<&str>,
) -> WorkerOutcome {
    run_worker_with_proxy_and_mcp(
        cfg,
        task,
        workdir_override,
        open_output,
        kv,
        cancel,
        on_progress,
        proxy_base_url,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_worker_with_proxy_and_mcp(
    cfg: &WorkerConfig,
    task: &str,
    workdir_override: Option<&str>,
    open_output: bool,
    kv: &KvMemClient,
    cancel: CancellationToken,
    on_progress: Option<&(dyn Fn(u64) + Send + Sync)>,
    proxy_base_url: Option<&str>,
    mcp_bridge: Option<(&str, &str)>,
) -> WorkerOutcome {
    run_worker_detailed(
        cfg,
        task,
        workdir_override,
        open_output,
        kv,
        cancel,
        on_progress,
        None,
        None,
        proxy_base_url,
        mcp_bridge,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_worker_detailed(
    cfg: &WorkerConfig,
    task: &str,
    workdir_override: Option<&str>,
    open_output: bool,
    kv: &KvMemClient,
    cancel: CancellationToken,
    on_progress: Option<&(dyn Fn(u64) + Send + Sync)>,
    live_progress: Option<Arc<WorkerLiveProgress>>,
    job_label: Option<&str>,
    proxy_base_url: Option<&str>,
    mcp_bridge: Option<(&str, &str)>,
    fg_gate: Option<Arc<crate::planner::worker_proxy::ForegroundGate>>,
    resume_session_id: Option<&str>,
) -> WorkerOutcome {
    run_worker_detailed_with_meta(
        cfg,
        task,
        workdir_override,
        open_output,
        kv,
        cancel,
        on_progress,
        live_progress,
        job_label,
        proxy_base_url,
        mcp_bridge,
        fg_gate,
        resume_session_id,
    )
    .await
    .0
}

#[allow(clippy::too_many_arguments)]
async fn run_worker_detailed_with_meta(
    cfg: &WorkerConfig,
    task: &str,
    workdir_override: Option<&str>,
    open_output: bool,
    kv: &KvMemClient,
    cancel: CancellationToken,
    on_progress: Option<&(dyn Fn(u64) + Send + Sync)>,
    live_progress: Option<Arc<WorkerLiveProgress>>,
    job_label: Option<&str>,
    proxy_base_url: Option<&str>,
    mcp_bridge: Option<(&str, &str)>,
    fg_gate: Option<Arc<crate::planner::worker_proxy::ForegroundGate>>,
    resume_session_id: Option<&str>,
) -> (WorkerOutcome, u64, Vec<String>) {
    let t0 = Instant::now();
    let (_program, workdir) = match validate_worker_launch(cfg, workdir_override) {
        Ok(v) => v,
        Err(summary) => {
            let dir_str = workdir_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(expand_path)
                .unwrap_or_else(|| resolve_workdir(cfg))
                .to_string_lossy()
                .into_owned();
            return (
                WorkerOutcome {
                    ok: false,
                    exit_code: None,
                    cancelled: false,
                    timed_out: false,
                    stalled: false,
                    stall_reason: None,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                    workdir: dir_str,
                    summary,
                    created_files: vec![],
                    opened_file: None,
                    session_id: None,
                    resumed_session: false,
                    stale_session_reset: false,
                },
                0,
                vec![],
            );
        }
    };
    let spawned = match spawn_worker_child(
        cfg,
        task,
        &workdir,
        proxy_base_url,
        mcp_bridge,
        resume_session_id,
    ) {
        Ok(s) => s,
        Err(summary) => {
            return (
                WorkerOutcome {
                    ok: false,
                    exit_code: None,
                    cancelled: false,
                    timed_out: false,
                    stalled: false,
                    stall_reason: None,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                    workdir: workdir.to_string_lossy().into_owned(),
                    summary,
                    created_files: vec![],
                    opened_file: None,
                    session_id: None,
                    resumed_session: false,
                    stale_session_reset: false,
                },
                0,
                vec![],
            );
        }
    };
    run_worker_from_spawned_with_meta(
        cfg,
        task,
        spawned,
        open_output,
        kv,
        cancel,
        on_progress,
        live_progress,
        job_label,
        fg_gate,
        resume_session_id.is_some(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_worker_from_spawned_with_meta(
    cfg: &WorkerConfig,
    task: &str,
    spawned: PreSpawnedWorker,
    open_output: bool,
    _kv: &KvMemClient,
    cancel: CancellationToken,
    on_progress: Option<&(dyn Fn(u64) + Send + Sync)>,
    live_progress: Option<Arc<WorkerLiveProgress>>,
    job_label: Option<&str>,
    fg_gate: Option<Arc<crate::planner::worker_proxy::ForegroundGate>>,
    resumed_session: bool,
) -> (WorkerOutcome, u64, Vec<String>) {
    let t0 = Instant::now();
    let PreSpawnedWorker {
        mut child,
        workdir,
        before,
        adapter_kind,
        _temp_mcp_guard,
    } = spawned;
    let workdir_str = workdir.to_string_lossy().into_owned();
    let mut pg_guard = PgKillGuard(child.id());

    let viewer = if cfg.show_terminal {
        LiveTerminalViewer::open(job_label.unwrap_or("sync"), &workdir_str, task)
    } else {
        None
    };

    let viewer_out = viewer.clone();
    let progress_shared = live_progress.unwrap_or_else(|| Arc::new(WorkerLiveProgress::new()));
    progress_shared.touch_activity();
    let progress_out = Arc::clone(&progress_shared);
    let captured_session_id = Arc::new(std::sync::Mutex::new(None::<String>));
    let session_id_out = Arc::clone(&captured_session_id);
    let out_task = child.stdout.take().map(|out| {
        tokio::spawn(async move {
            let parser = adapter_for_kind(adapter_kind);
            let mut lines = Vec::new();
            let mut reader = BufReader::new(out).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let events = parser.parse_stream_line(&line);
                let displays = apply_worker_events(
                    &events,
                    Some(progress_out.as_ref()),
                    Some(session_id_out.as_ref()),
                );
                if displays.is_empty() {
                    progress_out.touch_activity();
                } else if let Some(ref vw) = viewer_out {
                    for d in displays {
                        vw.write_line(&d);
                    }
                }
                if lines.len() >= 400 {
                    lines.remove(0);
                }
                lines.push(line);
            }
            lines
        })
    });
    let viewer_err = viewer.clone();
    let progress_err = Arc::clone(&progress_shared);
    let err_task = child.stderr.take().map(|err| {
        tokio::spawn(async move {
            let mut lines = Vec::new();
            let mut reader = BufReader::new(err).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let t = line.trim();
                if !t.is_empty() && !t.contains("all_proxy names a SOCKS proxy") {
                    progress_err.touch_activity();
                    if let Some(ref vw) = viewer_err {
                        vw.write_line(&format!("\x1b[31m[stderr] {}\x1b[0m", clip_str(t, 220)));
                    }
                }
                if lines.len() >= 200 {
                    lines.remove(0);
                }
                lines.push(line);
            }
            lines
        })
    });

    let stall_policy = WorkerStallPolicy::from_env();
    let timeout = Duration::from_secs(cfg.timeout_sec.clamp(15, 900));
    let mut cancelled = false;
    let mut timed_out = false;
    let mut stalled = false;
    let mut stall_reason: Option<String> = None;
    let mut exit_code: Option<i32> = None;

    let deadline = tokio::time::Instant::now() + timeout;
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.tick().await; // consume immediate first tick
    let mut last_fs_check = Instant::now();
    let mut workspace_changed_live = false;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                kill_worker_tree(&mut child).await;
                pg_guard.disarm();
                break;
            }
            _ = tokio::time::sleep_until(deadline) => {
                timed_out = true;
                kill_worker_tree(&mut child).await;
                pg_guard.disarm();
                break;
            }
            _ = tick.tick() => {
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                if let Some(cb) = on_progress {
                    cb(elapsed_ms);
                }
                // While the foreground fast brain owns the single local GPU, the background
                // worker is legitimately parked on `WorkerPriorityProxy` / `ForegroundGate`.
                // Refresh its silence clock and skip stall termination so yielding workers
                // are never falsely killed as "hung".
                if fg_gate.as_ref().is_some_and(|g| g.is_active()) {
                    progress_shared.touch_activity();
                    continue;
                }
                let elapsed_sec = elapsed_ms / 1000;
                let wsnap = progress_shared.watchdog_snapshot(stall_policy.loop_repeat_threshold);
                if !workspace_changed_live
                    && stall_policy.no_progress_sec > 0
                    && elapsed_sec >= stall_policy.no_progress_sec
                    && wsnap.step_count >= stall_policy.no_progress_min_steps
                    && wsnap.desktop_actions == 0
                    && last_fs_check.elapsed() >= Duration::from_secs(6)
                {
                    last_fs_check = Instant::now();
                    let cur = snapshot_files(&workdir, 3);
                    workspace_changed_live = cur
                        .iter()
                        .any(|(p, meta)| before.get(p) != Some(meta));
                }
                if let Some(reason) = evaluate_worker_stall(
                    stall_policy,
                    elapsed_sec,
                    &wsnap,
                    workspace_changed_live,
                ) {
                    stalled = true;
                    stall_reason = Some(reason.clone());
                    progress_shared.set_stage(reason);
                    kill_worker_tree(&mut child).await;
                    pg_guard.disarm();
                    break;
                }
            }
            status = child.wait() => {
                pg_guard.disarm();
                if let Ok(st) = status {
                    exit_code = st.code();
                }
                break;
            }
        }
    }

    let stdout_lines = match out_task {
        Some(h) => tokio::time::timeout(Duration::from_millis(500), h)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default(),
        None => vec![],
    };
    let stderr_lines = match err_task {
        Some(h) => tokio::time::timeout(Duration::from_millis(500), h)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default(),
        None => vec![],
    };

    let after = snapshot_files(&workdir, 3);
    let mut changed: Vec<(PathBuf, Option<SystemTime>)> = after
        .into_iter()
        .filter(|(p, meta)| before.get(p) != Some(meta))
        .map(|(p, (_, mtime))| (p, mtime))
        .collect();
    changed.sort_by(|a, b| {
        artifact_rank(&a.0)
            .cmp(&artifact_rank(&b.0))
            .then_with(|| b.1.cmp(&a.1))
    });

    let created_files: Vec<String> = changed
        .iter()
        .take(12)
        .map(|(p, _)| p.to_string_lossy().into_owned())
        .collect();

    let mut opened_file = None;
    if open_output && !cancelled {
        if let Some((viewable, _)) = changed.iter().find(|(p, _)| is_viewable_artifact(p)) {
            if open_in_default_viewer(viewable) {
                opened_file = Some(viewable.to_string_lossy().into_owned());
            }
        }
    }

    let ok = !cancelled && !timed_out && !stalled && exit_code == Some(0);
    let summary = if cancelled {
        "已中断后台任务。".to_string()
    } else if stalled {
        stall_reason
            .clone()
            .unwrap_or_else(|| "后台任务无进展，已提前止损。".to_string())
    } else if timed_out {
        format!("后台任务超过 {} 秒已中止。", cfg.timeout_sec)
    } else {
        let s = extract_worker_summary_for_adapter(adapter_kind, &stdout_lines, &stderr_lines);
        if s.is_empty() {
            if ok {
                "后台任务已完成。".to_string()
            } else {
                format!("后台任务退出码 {:?}", exit_code)
            }
        } else {
            s
        }
    };
    let session_id = captured_session_id
        .lock()
        .ok()
        .and_then(|g| g.clone());

    let step_count = progress_shared
        .watchdog_snapshot(0)
        .step_count;
    let outcome = WorkerOutcome {
        ok,
        exit_code,
        cancelled,
        timed_out,
        stalled,
        stall_reason,
        elapsed_ms: t0.elapsed().as_millis() as u64,
        workdir: workdir_str,
        summary,
        created_files,
        opened_file,
        session_id,
        resumed_session,
        stale_session_reset: false,
    };
    let _ = _temp_mcp_guard;
    if let Some(ref vw) = viewer {
        vw.finish(&outcome);
    }
    (outcome, step_count, stderr_lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worker_creates_html_artifact_and_parses_json_summary() {
        let dir = std::env::temp_dir().join(format!("kv-worker-ok-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cmd, args) = if cfg!(windows) {
            (
                "powershell".to_string(),
                vec![
                    "-NoProfile".to_string(),
                    "-Command".to_string(),
                    "Set-Content -Path report.html -Value '<html><body>ok</body></html>'; Write-Output '{\"result\":\"Report ready\"}'; # {prompt}"
                        .to_string(),
                ],
            )
        } else {
            (
                "sh".to_string(),
                vec![
                    "-c".to_string(),
                    "printf '<html><body>ok</body></html>' > report.html && printf '{\"result\":\"Report ready\"}\\n'".to_string(),
                ],
            )
        };
        let cfg = WorkerConfig {
            cmd,
            args,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: if cfg!(windows) { 45 } else { 15 },
            ..Default::default()
        };
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let out = run_worker(&cfg, "build report", false, &kv, CancellationToken::new()).await;
        assert!(out.ok, "unexpected failure: {:?}", out);
        assert_eq!(out.summary, "Report ready");
        assert!(out.created_files.iter().any(|p| p.ends_with("report.html")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn worker_cancels_cleanly_on_barge_in_token() {
        let dir = std::env::temp_dir().join(format!("kv-worker-cancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cmd, args) = if cfg!(windows) {
            (
                "powershell".to_string(),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep 30".into(),
                ],
            )
        } else {
            ("sh".to_string(), vec!["-c".into(), "sleep 30".into()])
        };
        let cfg = WorkerConfig {
            cmd,
            args,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: 30,
            ..Default::default()
        };
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            cancel_bg.cancel();
        });
        let out = run_worker(&cfg, "long task", false, &kv, cancel).await;
        assert!(out.cancelled);
        assert!(!out.ok);
        assert!(out.elapsed_ms < 4000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_abort_drop_kills_process_group() {
        let dir = std::env::temp_dir().join(format!("kv-worker-abort-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > '{}' ; wait", pid_file.display());
        let cfg = WorkerConfig {
            cmd: "sh".to_string(),
            args: vec!["-c".into(), script],
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: 30,
            ..Default::default()
        };
        let handle = tokio::spawn(async move {
            let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
            run_worker(&cfg, "abort test", false, &kv, CancellationToken::new()).await
        });

        let mut child_pid: Option<i32> = None;
        for _ in 0..40 {
            if let Ok(txt) = std::fs::read_to_string(&pid_file) {
                if let Ok(p) = txt.trim().parse::<i32>() {
                    child_pid = Some(p);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let pid = child_pid.expect("grandchild pid should be written");
        handle.abort();
        let _ = handle.await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let alive = unsafe { posix_kill(pid, 0) == 0 };
        if alive {
            unsafe {
                posix_kill(pid, 9);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !alive,
            "grandchild pid {} should be killed when run_worker is dropped",
            pid
        );
    }

    #[tokio::test]
    async fn worker_respects_workdir_override_and_diffs_target_dir() {
        let base_dir =
            std::env::temp_dir().join(format!("kv-worker-base-{}", uuid::Uuid::new_v4()));
        let task_dir =
            std::env::temp_dir().join(format!("kv-worker-over-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base_dir).unwrap();
        std::fs::create_dir_all(&task_dir).unwrap();
        let (cmd, args) = if cfg!(windows) {
            (
                "powershell".to_string(),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Set-Content -Path summary.html -Value '<html>ok</html>'; Write-Output 'done'"
                        .into(),
                ],
            )
        } else {
            (
                "sh".to_string(),
                vec![
                    "-c".into(),
                    "printf '<html>ok</html>' > summary.html && echo done".into(),
                ],
            )
        };
        let cfg = WorkerConfig {
            cmd,
            args,
            workdir: Some(base_dir.to_string_lossy().into_owned()),
            timeout_sec: if cfg!(windows) { 45 } else { 15 },
            ..Default::default()
        };
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let out = run_worker_with_options(
            &cfg,
            "build summary",
            Some(task_dir.to_str().unwrap()),
            false,
            &kv,
            CancellationToken::new(),
            None,
        )
        .await;
        assert!(out.ok, "unexpected failure: {:?}", out);
        assert!(task_dir.join("summary.html").is_file());
        assert!(!base_dir.join("summary.html").exists());
        assert!(out
            .created_files
            .iter()
            .any(|p| p.ends_with("summary.html")));
        let _ = std::fs::remove_dir_all(&base_dir);
        let _ = std::fs::remove_dir_all(&task_dir);
    }

    #[tokio::test]
    async fn background_worker_manager_runs_nonblocking_and_notifies_on_completion() {
        let dir = std::env::temp_dir().join(format!("kv-bg-ok-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cmd, args) = if cfg!(windows) {
            (
                "powershell".to_string(),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep -Milliseconds 250; Set-Content -Path done.txt -Value 'ok'; Write-Output 'bg-ok'".into(),
                ],
            )
        } else {
            (
                "sh".to_string(),
                vec![
                    "-c".into(),
                    "sleep 0.25 && printf 'ok' > done.txt && echo bg-ok".into(),
                ],
            )
        };
        let cfg = WorkerConfig {
            cmd,
            args,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: if cfg!(windows) { 45 } else { 15 },
            ..Default::default()
        };
        let mgr = Arc::new(BackgroundWorkerManager::new());
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_c = seen.clone();
        mgr.set_completion_sink(Arc::new(move |ev| {
            seen_c
                .lock()
                .unwrap()
                .push(format!("{}:{}", ev.job_id, ev.outcome.ok));
        }))
        .await;

        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let t0 = Instant::now();
        let job = mgr
            .spawn_job(cfg, "generate done.txt".into(), None, false, kv)
            .await
            .expect("spawn_job should succeed");
        assert!(
            t0.elapsed() < Duration::from_millis(150),
            "spawn_job must return immediately without blocking"
        );
        assert_eq!(job.status, "running");
        assert_eq!(mgr.running_count().await, 1);

        let jobs = mgr
            .await_all(Duration::from_secs(if cfg!(windows) { 40 } else { 5 }))
            .await;
        assert_eq!(mgr.running_count().await, 0);
        assert!(jobs
            .iter()
            .any(|j| j.job_id == job.job_id && j.status == "completed"));
        assert!(seen
            .lock()
            .unwrap()
            .contains(&format!("{}:true", job.job_id)));
        let ctx = mgr.context_summary().await.unwrap_or_default();
        assert!(ctx.contains(&job.job_id), "ctx={ctx}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn background_worker_manager_cancels_running_job_cleanly() {
        let dir = std::env::temp_dir().join(format!("kv-bg-cancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cmd, args) = if cfg!(windows) {
            (
                "powershell".to_string(),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep 30".into(),
                ],
            )
        } else {
            ("sh".to_string(), vec!["-c".into(), "sleep 30".into()])
        };
        let cfg = WorkerConfig {
            cmd,
            args,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: 30,
            ..Default::default()
        };
        let mgr = Arc::new(BackgroundWorkerManager::new());
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let job = mgr
            .spawn_job(cfg, "long sleeper".into(), None, false, kv.clone())
            .await
            .expect("spawn_job should succeed");
        tokio::time::sleep(Duration::from_millis(120)).await;
        let cancelled = mgr.cancel_job(Some(&job.job_id), &kv).await;
        assert_eq!(cancelled, vec![job.job_id]);
        assert_eq!(mgr.running_count().await, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn background_worker_manager_targeted_cancel_preserves_sibling_job() {
        let dir = std::env::temp_dir().join(format!("kv-bg-sib-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (keep_cmd, keep_args, cancel_cmd, cancel_args) = if cfg!(windows) {
            (
                "powershell".to_string(),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep -Milliseconds 500; Set-Content -Path kept.txt -Value ok; # {prompt}"
                        .into(),
                ],
                "powershell".to_string(),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep 30; # {prompt}".into(),
                ],
            )
        } else {
            (
                "sh".to_string(),
                vec!["-c".into(), "sleep 0.5 && echo ok > kept.txt".into()],
                "sh".to_string(),
                vec!["-c".into(), "sleep 30".into()],
            )
        };
        let keep_cfg = WorkerConfig {
            cmd: keep_cmd,
            args: keep_args,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: if cfg!(windows) { 45 } else { 15 },
            ..Default::default()
        };
        let cancel_cfg = WorkerConfig {
            cmd: cancel_cmd,
            args: cancel_args,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: 30,
            ..Default::default()
        };
        let mgr = Arc::new(BackgroundWorkerManager::new());
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let j1 = mgr
            .spawn_job(keep_cfg, "keep sibling".into(), None, false, kv.clone())
            .await
            .expect("j1 spawn_job should succeed");
        let j2 = mgr
            .spawn_job(cancel_cfg, "cancel sleeper".into(), None, false, kv.clone())
            .await
            .expect("j2 spawn_job should succeed");
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(mgr.running_count().await, 2);
        let cancelled = mgr.cancel_job(Some(&j2.job_id), &kv).await;
        assert_eq!(cancelled, vec![j2.job_id.clone()]);
        assert_eq!(mgr.running_count().await, 1);
        let jobs = mgr
            .await_all(Duration::from_secs(if cfg!(windows) { 40 } else { 5 }))
            .await;
        assert!(jobs
            .iter()
            .any(|j| j.job_id == j1.job_id && j.status == "completed"));
        assert!(dir.join("kept.txt").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn background_worker_manager_serializes_single_gpu_queue_and_cancels_queued_fast() {
        let dir = std::env::temp_dir().join(format!("kv-bg-queue-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cmd, args1, args2) = if cfg!(windows) {
            (
                "powershell".to_string(),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep -Milliseconds 350; Set-Content -Path first.txt -Value ok; # {prompt}"
                        .into(),
                ],
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep 20; Set-Content -Path second.txt -Value bad; # {prompt}".into(),
                ],
            )
        } else {
            (
                "sh".to_string(),
                vec!["-c".into(), "sleep 0.35 && echo ok > first.txt".into()],
                vec!["-c".into(), "sleep 20 && echo bad > second.txt".into()],
            )
        };
        let cfg1 = WorkerConfig {
            cmd: cmd.clone(),
            args: args1,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: if cfg!(windows) { 45 } else { 15 },
            ..Default::default()
        };
        let cfg2 = WorkerConfig {
            cmd,
            args: args2,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: if cfg!(windows) { 45 } else { 15 },
            ..Default::default()
        };
        let mgr = Arc::new(BackgroundWorkerManager::with_concurrency(1));
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let j1 = mgr
            .spawn_job(cfg1, "first job".into(), None, false, kv.clone())
            .await
            .expect("j1 spawn_job should succeed");
        tokio::time::sleep(Duration::from_millis(60)).await;
        let j2 = mgr
            .spawn_job(cfg2, "queued obsolete job".into(), None, false, kv.clone())
            .await
            .expect("j2 spawn_job should succeed");
        assert_eq!(j1.status, "running");
        assert_eq!(j2.status, "queued");
        let t0 = Instant::now();
        let cancelled = mgr.cancel_job(Some(&j2.job_id), &kv).await;
        assert_eq!(cancelled, vec![j2.job_id.clone()]);
        assert!(t0.elapsed() < Duration::from_millis(300), "cancelling queued job must return fast");
        let jobs = mgr
            .await_all(Duration::from_secs(if cfg!(windows) { 40 } else { 5 }))
            .await;
        assert!(jobs.iter().any(|j| j.job_id == j1.job_id && j.status == "completed"));
        assert!(dir.join("first.txt").is_file());
        assert!(!dir.join("second.txt").exists(), "cancelled queued job must never execute");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn worker_rejects_nonexistent_workdir_override_fast() {
        let ghost = std::env::temp_dir().join(format!("kv-worker-ghost-{}", uuid::Uuid::new_v4()));
        let cfg = WorkerConfig {
            cmd: "sh".into(),
            args: vec!["-c".into(), "echo should-not-run".into()],
            workdir: None,
            timeout_sec: 15,
            ..Default::default()
        };
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let out = run_worker_with_options(
            &cfg,
            "test",
            Some(ghost.to_str().unwrap()),
            false,
            &kv,
            CancellationToken::new(),
            None,
        )
        .await;
        assert!(!out.ok);
        assert!(out.summary.contains("does not exist"));
        assert!(!ghost.exists(), "must not silently create mistyped workdir");
    }

    #[test]
    fn ndjson_stream_parser_tracks_live_stage_and_extracts_final_summary() {
        let prog = WorkerLiveProgress::new();
        let lines = vec![
            r#"{"type":"session","sessionId":"s1","cwd":"/tmp"}"#.to_string(),
            r#"{"type":"status","phase":"step_start","turn":1,"step":1}"#.to_string(),
            r#"{"type":"thinking","text":"Inspecting directory layout first."}"#.to_string(),
            r#"{"type":"tool_call","tool":"bash","input":{"command":"ls -la"}}"#.to_string(),
            r#"{"type":"tool_result","status":"completed","result":"a.py\nb.py\n"}"#.to_string(),
            r#"{"type":"text","text":"All done."}"#.to_string(),
            r#"{"type":"final","text":"Final verified summary"}"#.to_string(),
        ];
        let mut rendered = Vec::new();
        for l in &lines {
            if let Some(d) = parse_worker_stream_line(l, Some(&prog)) {
                rendered.push(d);
            }
        }
        assert!(rendered.iter().any(|s| s.contains("第 1 步")));
        assert!(rendered.iter().any(|s| s.contains("bash: ls -la")));
        assert!(rendered.iter().any(|s| s.contains("a.py")));
        let (_stage, steps) = prog.snapshot();
        assert_eq!(steps, vec!["bash: ls -la".to_string()]);
        assert_eq!(
            extract_worker_summary(&lines, &[]),
            "Final verified summary"
        );
    }

    #[test]
    fn open_workspace_file_blocks_executables_and_parent_traversal() {
        let dir = std::env::temp_dir().join(format!("kv-open-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("danger.sh");
        let exe = dir.join("payload.exe");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(&exe, b"MZ").unwrap();
        let cfg = WorkerConfig {
            cmd: "sh".into(),
            args: vec![],
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: 15,
            ..Default::default()
        };
        assert!(!open_workspace_file(Some(&cfg), "danger.sh"));
        assert!(!open_workspace_file(Some(&cfg), "payload.exe"));
        assert!(!open_workspace_file(Some(&cfg), script.to_str().unwrap()));
        assert!(!open_workspace_file(Some(&cfg), "../outside.md"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stall_watchdog_detects_silence_error_storm_loop_and_blind_spinner() {
        let policy = WorkerStallPolicy::default();
        let healthy = WorkerWatchdogSnapshot {
            silence_sec: 12,
            step_count: 6,
            tool_error_streak: 1,
            loop_tool: None,
            desktop_actions: 0,
            productive_actions: 0,
        };
        assert!(evaluate_worker_stall(policy, 60, &healthy, false).is_none());

        // 1. Output silence
        let silent = WorkerWatchdogSnapshot {
            silence_sec: 125,
            ..healthy.clone()
        };
        assert!(evaluate_worker_stall(policy, 130, &silent, false)
            .unwrap()
            .contains("125s"));

        // 2. Consecutive tool errors
        let err_storm = WorkerWatchdogSnapshot {
            tool_error_streak: 5,
            ..healthy.clone()
        };
        assert!(evaluate_worker_stall(policy, 40, &err_storm, false)
            .unwrap()
            .contains("连续 5 次"));

        // 3. Repetitive tool-call loop: distinct multi-line commands sharing a long
        // prefix must NOT collide, while truly identical calls DO trigger loop detection.
        let prog_distinct = WorkerLiveProgress::new();
        for i in 0..5 {
            let line = serde_json::json!({
                "type": "tool_call",
                "tool": "bash",
                "input": {
                    "command": format!(
                        "cd /tmp/work && python3 << 'EOF'\nimport numpy as np\nfrom PIL import Image\n# iteration {}\nprint({})\nEOF",
                        i, i
                    )
                }
            })
            .to_string();
            let _ = parse_worker_stream_line(&line, Some(&prog_distinct));
        }
        let distinct_snap = prog_distinct.watchdog_snapshot(policy.loop_repeat_threshold);
        assert!(
            distinct_snap.loop_tool.is_none(),
            "distinct scripts sharing an 84-char prefix must not false-trigger loop watchdog"
        );

        let prog = WorkerLiveProgress::new();
        for _ in 0..4 {
            prog.note_tool_call("same-hash-1".into(), "bash: ls /missing".into());
        }
        let loop_snap = prog.watchdog_snapshot(policy.loop_repeat_threshold);
        assert!(evaluate_worker_stall(policy, 35, &loop_snap, false)
            .unwrap()
            .contains("死循环"));

        // 4. Blind no-progress spinner vs active desktop, visual/write, or file progress
        let blind = WorkerWatchdogSnapshot {
            silence_sec: 5,
            step_count: 13,
            tool_error_streak: 0,
            loop_tool: None,
            desktop_actions: 0,
            productive_actions: 0,
        };
        assert!(evaluate_worker_stall(policy, 250, &blind, false)
            .unwrap()
            .contains("13 步"));
        // Real file, desktop MCP, or productive visual/write progress keeps the job alive!
        assert!(evaluate_worker_stall(policy, 250, &blind, true).is_none());
        let with_desktop = WorkerWatchdogSnapshot {
            desktop_actions: 2,
            ..blind.clone()
        };
        assert!(evaluate_worker_stall(policy, 250, &with_desktop, false).is_none());
        let with_productive = WorkerWatchdogSnapshot {
            productive_actions: 3,
            ..blind
        };
        assert!(evaluate_worker_stall(policy, 250, &with_productive, false).is_none());
    }

    #[tokio::test]
    async fn spawn_job_fails_synchronously_on_invalid_command_or_unreadable_workdir() {
        let dir = std::env::temp_dir().join(format!("kv-bg-preflight-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = Arc::new(BackgroundWorkerManager::new());
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);

        // 1. Non-existent path-like command fails synchronously before registering any running job
        let missing_cmd = dir.join("does_not_exist_worker");
        let cfg_missing = WorkerConfig {
            cmd: missing_cmd.to_string_lossy().into_owned(),
            args: vec!["{prompt}".into()],
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: 15,
            ..Default::default()
        };
        let err = mgr
            .spawn_job(cfg_missing, "test".into(), None, false, kv.clone())
            .await
            .expect_err("missing worker binary must fail synchronously");
        assert!(err.contains("resolved="), "err={}", err);
        assert!(err.contains("workdir="), "err={}", err);
        assert_eq!(mgr.running_count().await, 0);

        // 2. On Unix, non-executable script and non-enterable 0o000 workdir fail synchronously
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.join("no_exec.sh");
            std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();
            let cfg_noexec = WorkerConfig {
                cmd: script.to_string_lossy().into_owned(),
                args: vec!["{prompt}".into()],
                workdir: Some(dir.to_string_lossy().into_owned()),
                timeout_sec: 15,
                ..Default::default()
            };
            let err_noexec = mgr
                .spawn_job(cfg_noexec, "test".into(), None, false, kv.clone())
                .await
                .expect_err("non-executable script must fail synchronously");
            assert!(err_noexec.contains("not executable"), "err={}", err_noexec);

            let locked = dir.join("locked_dir");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            // Skip permission assertion if running as root where mode 000 is still readable
            if std::fs::read_dir(&locked).is_err() {
                let cfg_ok = WorkerConfig {
                    cmd: "sh".into(),
                    args: vec!["-c".into(), "echo hi".into()],
                    workdir: Some(dir.to_string_lossy().into_owned()),
                    timeout_sec: 15,
                    ..Default::default()
                };
                let err_dir = mgr
                    .spawn_job(
                        cfg_ok,
                        "test".into(),
                        Some(locked.to_string_lossy().into_owned()),
                        false,
                        kv.clone(),
                    )
                    .await
                    .expect_err("unreadable workdir must fail synchronously");
                assert!(err_dir.contains("not accessible"), "err={}", err_dir);
                assert_eq!(mgr.running_count().await, 0);
            }
            let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn worker_stdin_transport_and_claude_adapter_capture_session_and_loop_watchdog() {
        let dir = std::env::temp_dir().join(format!("kv-worker-stdin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cmd, args) = if cfg!(windows) {
            (
                "powershell".to_string(),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "$p = [Console]::In.ReadToEnd(); Set-Content -Path prompt_echo.txt -Value $p; Write-Output '{\"type\":\"system\",\"session_id\":\"cc-e2e-1\"}'; Write-Output '{\"type\":\"result\",\"result\":\"Stdin prompt received\",\"session_id\":\"cc-e2e-1\"}'".into(),
                ],
            )
        } else {
            (
                "sh".to_string(),
                vec![
                    "-c".into(),
                    "cat > prompt_echo.txt && printf '{\"type\":\"system\",\"session_id\":\"cc-e2e-1\"}\\n{\"type\":\"result\",\"result\":\"Stdin prompt received\",\"session_id\":\"cc-e2e-1\"}\\n'".into(),
                ],
            )
        };
        let cfg = WorkerConfig {
            cmd,
            args,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: if cfg!(windows) { 45 } else { 15 },
            adapter: WorkerAdapterKind::ClaudeCode,
            prompt_transport: crate::types::WorkerPromptTransport::Stdin,
            enable_mcp_bridge: Some(false),
            ..Default::default()
        };
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let out = run_worker(
            &cfg,
            "Line 1\nLine 2 with special chars \"'&|",
            false,
            &kv,
            CancellationToken::new(),
        )
        .await;
        assert!(out.ok, "unexpected failure: {:?}", out);
        assert_eq!(out.session_id.as_deref(), Some("cc-e2e-1"));
        assert_eq!(out.summary, "Stdin prompt received");
        let echoed = std::fs::read_to_string(dir.join("prompt_echo.txt")).unwrap();
        assert!(echoed.contains("Line 2 with special chars"));

        // Verify SHA-256 loop detection works identically across Claude Code & Codex streams
        let prog = WorkerLiveProgress::new();
        let claude = adapter_for_kind(WorkerAdapterKind::ClaudeCode);
        for _ in 0..4 {
            let evs = claude.parse_stream_line(
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"ls /missing"}}]}}"#,
            );
            let _ = apply_worker_events(&evs, Some(&prog), None);
        }
        let snap = prog.watchdog_snapshot(4);
        assert!(snap.loop_tool.is_some(), "Claude Code repeated tool_use must trigger loop watchdog");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_files_ignores_browser_profiles_caches_and_journals() {
        let dir = std::env::temp_dir().join(format!("kv-worker-snap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Simulate a sibling temporary browser profile writing SQLite/cache files in workdir
        let prof_default = dir.join("temp_browser_profile").join("Default");
        let prof_ext = dir.join("temp_browser_profile").join("extensions_crx_cache");
        std::fs::create_dir_all(&prof_default).unwrap();
        std::fs::create_dir_all(&prof_ext).unwrap();
        std::fs::write(prof_default.join("Preferences"), "{}").unwrap();
        std::fs::write(prof_default.join("History"), "sqlite").unwrap();
        std::fs::write(prof_default.join("History-journal"), "j").unwrap();
        std::fs::write(prof_ext.join("metadata.json"), "{}").unwrap();

        // Also simulate SQLite WAL/journal, lock, and __pycache__ noise in root
        std::fs::write(dir.join("app.db-wal"), "wal").unwrap();
        std::fs::write(dir.join("draft.md.tmp"), "tmp").unwrap();
        std::fs::create_dir_all(dir.join("__pycache__")).unwrap();
        std::fs::write(dir.join("__pycache__").join("mod.cpython-312.pyc"), "pyc").unwrap();

        // Genuine deliverable files must still be captured
        std::fs::write(dir.join("rebuttal_sent.md"), "# Rebuttal\nQ1: 90.4\n").unwrap();
        std::fs::create_dir_all(dir.join("out")).unwrap();
        std::fs::write(dir.join("out").join("report.html"), "<h1>OK</h1>").unwrap();

        let snap = snapshot_files(&dir, 3);
        let names: Vec<String> = snap
            .keys()
            .map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        assert!(
            names.iter().any(|n| n == "rebuttal_sent.md"),
            "deliverable missing: {:?}",
            names
        );
        assert!(
            names.iter().any(|n| n == "out/report.html"),
            "nested deliverable missing: {:?}",
            names
        );
        assert!(
            !names.iter().any(|n| n.contains("temp_browser_profile")),
            "browser profile noise leaked into snapshot: {:?}",
            names
        );
        assert!(
            !names.iter().any(|n| n.ends_with("-wal") || n.ends_with(".tmp") || n.contains("__pycache__")),
            "transient journal/cache noise leaked into snapshot: {:?}",
            names
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watchdog_touch_activity_resets_silence_while_yielding_to_foreground() {
        let progress = WorkerLiveProgress::new();
        let policy = WorkerStallPolicy {
            silence_sec: 120,
            ..Default::default()
        };
        let yielding_snap = progress.watchdog_snapshot(policy.loop_repeat_threshold);
        assert!(
            evaluate_worker_stall(policy, 130, &yielding_snap, false).is_none(),
            "fresh activity touch during foreground yield must not trigger silence stall"
        );
        let stale_snap = WorkerWatchdogSnapshot {
            silence_sec: 121,
            ..yielding_snap
        };
        assert!(
            evaluate_worker_stall(policy, 130, &stale_snap, false).is_some(),
            "true silence without foreground activity must still trip stall watchdog"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn persistent_worker_session_resumes_across_turns_restarts_and_recovers_stale_id() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("kv-persist-sess-{}", uuid::Uuid::new_v4()));
        let dir_a = root.join("proj_a");
        let dir_b = root.join("proj_b");
        let store_path = root.join("worker-sessions.json");
        let script = root.join("dsh-mock");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        // Mock DSH-compatible CLI that:
        // - stores each session's history in `$PWD/.mock_<sid>.log`
        // - rejects unknown `--session-id` with exact DSH adoption error
        // - emits `{"type":"session","sessionId":"..."}` and `{"type":"final",...}`
        let mock_sh = r#"#!/usr/bin/env sh
set -eu
SID=""
while [ $# -gt 0 ]; do
  case "$1" in
    --json) shift ;;
    --session-id) SID="$2"; shift 2 ;;
    *) PROMPT="$1"; shift ;;
  esac
done
if [ -n "$SID" ]; then
  if [ ! -f ".mock_${SID}.log" ]; then
    echo "dsh: session \"${SID}\" not found in \"$(pwd)\"" >&2
    printf '{"type":"error","message":"session \"%s\" not found"}\n' "$SID"
    exit 1
  fi
else
  SID="session-$(date +%s)-$$"
  : > ".mock_${SID}.log"
fi
printf '%s\n' "$PROMPT" >> ".mock_${SID}.log"
LINES=$(wc -l < ".mock_${SID}.log" | tr -d ' ')
printf '{"type":"session","sessionId":"%s","cwd":"%s"}\n' "$SID" "$(pwd)"
printf '{"type":"final","sessionId":"%s","reason":"stop","text":"sid=%s lines=%s"}\n' "$SID" "$SID" "$LINES"
"#;
        std::fs::write(&script, mock_sh).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let cfg = WorkerConfig {
            cmd: script.to_string_lossy().into_owned(),
            args: vec!["{prompt}".into()],
            workdir: Some(dir_a.to_string_lossy().into_owned()),
            timeout_sec: 15,
            adapter: WorkerAdapterKind::Dsh,
            ..Default::default()
        };
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);

        // Attach SessionMemory to verify short->long handoff and sync outcome writeback
        let mem = Arc::new(Mutex::new(SessionMemory::new()));
        {
            let mut m = mem.lock().await;
            let t = m.next_turn_id();
            m.observe_path(
                "/tmp/brief.md",
                EntityKind::File,
                Some("Editor"),
                EntityStatus::Active,
                t,
            );
        }

        // Turn 1: fresh session created & persisted
        let mgr1 = Arc::new(BackgroundWorkerManager::with_session_store_path(
            1,
            Some(store_path.clone()),
        ));
        mgr1.set_session_memory(Arc::clone(&mem));
        let out1 = mgr1
            .run_sync_job(&cfg, "remember code ALPHA-7", None, false, false, &kv, CancellationToken::new(), None)
            .await;
        assert!(out1.ok, "turn 1 failed: {:?}", out1);
        assert!(!out1.resumed_session);
        let sid1 = out1.session_id.clone().expect("turn 1 should emit session_id");
        assert!(store_path.is_file(), "session store file should be persisted");

        // Verify outbound desktop handoff landed inside the worker's prompt log
        let log1 = std::fs::read_to_string(dir_a.join(format!(".mock_{}.log", sid1))).unwrap();
        assert!(
            log1.contains("/tmp/brief.md"),
            "short-term desktop context should be handed off to worker: {}",
            log1
        );

        // Turn 2 on a brand-new manager (simulating KV-Dive process restart): resumes sid1!
        let mgr2 = Arc::new(BackgroundWorkerManager::with_session_store_path(
            1,
            Some(store_path.clone()),
        ));
        let out2 = mgr2
            .run_sync_job(&cfg, "follow up question", None, false, false, &kv, CancellationToken::new(), None)
            .await;
        assert!(out2.ok, "turn 2 failed: {:?}", out2);
        assert!(out2.resumed_session, "turn 2 must resume persisted session after restart");
        assert_eq!(out2.session_id.as_deref(), Some(sid1.as_str()));
        assert!(!out2.stale_session_reset);
        let ctx_line = mgr2.context_summary_for(Some(&cfg)).await.unwrap_or_default();
        assert!(
            ctx_line.contains("Persistent slow-brain sessions"),
            "context_summary_for should advertise persisted session: {}",
            ctx_line
        );

        // Workdir B must NOT reuse Workdir A's session ID
        let out_b = mgr2
            .run_sync_job(
                &cfg,
                "other project",
                Some(dir_b.to_string_lossy().as_ref()),
                false,
                false,
                &kv,
                CancellationToken::new(),
                None,
            )
            .await;
        assert!(out_b.ok, "workdir B failed: {:?}", out_b);
        assert!(!out_b.resumed_session);
        assert_ne!(out_b.session_id.as_deref(), Some(sid1.as_str()));

        // Delete sid1's backing log to simulate stale/deleted session -> automatic fallback & reset!
        std::fs::remove_file(dir_a.join(format!(".mock_{}.log", sid1))).unwrap();
        let out3 = mgr2
            .run_sync_job(&cfg, "after deleted session", None, false, false, &kv, CancellationToken::new(), None)
            .await;
        assert!(out3.ok, "stale session fallback failed: {:?}", out3);
        assert!(out3.stale_session_reset, "must flag stale_session_reset on recovery");
        assert!(!out3.resumed_session);
        let sid3 = out3.session_id.clone().expect("fresh session_id after reset");
        assert_ne!(sid3, sid1);

        // Explicit new_session=true starts fresh and replaces persisted ID
        let out4 = mgr2
            .run_sync_job(&cfg, "brand new topic", None, false, true, &kv, CancellationToken::new(), None)
            .await;
        assert!(out4.ok, "new_session=true failed: {:?}", out4);
        assert!(!out4.resumed_session);
        assert_ne!(out4.session_id.as_deref(), Some(sid3.as_str()));

        // Reset API clears persisted sessions cleanly
        assert!(mgr2.reset_persisted_sessions(None) >= 2);
        assert!(mgr2.list_persisted_sessions().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slow_brain_conformance_all_five_first_class_adapters_sync_and_async() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("kv-conformance-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        // Single Python mock harness simulating the exact wire protocol, flag syntax,
        // prompt transport, and stale-session error format of all 5 first-class CLIs.
        let py_driver = root.join("harness_mock.py");
        let mock_py = r#"#!/usr/bin/env python3
import json, os, sys, time, uuid

mode = os.environ["MOCK_HARNESS"]
args = sys.argv[1:]
sid = None
prompt = ""

if mode == "dsh":
    i = 0
    while i < len(args):
        if args[i] == "--session-id":
            sid = args[i + 1]; i += 2
        elif args[i] == "--json":
            i += 1
        else:
            prompt = args[i]; i += 1
elif mode == "claude-code":
    assert "-p" in args and "--output-format" in args and "stream-json" in args, f"bad claude args: {args}"
    if "--resume" in args:
        sid = args[args.index("--resume") + 1]
    if "--mcp-config" in args:
        mcp_p = args[args.index("--mcp-config") + 1]
        assert os.path.isfile(mcp_p), f"missing temp mcp config: {mcp_p}"
    prompt = sys.stdin.read()
elif mode == "codex":
    assert args[0] == "exec" and "--json" in args and "--skip-git-repo-check" in args, f"bad codex args: {args}"
    if len(args) > 2 and args[1] == "resume":
        sid = args[2]
    prompt = sys.stdin.read()
elif mode == "antigravity":
    assert "--output-format" in args and "stream-json" in args and "--print" in args, f"bad agy args: {args}"
    p_idx = args.index("--print")
    if "--resume" in args:
        r_idx = args.index("--resume")
        assert r_idx < p_idx, f"--resume must come before --print: {args}"
        sid = args[r_idx + 1]
    overlay = os.path.join(os.getcwd(), ".agents", "mcp_config.json")
    assert os.path.isfile(overlay), f"missing dynamic antigravity overlay: {overlay}"
    ov_data = json.load(open(overlay))
    assert ov_data["mcpServers"]["kvdive"]["serverUrl"] == "http://127.0.0.1:18201/mcp"
    prompt = args[p_idx + 1]
elif mode == "opencode":
    assert args[0] == "run" and "--format" in args and "json" in args, f"bad opencode args: {args}"
    if "--session" in args:
        sid = args[args.index("--session") + 1]
    oc_cfg = os.environ.get("OPENCODE_CONFIG", "")
    assert oc_cfg and os.path.isfile(oc_cfg), f"missing OPENCODE_CONFIG file: {oc_cfg}"
    oc_data = json.load(open(oc_cfg))
    assert oc_data["mcp"]["servers"]["kvdive"]["type"] == "remote"
    assert oc_data["mcp"]["servers"]["kvdive"]["url"] == "http://127.0.0.1:18201/mcp"
    prompt = args[-1]

if "SLEEP_SHORT" in prompt:
    time.sleep(0.25)

cwd = os.getcwd()
if sid:
    path = os.path.join(cwd, f".sess_{mode}_{sid}.json")
    if not os.path.isfile(path):
        if mode == "antigravity":
            msg = f'conversation "{sid}" not found'
            sys.stderr.write(f"error: {msg}\n")
            print(json.dumps({"event": "result", "result": {"conversation_id": sid, "status": "ERROR", "response": "", "error": msg}}))
        elif mode == "codex":
            sys.stderr.write(f"thread not found: {sid}\n")
        elif mode == "claude-code":
            sys.stderr.write(f"No conversation found with session ID: {sid}\n")
        else:
            sys.stderr.write(f'session "{sid}" not found\n')
        sys.exit(1)
    hist = json.load(open(path))
else:
    sid = f"{mode}-{uuid.uuid4().hex[:10]}"
    path = os.path.join(cwd, f".sess_{mode}_{sid}.json")
    hist = []

hist.append(prompt)
json.dump(hist, open(path, "w"))
recalled = "YES_RECALL" if any("SECRET_TOKEN_42" in h for h in hist[:-1]) else "NO_RECALL"
saw_handoff = "YES_HANDOFF" if "/tmp/desktop_ctx.xlsx" in prompt else "NO_HANDOFF"
reply = f"mode={mode} sid={sid} turns={len(hist)} recall={recalled} handoff={saw_handoff}"

if mode == "dsh":
    print(json.dumps({"type": "session", "sessionId": sid, "cwd": cwd}))
    print(json.dumps({"type": "final", "sessionId": sid, "reason": "stop", "text": reply}))
elif mode == "claude-code":
    print(json.dumps({"type": "system", "subtype": "init", "session_id": sid}))
    print(json.dumps({"type": "system", "subtype": "thinking_tokens", "estimated_tokens": 5, "session_id": sid}))
    print(json.dumps({"type": "result", "subtype": "success", "is_error": False, "result": reply, "session_id": sid}))
elif mode == "codex":
    print(json.dumps({"type": "thread.started", "thread_id": sid}))
    print(json.dumps({"type": "item.completed", "item": {"id": "m1", "type": "agent_message", "text": reply}}))
    print(json.dumps({"type": "turn.completed", "usage": {"input_tokens": 50, "cached_input_tokens": 20, "output_tokens": 10}}))
elif mode == "antigravity":
    print(json.dumps({"event": "init", "conversation_id": sid, "init": {"cwd": cwd}}))
    print(json.dumps({"event": "step_update", "step_update": {"conversation_id": sid, "step_index": 1, "state": "DONE", "step_type": "agent_response", "text_delta": reply}}))
    print(json.dumps({"event": "result", "result": {"conversation_id": sid, "status": "SUCCESS", "response": reply}}))
elif mode == "opencode":
    print(json.dumps({"type": "step_start", "sessionID": sid}))
    print(json.dumps({"type": "text", "sessionID": sid, "part": {"text": reply}}))
    print(json.dumps({"type": "step_finish", "sessionID": sid, "part": {"tokens": {"input": 40, "output": 8}}}))
"#;
        std::fs::write(&py_driver, mock_py).unwrap();
        let mut perms = std::fs::metadata(&py_driver).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&py_driver, perms).unwrap();

        let adapters = [
            (WorkerAdapterKind::Dsh, "dsh"),
            (WorkerAdapterKind::ClaudeCode, "claude-code"),
            (WorkerAdapterKind::Codex, "codex"),
            (WorkerAdapterKind::Antigravity, "antigravity"),
            (WorkerAdapterKind::OpenCode, "opencode"),
        ];
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);

        for (kind, mode_name) in adapters {
            let dir_a = root.join(format!("{}_a", mode_name));
            let dir_b = root.join(format!("{}_b", mode_name));
            let store_path = root.join(format!("{}_sessions.json", mode_name));
            std::fs::create_dir_all(&dir_a).unwrap();
            std::fs::create_dir_all(&dir_b).unwrap();

            let mut env = HashMap::new();
            env.insert("MOCK_HARNESS".into(), mode_name.into());
            let mut cfg = crate::planner::worker_adapter::worker_preset_config(
                kind,
                Some(py_driver.to_string_lossy().as_ref()),
            );
            cfg.workdir = Some(dir_a.to_string_lossy().into_owned());
            cfg.timeout_sec = 20;
            cfg.env = env;

            let mem = Arc::new(Mutex::new(SessionMemory::new()));
            {
                let mut m = mem.lock().await;
                let t = m.next_turn_id();
                m.observe_path(
                    "/tmp/desktop_ctx.xlsx",
                    EntityKind::File,
                    Some("Calc"),
                    EntityStatus::Active,
                    t,
                );
            }

            // 1. Turn 1 fresh + outbound ContextHandoff
            let mgr1 = Arc::new(BackgroundWorkerManager::with_session_store_path(
                1,
                Some(store_path.clone()),
            ));
            mgr1.set_session_memory(Arc::clone(&mem));
            mgr1.set_mcp_bridge(Some(("http://127.0.0.1:18201/mcp".into(), "tok-test".into())))
                .await;
            let o1 = mgr1
                .run_sync_job(
                    &cfg,
                    "remember SECRET_TOKEN_42",
                    None,
                    false,
                    false,
                    &kv,
                    CancellationToken::new(),
                    None,
                )
                .await;
            assert!(o1.ok, "[{}] turn 1 failed: {:?}", mode_name, o1);
            assert!(!o1.resumed_session, "[{}] turn 1 must be fresh", mode_name);
            assert!(
                o1.summary.contains("handoff=YES_HANDOFF"),
                "[{}] missing desktop handoff: {}",
                mode_name,
                o1.summary
            );
            let sid1 = o1
                .session_id
                .clone()
                .unwrap_or_else(|| panic!("[{}] missing session_id on turn 1", mode_name));

            // 2. Turn 2 across process restart -> exact resume + recall
            let mgr2 = Arc::new(BackgroundWorkerManager::with_session_store_path(
                1,
                Some(store_path.clone()),
            ));
            mgr2.set_mcp_bridge(Some(("http://127.0.0.1:18201/mcp".into(), "tok-test".into())))
                .await;
            let o2 = mgr2
                .run_sync_job(
                    &cfg,
                    "recall secret",
                    None,
                    false,
                    false,
                    &kv,
                    CancellationToken::new(),
                    None,
                )
                .await;
            assert!(o2.ok, "[{}] turn 2 failed: {:?}", mode_name, o2);
            assert!(o2.resumed_session, "[{}] turn 2 must resume", mode_name);
            assert_eq!(o2.session_id.as_deref(), Some(sid1.as_str()));
            assert!(
                o2.summary.contains("turns=2") && o2.summary.contains("recall=YES_RECALL"),
                "[{}] turn 2 did not recall turn 1: {}",
                mode_name,
                o2.summary
            );

            // 3. Async queued Job 1 (new_session=true) -> queued Job 2 resumes Job 1's fresh session!
            let j1 = mgr2
                .spawn_job_with_options(
                    cfg.clone(),
                    "SLEEP_SHORT remember SECRET_TOKEN_42 async".into(),
                    None,
                    false,
                    true,
                    kv.clone(),
                )
                .await
                .unwrap();
            assert_eq!(j1.status, "running");
            let j2 = mgr2
                .spawn_job_with_options(
                    cfg.clone(),
                    "async followup recall".into(),
                    None,
                    false,
                    false,
                    kv.clone(),
                )
                .await
                .unwrap();
            assert_eq!(j2.status, "queued");
            let done_jobs = mgr2.await_all(Duration::from_secs(10)).await;
            let j1_done = done_jobs.iter().find(|j| j.job_id == j1.job_id).unwrap();
            let j2_done = done_jobs.iter().find(|j| j.job_id == j2.job_id).unwrap();
            assert_eq!(j1_done.status, "completed", "[{}] async j1: {:?}", mode_name, j1_done);
            assert_eq!(j2_done.status, "completed", "[{}] async j2: {:?}", mode_name, j2_done);
            assert!(j2_done.resumed_session, "[{}] queued j2 must resume j1", mode_name);
            assert_eq!(j2_done.session_id, j1_done.session_id);
            assert!(
                j2_done.summary.contains("recall=YES_RECALL"),
                "[{}] queued j2 did not recall j1: {}",
                mode_name,
                j2_done.summary
            );
            let async_sid = j1_done.session_id.clone().unwrap();

            // 4. Stale/deleted session recovery
            std::fs::remove_file(dir_a.join(format!(".sess_{}_{}.json", mode_name, async_sid)))
                .unwrap();
            let o_rec = mgr2
                .run_sync_job(
                    &cfg,
                    "after deletion",
                    None,
                    false,
                    false,
                    &kv,
                    CancellationToken::new(),
                    None,
                )
                .await;
            assert!(o_rec.ok, "[{}] stale recovery failed: {:?}", mode_name, o_rec);
            assert!(
                o_rec.stale_session_reset,
                "[{}] must flag stale_session_reset",
                mode_name
            );
            assert_ne!(o_rec.session_id.as_deref(), Some(async_sid.as_str()));

            // 5. Cross-workdir isolation + targeted reset
            let o_b = mgr2
                .run_sync_job(
                    &cfg,
                    "other dir",
                    Some(dir_b.to_string_lossy().as_ref()),
                    false,
                    false,
                    &kv,
                    CancellationToken::new(),
                    None,
                )
                .await;
            assert!(o_b.ok && !o_b.resumed_session);
            assert_eq!(
                mgr2.reset_persisted_sessions(Some(dir_a.to_string_lossy().as_ref())),
                1
            );
            assert_eq!(mgr2.list_persisted_sessions().len(), 1);
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
