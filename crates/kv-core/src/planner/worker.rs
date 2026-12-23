//! Pluggable slow-brain CLI agent delegation with process-group full-duplex cancellation,
//! workspace artifact diffing, and automatic browser preview for generated HTML/reports.

use crate::types::WorkerConfig;
use kv_client::KvMemClient;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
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
    let workdir = workdir_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_path)
        .unwrap_or_else(|| resolve_workdir(cfg));
    if let Err(e) = std::fs::create_dir_all(&workdir) {
        return WorkerOutcome {
            ok: false,
            exit_code: None,
            cancelled: false,
            timed_out: false,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            workdir: workdir.to_string_lossy().into_owned(),
            summary: format!("Failed to prepare workspace {}: {}", workdir.display(), e),
            created_files: vec![],
            opened_file: None,
        };
    }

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
}
