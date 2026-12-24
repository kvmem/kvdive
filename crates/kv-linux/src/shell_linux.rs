use anyhow::{anyhow, Context, Result};
use kv_core::types::ShellCommandResult;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_OUTPUT_CHARS: usize = 4000;
const MAX_CAPTURE_BYTES: usize = 256 * 1024;
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(250);

fn clip_output(raw: &[u8]) -> (String, bool) {
    let text = String::from_utf8_lossy(raw).to_string();
    let count = text.chars().count();
    if count <= MAX_OUTPUT_CHARS {
        (text, false)
    } else {
        let mut clipped: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
        clipped.push_str("\n...[output truncated]");
        (clipped, true)
    }
}

fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> (Arc<Mutex<Vec<u8>>>, mpsc::Receiver<()>) {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    let Some(mut reader) = pipe else {
        let _ = tx.send(());
        return (buf, rx);
    };
    let buf_cl = Arc::clone(&buf);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut guard) = buf_cl.lock() {
                        if guard.len() < MAX_CAPTURE_BYTES {
                            let avail = MAX_CAPTURE_BYTES - guard.len();
                            guard.extend_from_slice(&chunk[..n.min(avail)]);
                        }
                    }
                }
            }
        }
        let _ = tx.send(());
    });
    (buf, rx)
}

extern "C" {
    #[link_name = "kill"]
    fn posix_kill(pid: i32, sig: i32) -> i32;
}

fn kill_process_group(pgid: u32) {
    if pgid > 1 && pgid <= i32::MAX as u32 {
        unsafe {
            posix_kill(-(pgid as i32), 9);
        }
    }
}

/// Execute a non-destructive POSIX shell command cleanly with hard timeout,
/// process-group cleanup on timeout, and bounded post-exit pipe draining so
/// backgrounded grandchildren that inherit stdio can never deadlock the agent.
pub fn run_command_sync(
    command: &str,
    cwd: Option<&str>,
    timeout_ms: u64,
) -> Result<ShellCommandResult> {
    let eff_timeout = Duration::from_millis(timeout_ms.clamp(1_000, 30_000));
    let work_dir = cwd
        .filter(|p| !p.trim().is_empty() && Path::new(p).is_dir())
        .map(|s| s.to_string())
        .or_else(|| std::env::var("HOME").ok())
        .unwrap_or_else(|| ".".to_string());

    let mut child = Command::new("/bin/sh")
        .args(["-c", command])
        .current_dir(&work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("failed to spawn /bin/sh")?;

    let child_pid = child.id();
    let (out_buf, out_done) = spawn_bounded_pipe_reader(child.stdout.take());
    let (err_buf, err_done) = spawn_bounded_pipe_reader(child.stderr.take());

    let deadline = Instant::now() + eff_timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if Instant::now() >= deadline {
            kill_process_group(child_pid);
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(35));
    };

    // Wait briefly for pipe EOF without ever deadlocking on background grandchildren
    // that kept stdout/stderr open after /bin/sh exited.
    let drain_deadline = Instant::now() + PIPE_DRAIN_GRACE;
    for rx in [&out_done, &err_done] {
        if let Some(rem) = drain_deadline.checked_duration_since(Instant::now()) {
            let _ = rx.recv_timeout(rem);
        }
    }

    let out_bytes = out_buf.lock().map(|g| g.clone()).unwrap_or_default();
    let err_bytes = err_buf.lock().map(|g| g.clone()).unwrap_or_default();
    let (stdout, tr_out) = clip_output(&out_bytes);
    let (stderr, tr_err) = clip_output(&err_bytes);

    let Some(st) = status else {
        return Err(anyhow!(
            "command timed out after {}ms (partial stdout: {})",
            eff_timeout.as_millis(),
            stdout.chars().take(240).collect::<String>()
        ));
    };
    Ok(ShellCommandResult {
        ok: st.success(),
        exit_code: st.code().unwrap_or(-1),
        stdout,
        stderr,
        cwd: work_dir,
        truncated: tr_out || tr_err,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_child_holding_stdout_does_not_deadlock() {
        let t0 = Instant::now();
        let res = run_command_sync("echo quick_ok; (sleep 5) &", None, 10_000)
            .expect("should return without blocking on backgrounded sleep");
        assert!(res.ok);
        assert!(res.stdout.contains("quick_ok"));
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "should not wait for background sleep: {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn timeout_kills_pipeline_process_group_without_hang() {
        let t0 = Instant::now();
        let err = run_command_sync("sleep 20 | cat", None, 1_000)
            .expect_err("pipeline should time out");
        assert!(err.to_string().contains("timed out"));
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "timeout kill should reap process group promptly: {:?}",
            t0.elapsed()
        );
    }
}
