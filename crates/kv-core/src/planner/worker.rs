//! Pluggable slow-brain CLI agent delegation with process-group full-duplex cancellation,
//! workspace artifact diffing, and automatic browser preview for generated HTML/reports.

use crate::types::WorkerConfig;
use kv_client::KvMemClient;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerOutcome {
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub timed_out: bool,
    pub elapsed_ms: u64,
    pub workdir: String,
    pub summary: String,
    pub created_files: Vec<String>,
    pub opened_file: Option<String>,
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
    cancel: CancellationToken,
    handle: Option<tokio::task::JoinHandle<()>>,
}

struct CompletedJobEntry {
    info: BackgroundJobInfo,
    finished_at: Instant,
}

/// Manages non-blocking background slow-brain worker jobs so KV-Dive's fast
/// voice/GUI brain returns in ~1s while heavy office/coding pipelines run asynchronously.
pub struct BackgroundWorkerManager {
    next_id: AtomicU64,
    running: Mutex<HashMap<String, RunningJob>>,
    recent: Mutex<VecDeque<CompletedJobEntry>>,
    completion_sink: Mutex<Option<WorkerCompletionSink>>,
}

impl Default for BackgroundWorkerManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundWorkerManager {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            running: Mutex::new(HashMap::new()),
            recent: Mutex::new(VecDeque::new()),
            completion_sink: Mutex::new(None),
        }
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
    ) -> BackgroundJobInfo {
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
        let resolved_dir = workdir_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(expand_path)
            .unwrap_or_else(|| resolve_workdir(&cfg))
            .to_string_lossy()
            .into_owned();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let mgr = Arc::clone(self);
        let job_id_bg = job_id.clone();
        let preview_bg = preview.clone();
        let dir_bg = resolved_dir.clone();

        {
            let mut map = self.running.lock().await;
            map.insert(
                job_id.clone(),
                RunningJob {
                    job_id: job_id.clone(),
                    task_preview: preview.clone(),
                    workdir: resolved_dir.clone(),
                    started_at: Instant::now(),
                    cancel,
                    handle: None,
                },
            );
        }

        let handle = tokio::spawn(async move {
            let outcome = run_worker_with_options(
                &cfg,
                &task,
                workdir_override.as_deref(),
                open_output,
                &kv,
                cancel_run,
                None,
            )
            .await;
            let status = if outcome.cancelled {
                "cancelled"
            } else if outcome.timed_out {
                "timed_out"
            } else if outcome.ok {
                "completed"
            } else {
                "failed"
            }
            .to_string();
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

        BackgroundJobInfo {
            job_id,
            task_preview: preview,
            workdir: resolved_dir,
            status: "running".into(),
            elapsed_ms: 0,
            created_files: vec![],
            opened_file: None,
            summary: String::new(),
        }
    }

    pub async fn list_jobs(&self) -> Vec<BackgroundJobInfo> {
        let mut out = Vec::new();
        {
            let map = self.running.lock().await;
            let mut running_vec: Vec<&RunningJob> = map.values().collect();
            running_vec.sort_by_key(|a| a.started_at);
            for j in running_vec {
                out.push(BackgroundJobInfo {
                    job_id: j.job_id.clone(),
                    task_preview: j.task_preview.clone(),
                    workdir: j.workdir.clone(),
                    status: "running".into(),
                    elapsed_ms: j.started_at.elapsed().as_millis() as u64,
                    created_files: vec![],
                    opened_file: None,
                    summary: String::new(),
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

    /// Concise 1-line summary injected into `[Desktop context]` so the fast brain knows
    /// about active or recently completed background jobs without polling tools.
    pub async fn context_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        {
            let map = self.running.lock().await;
            for j in map.values() {
                parts.push(format!(
                    "[{} running {}s in {}: \"{}\"]",
                    j.job_id,
                    j.started_at.elapsed().as_secs(),
                    j.workdir,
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
        if parts.is_empty() {
            None
        } else {
            Some(format!("Background worker jobs: {}", parts.join(" | ")))
        }
    }

    pub async fn cancel_job(&self, job_id: Option<&str>, kv: &KvMemClient) -> Vec<String> {
        let mut cancelled_ids = Vec::new();
        let mut handles = Vec::new();
        let remaining_running;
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
            remaining_running = map.len();
        }
        if !cancelled_ids.is_empty() {
            // Only broadcast global server interrupt when no sibling background jobs remain;
            // killing the targeted job's process group closes only its own HTTP socket cleanly.
            if remaining_running == 0 {
                let _ = kv.interrupt_server("all", "bg_worker_cancel").await;
            }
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
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.starts_with('.') || name == "node_modules" || name == "target" {
                    continue;
                }
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push((path, depth + 1));
            } else if meta.is_file() {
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

/// Extract a clean human-readable summary from either JSON/NDJSON or plain-text worker output.
pub fn extract_worker_summary(stdout_lines: &[String], stderr_lines: &[String]) -> String {
    // Check from the last stdout line backwards for structured JSON result payloads
    for line in stdout_lines.iter().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            for key in ["result", "text", "content", "output", "message", "final"] {
                if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                    let s = s.trim();
                    if !s.is_empty() {
                        return s.chars().take(2400).collect();
                    }
                }
            }
            if let Some(s) = v
                .pointer("/response/text")
                .or_else(|| v.pointer("/data/text"))
                .and_then(|x| x.as_str())
            {
                let s = s.trim();
                if !s.is_empty() {
                    return s.chars().take(2400).collect();
                }
            }
        }
    }
    let joined_out: String = stdout_lines
        .iter()
        .map(|s| s.trim_end())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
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
    let t0 = Instant::now();
    let explicit_override = workdir_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_path);
    let workdir = if let Some(dir) = explicit_override {
        if !dir.is_dir() {
            return WorkerOutcome {
                ok: false,
                exit_code: None,
                cancelled: false,
                timed_out: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                workdir: dir.to_string_lossy().into_owned(),
                summary: format!(
                    "error: requested workdir '{}' does not exist; verify the exact directory path before calling delegate_worker",
                    dir.display()
                ),
                created_files: vec![],
                opened_file: None,
            };
        }
        dir
    } else {
        let default_dir = resolve_workdir(cfg);
        if let Err(e) = std::fs::create_dir_all(&default_dir) {
            return WorkerOutcome {
                ok: false,
                exit_code: None,
                cancelled: false,
                timed_out: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                workdir: default_dir.to_string_lossy().into_owned(),
                summary: format!("Failed to prepare workspace {}: {}", default_dir.display(), e),
                created_files: vec![],
                opened_file: None,
            };
        }
        default_dir
    };

    let before = snapshot_files(&workdir, 3);
    let workdir_str = workdir.to_string_lossy().into_owned();

    let mut had_prompt_placeholder = false;
    let mut resolved_args = Vec::with_capacity(cfg.args.len() + 1);
    for arg in &cfg.args {
        if arg.contains("{prompt}") {
            had_prompt_placeholder = true;
        }
        resolved_args.push(
            arg.replace("{prompt}", task)
                .replace("{workdir}", &workdir_str),
        );
    }
    if !had_prompt_placeholder {
        resolved_args.push(task.to_string());
    }

    let cmd_path = expand_path(&cfg.cmd);
    let mut cmd = Command::new(if cfg.cmd.starts_with("~/") || cfg.cmd.starts_with("~\\") {
        cmd_path.as_os_str().to_os_string()
    } else {
        std::ffi::OsString::from(&cfg.cmd)
    });
    cmd.args(&resolved_args)
        .current_dir(&workdir)
        .envs(&cfg.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return WorkerOutcome {
                ok: false,
                exit_code: None,
                cancelled: false,
                timed_out: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                workdir: workdir_str,
                summary: format!("Failed to spawn worker '{}': {}", cfg.cmd, e),
                created_files: vec![],
                opened_file: None,
            };
        }
    };
    let mut pg_guard = PgKillGuard(child.id());

    let out_task = child.stdout.take().map(|out| {
        tokio::spawn(async move {
            let mut lines = Vec::new();
            let mut reader = BufReader::new(out).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if lines.len() >= 400 {
                    lines.remove(0);
                }
                lines.push(line);
            }
            lines
        })
    });
    let err_task = child.stderr.take().map(|err| {
        tokio::spawn(async move {
            let mut lines = Vec::new();
            let mut reader = BufReader::new(err).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if lines.len() >= 200 {
                    lines.remove(0);
                }
                lines.push(line);
            }
            lines
        })
    });

    let timeout = Duration::from_secs(cfg.timeout_sec.clamp(15, 900));
    let mut cancelled = false;
    let mut timed_out = false;
    let mut exit_code: Option<i32> = None;

    let deadline = tokio::time::Instant::now() + timeout;
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.tick().await; // consume immediate first tick
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                kill_worker_tree(&mut child).await;
                pg_guard.disarm();
                let _ = kv.interrupt_server("all", "worker_barge_in").await;
                break;
            }
            _ = tokio::time::sleep_until(deadline) => {
                timed_out = true;
                kill_worker_tree(&mut child).await;
                pg_guard.disarm();
                let _ = kv.interrupt_server("all", "worker_timeout").await;
                break;
            }
            _ = tick.tick() => {
                if let Some(cb) = on_progress {
                    cb(t0.elapsed().as_millis() as u64);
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

    let ok = !cancelled && !timed_out && exit_code == Some(0);
    let summary = if cancelled {
        "已中断后台任务。".to_string()
    } else if timed_out {
        format!("后台任务超过 {} 秒已中止。", cfg.timeout_sec)
    } else {
        let s = extract_worker_summary(&stdout_lines, &stderr_lines);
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

    WorkerOutcome {
        ok,
        exit_code,
        cancelled,
        timed_out,
        elapsed_ms: t0.elapsed().as_millis() as u64,
        workdir: workdir_str,
        summary,
        created_files,
        opened_file,
    }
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
            timeout_sec: 15,
            env: HashMap::new(),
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
            env: HashMap::new(),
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
            env: HashMap::new(),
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
        let base_dir = std::env::temp_dir().join(format!("kv-worker-base-{}", uuid::Uuid::new_v4()));
        let task_dir = std::env::temp_dir().join(format!("kv-worker-over-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base_dir).unwrap();
        std::fs::create_dir_all(&task_dir).unwrap();
        let (cmd, args) = if cfg!(windows) {
            (
                "powershell".to_string(),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Set-Content -Path summary.html -Value '<html>ok</html>'; Write-Output 'done'".into(),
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
            timeout_sec: 15,
            env: HashMap::new(),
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
        assert!(out.created_files.iter().any(|p| p.ends_with("summary.html")));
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
            timeout_sec: 15,
            env: HashMap::new(),
        };
        let mgr = Arc::new(BackgroundWorkerManager::new());
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_c = seen.clone();
        mgr.set_completion_sink(Arc::new(move |ev| {
            seen_c.lock().unwrap().push(format!("{}:{}", ev.job_id, ev.outcome.ok));
        }))
        .await;

        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let t0 = Instant::now();
        let job = mgr
            .spawn_job(cfg, "generate done.txt".into(), None, false, kv)
            .await;
        assert!(
            t0.elapsed() < Duration::from_millis(150),
            "spawn_job must return immediately without blocking"
        );
        assert_eq!(job.status, "running");
        assert_eq!(mgr.running_count().await, 1);

        let jobs = mgr.await_all(Duration::from_secs(5)).await;
        assert_eq!(mgr.running_count().await, 0);
        assert!(jobs.iter().any(|j| j.job_id == job.job_id && j.status == "completed"));
        assert!(seen.lock().unwrap().contains(&format!("{}:true", job.job_id)));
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
                vec!["-NoProfile".into(), "-Command".into(), "Start-Sleep 30".into()],
            )
        } else {
            ("sh".to_string(), vec!["-c".into(), "sleep 30".into()])
        };
        let cfg = WorkerConfig {
            cmd,
            args,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: 30,
            env: HashMap::new(),
        };
        let mgr = Arc::new(BackgroundWorkerManager::new());
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let job = mgr
            .spawn_job(cfg, "long sleeper".into(), None, false, kv.clone())
            .await;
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
                    "Start-Sleep -Milliseconds 500; Set-Content -Path kept.txt -Value ok".into(),
                ],
                "powershell".to_string(),
                vec!["-NoProfile".into(), "-Command".into(), "Start-Sleep 30".into()],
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
            timeout_sec: 15,
            env: HashMap::new(),
        };
        let cancel_cfg = WorkerConfig {
            cmd: cancel_cmd,
            args: cancel_args,
            workdir: Some(dir.to_string_lossy().into_owned()),
            timeout_sec: 30,
            env: HashMap::new(),
        };
        let mgr = Arc::new(BackgroundWorkerManager::new());
        let kv = KvMemClient::new("http://127.0.0.1:1", false, false);
        let j1 = mgr
            .spawn_job(keep_cfg, "keep sibling".into(), None, false, kv.clone())
            .await;
        let j2 = mgr
            .spawn_job(cancel_cfg, "cancel sleeper".into(), None, false, kv.clone())
            .await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(mgr.running_count().await, 2);
        let cancelled = mgr.cancel_job(Some(&j2.job_id), &kv).await;
        assert_eq!(cancelled, vec![j2.job_id.clone()]);
        assert_eq!(mgr.running_count().await, 1);
        let jobs = mgr.await_all(Duration::from_secs(5)).await;
        assert!(jobs.iter().any(|j| j.job_id == j1.job_id && j.status == "completed"));
        assert!(dir.join("kept.txt").is_file());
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
            env: HashMap::new(),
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
}
