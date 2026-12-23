use anyhow::{anyhow, Context, Result};
use base64::Engine;
use kv_core::types::ShellCommandResult;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_OUTPUT_CHARS: usize = 4000;

fn clip_output(raw: &[u8]) -> (String, bool) {
    let text = String::from_utf8_lossy(raw)
        .trim_start_matches('\u{feff}')
        .to_string();
    let count = text.chars().count();
    if count <= MAX_OUTPUT_CHARS {
        (text, false)
    } else {
        let mut clipped: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
        clipped.push_str("\n...[output truncated]");
        (clipped, true)
    }
}

/// Execute a non-destructive Windows PowerShell script cleanly inside the current
/// interactive desktop session using UTF-16LE `-EncodedCommand` (zero quoting/Unicode mangling,
/// hidden console window, UTF-8 stdout/stderr, hard timeout with child termination).
pub fn run_command_sync(
    command: &str,
    cwd: Option<&str>,
    timeout_ms: u64,
) -> Result<ShellCommandResult> {
    let eff_timeout = Duration::from_millis(timeout_ms.clamp(1_000, 30_000));
    let work_dir = cwd
        .filter(|p| !p.trim().is_empty() && Path::new(p).is_dir())
        .map(|s| s.to_string())
        .or_else(|| std::env::var("USERPROFILE").ok())
        .unwrap_or_else(|| ".".to_string());

    let wrapped = format!(
        "$ErrorActionPreference = 'Stop'\n\
         $ProgressPreference = 'SilentlyContinue'\n\
         [Console]::InputEncoding = [System.Text.Encoding]::UTF8\n\
         [Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n\
         $OutputEncoding = [System.Text.Encoding]::UTF8\n\
         try {{\n\
         {}\n\
         }} catch {{\n\
         [Console]::Error.WriteLine($_.Exception.Message)\n\
         if ($_.InvocationInfo -and $_.InvocationInfo.Line) {{\n\
           [Console]::Error.WriteLine('At line: ' + $_.InvocationInfo.Line.Trim())\n\
         }}\n\
         exit 1\n\
         }}\n",
        command
    );
    let utf16: Vec<u8> = wrapped
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);

    let mut child = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-OutputFormat",
            "Text",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .current_dir(&work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("failed to spawn powershell.exe")?;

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
    let (mut stderr, tr_err) = clip_output(&err_bytes);
    if stderr.trim_start().starts_with("#< CLIXML") {
        // PowerShell -EncodedCommand emits CLIXML progress/host metadata on stderr;
        // extract any real <S S="Error"> lines or drop pure noise on success.
        let errs: Vec<&str> = stderr
            .split("<S S=\"Error\">")
            .skip(1)
            .filter_map(|s| s.split("</S>").next())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        stderr = if !errs.is_empty() {
            errs.join("\n").replace("_x000D__x000A_", "\n")
        } else {
            String::new()
        };
    }

    let Some(st) = status else {
        return Err(anyhow!(
            "command timed out after {}ms (partial stdout: {})",
            eff_timeout.as_millis(),
            stdout.chars().take(240).collect::<String>()
        ));
    };
    let exit_code = st.code().unwrap_or(-1);
    Ok(ShellCommandResult {
        ok: st.success(),
        exit_code,
        stdout,
        stderr,
        cwd: work_dir,
        truncated: tr_out || tr_err,
    })
}
