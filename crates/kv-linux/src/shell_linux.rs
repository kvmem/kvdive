use anyhow::{anyhow, Context, Result};
use kv_core::types::ShellCommandResult;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_OUTPUT_CHARS: usize = 4000;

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

/// Execute a non-destructive POSIX shell command cleanly with hard timeout and output bounds.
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
        .spawn()
        .context("failed to spawn /bin/sh")?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let t_out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let t_err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + eff_timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(35));
    };

    let out_bytes = t_out.join().unwrap_or_default();
    let err_bytes = t_err.join().unwrap_or_default();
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
