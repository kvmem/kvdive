//! Native file, directory, viewer-opener, read-only URL fetcher, and office
//! toolchain discovery helpers for the desktop agent.

use super::exec::{has_gui_lock_file, is_file_write_locked};
use crate::planner::worker::{expand_path, open_in_default_viewer};
use crate::types::DesktopBackend;
use regex::Regex;
use serde_json::{json, Value};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

static SCRIPT_STYLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<(?:script|style|noscript|svg)[^>]*>.*?</(?:script|style|noscript|svg)>").unwrap());
static BLOCK_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)</?(?:p|div|br|li|tr|h[1-6]|section|article|header|footer|pre|blockquote|hr)[^>]*>")
        .unwrap()
});
static ANY_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").unwrap());
static MULTI_NL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());
static MULTI_WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]{2,}").unwrap());

static TOOLCHAIN_SUMMARY: OnceLock<String> = OnceLock::new();

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

pub(crate) fn resolve_user_path(raw: &str, default_cwd: Option<&str>) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return default_cwd.map(PathBuf::from).unwrap_or_else(home_dir);
    }
    let expanded = expand_path(trimmed);
    if expanded.is_absolute() {
        expanded
    } else if let Some(base) = default_cwd.filter(|s| !s.trim().is_empty()) {
        PathBuf::from(base).join(expanded)
    } else {
        home_dir().join(expanded)
    }
}

fn normalized_lower(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

pub(crate) fn is_protected_read_path(path: &Path) -> bool {
    let p = normalized_lower(path);
    p == "/etc/shadow"
        || p == "/etc/passwd"
        || p == "/etc/sudoers"
        || p.contains("/.ssh/id_")
        || p.ends_with("/.aws/credentials")
        || p.contains("/windows/system32/config/")
}

pub(crate) fn is_protected_write_path(path: &Path) -> bool {
    let p = normalized_lower(path);
    is_protected_read_path(path)
        || p.starts_with("/etc/")
        || p.starts_with("/usr/")
        || p.starts_with("/bin/")
        || p.starts_with("/sbin/")
        || p.starts_with("/boot/")
        || p.starts_with("/sys/")
        || p.starts_with("/proc/")
        || p.contains(":/windows/")
        || p.contains("/system32/")
}

pub(crate) fn tool_list_dir(args: &Value, default_cwd: Option<&str>) -> (String, bool) {
    let raw = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let path = resolve_user_path(raw, default_cwd);
    if !path.is_dir() {
        return (
            format!("error: directory does not exist: {}", path.display()),
            true,
        );
    }
    let max_entries = args
        .get("max_entries")
        .and_then(|v| v.as_u64())
        .unwrap_or(80)
        .clamp(1, 200) as usize;
    let Ok(rd) = std::fs::read_dir(&path) else {
        return (
            format!("error: failed to read directory: {}", path.display()),
            true,
        );
    };
    let mut rows: Vec<(bool, String, u64, String)> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { meta.len() };
        let ext = if is_dir {
            String::new()
        } else {
            entry
                .path()
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
        };
        rows.push((is_dir, name, size, ext));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    let total = rows.len();
    let truncated = total > max_entries;
    let entries: Vec<Value> = rows
        .into_iter()
        .take(max_entries)
        .map(|(is_dir, name, size, ext)| {
            if is_dir {
                json!({"name": name, "kind": "dir"})
            } else {
                json!({"name": name, "kind": "file", "size": size, "ext": ext})
            }
        })
        .collect();
    (
        json!({
            "ok": true,
            "path": path.to_string_lossy(),
            "total": total,
            "truncated": truncated,
            "entries": entries,
        })
        .to_string(),
        false,
    )
}

pub(crate) fn tool_read_file(args: &Value, default_cwd: Option<&str>) -> (String, bool) {
    let Some(raw) = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) else {
        return ("error: missing path".into(), true);
    };
    let path = resolve_user_path(raw, default_cwd);
    if is_protected_read_path(&path) {
        return ("error: refused to read protected system/credential file".into(), true);
    }
    if !path.is_file() {
        return (format!("error: file not found: {}", path.display()), true);
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return (format!("error: failed to read file: {}", path.display()), true);
    };
    let sample = &bytes[..bytes.len().min(4096)];
    if sample.contains(&0) {
        return (
            format!(
                "error: {} appears to be a binary file ({} bytes, e.g. PDF/office/image) — use Python/CLI libraries via run_command to inspect or extract its contents.",
                path.display(),
                bytes.len()
            ),
            true,
        );
    }
    let text = String::from_utf8_lossy(&bytes);
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();
    let start_line = args
        .get("start_line")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1) as usize;
    let default_end = start_line.saturating_add(199);
    let end_line = args
        .get("end_line")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(default_end)
        .max(start_line)
        .min(start_line.saturating_add(299));

    let mut out = String::new();
    let mut last_shown = start_line.saturating_sub(1);
    let mut truncated = false;
    for idx in (start_line - 1)..total_lines.min(end_line) {
        let line = all_lines[idx];
        if out.len() + line.len() + 1 > 16_000 {
            truncated = true;
            break;
        }
        out.push_str(line);
        out.push('\n');
        last_shown = idx + 1;
    }
    if last_shown < total_lines {
        truncated = true;
    }
    (
        json!({
            "ok": true,
            "path": path.to_string_lossy(),
            "total_lines": total_lines,
            "start_line": start_line,
            "end_line": last_shown,
            "truncated": truncated,
            "content": out,
        })
        .to_string(),
        false,
    )
}

pub(crate) fn tool_write_file(args: &Value, default_cwd: Option<&str>) -> (String, bool) {
    let Some(raw) = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) else {
        return ("error: missing path".into(), true);
    };
    let Some(content) = args.get("content").and_then(|v| v.as_str()) else {
        return ("error: missing content".into(), true);
    };
    let append = args.get("append").and_then(|v| v.as_bool()).unwrap_or(false);
    let path = resolve_user_path(raw, default_cwd);
    if is_protected_write_path(&path) {
        return (
            format!("error: refused to write protected path: {}", path.display()),
            true,
        );
    }
    let path_str = path.to_string_lossy().into_owned();
    if is_file_write_locked(&path_str) {
        return (
            json!({
                "ok": false,
                "path": path_str,
                "write_locked_by_app": true,
                "error": "file is exclusively locked by a running GUI application; interact with or save through that window instead"
            })
            .to_string(),
            true,
        );
    }
    let existed = path.exists();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return (
                    format!("error: failed to create parent directory: {}", e),
                    true,
                );
            }
        }
    }
    let write_res = if append {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(content.as_bytes()))
    } else {
        std::fs::write(&path, content.as_bytes())
    };
    match write_res {
        Ok(()) => {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(content.len() as u64);
            let gui_lock = has_gui_lock_file(&path_str);
            (
                json!({
                    "ok": true,
                    "path": path_str,
                    "bytes_written": content.len(),
                    "file_size": size,
                    "created": !existed,
                    "append": append,
                    "gui_lock_file": gui_lock,
                })
                .to_string(),
                false,
            )
        }
        Err(e) => (format!("error: failed to write {}: {}", path.display(), e), true),
    }
}

pub(crate) async fn tool_open_file(
    args: &Value,
    default_cwd: Option<&str>,
    backend: &dyn DesktopBackend,
) -> (String, bool) {
    let Some(raw) = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) else {
        return ("error: missing path".into(), true);
    };
    let path = resolve_user_path(raw, default_cwd);
    if !path.exists() {
        return (
            format!("error: path does not exist: {}", path.display()),
            true,
        );
    }
    if !open_in_default_viewer(&path) {
        return (
            format!("error: failed to launch default viewer for {}", path.display()),
            true,
        );
    }
    tokio::time::sleep(Duration::from_millis(850)).await;
    let active = backend
        .list_windows(false, false)
        .await
        .ok()
        .and_then(|wins| wins.into_iter().find(|w| w.active && !w.min));
    let (active_title, active_app) = active
        .map(|w| (w.title, w.name))
        .unwrap_or_default();
    (
        json!({
            "ok": true,
            "path": path.to_string_lossy(),
            "active_title": active_title,
            "active_app": active_app,
        })
        .to_string(),
        false,
    )
}

fn is_disallowed_fetch_host(host: &str) -> bool {
    let h = host.trim().trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if h.is_empty()
        || h == "localhost"
        || h.ends_with(".localhost")
        || h == "metadata.google.internal"
        || h == "metadata"
    {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_multicast()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

pub(crate) fn html_to_readable_text(raw: &str) -> String {
    let no_script = SCRIPT_STYLE_RE.replace_all(raw, " ");
    let with_breaks = BLOCK_TAG_RE.replace_all(&no_script, "\n");
    let stripped = ANY_TAG_RE.replace_all(&with_breaks, " ");
    let decoded = stripped
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    let cleaned_lines: Vec<String> = decoded
        .lines()
        .map(|l| MULTI_WS_RE.replace_all(l.trim(), " ").into_owned())
        .filter(|l| !l.is_empty())
        .collect();
    MULTI_NL_RE
        .replace_all(&cleaned_lines.join("\n"), "\n\n")
        .into_owned()
}

pub(crate) async fn tool_fetch_url(args: &Value, cancel: CancellationToken) -> (String, bool) {
    fetch_url_inner(args, false, cancel).await
}

async fn fetch_url_inner(
    args: &Value,
    allow_local_for_test: bool,
    cancel: CancellationToken,
) -> (String, bool) {
    let Some(raw_url) = args.get("url").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
        return ("error: missing url".into(), true);
    };
    let parsed = match reqwest::Url::parse(raw_url) {
        Ok(u) => u,
        Err(e) => return (format!("error: invalid URL '{}': {}", raw_url, e), true),
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return (
            format!(
                "error: unsupported URL scheme '{}' (only http/https allowed)",
                parsed.scheme()
            ),
            true,
        );
    }
    let host = parsed.host_str().unwrap_or("");
    if !allow_local_for_test && is_disallowed_fetch_host(host) {
        return (
            format!("error: refused to fetch local/private host '{}'", host),
            true,
        );
    }
    let extract_text = args
        .get("extract_text")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let max_chars = args
        .get("max_chars")
        .and_then(|v| v.as_u64())
        .unwrap_or(8000)
        .clamp(500, 16_000) as usize;

    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(6))
        .timeout(Duration::from_secs(18))
        .user_agent("KV-Dive/0.2 (+https://github.com/kvmem/kvdive)")
        .build()
    {
        Ok(c) => c,
        Err(e) => return (format!("error: failed to build HTTP client: {}", e), true),
    };

    let req_fut = async {
        let mut resp = client.get(parsed).send().await?;
        let status = resp.status().as_u16();
        let final_url = resp.url().to_string();
        if !allow_local_for_test && is_disallowed_fetch_host(resp.url().host_str().unwrap_or("")) {
            return Err(anyhow::anyhow!("redirected to disallowed local/private host"));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let mut body = Vec::new();
        const MAX_BYTES: usize = 512 * 1024;
        while let Some(chunk) = resp.chunk().await? {
            let take = (MAX_BYTES.saturating_sub(body.len())).min(chunk.len());
            body.extend_from_slice(&chunk[..take]);
            if body.len() >= MAX_BYTES {
                break;
            }
        }
        Ok::<_, anyhow::Error>((status, final_url, content_type, body))
    };

    let res = tokio::select! {
        _ = cancel.cancelled() => return ("error: fetch cancelled".into(), true),
        r = req_fut => r,
    };

    let (status, final_url, content_type, body) = match res {
        Ok(v) => v,
        Err(e) => return (format!("error: fetch_url failed: {}", e), true),
    };

    let ct_low = content_type.to_ascii_lowercase();
    if ct_low.contains("application/pdf") || ct_low.starts_with("image/") || ct_low.contains("octet-stream") {
        return (
            json!({
                "ok": (200..400).contains(&status),
                "status": status,
                "final_url": final_url,
                "content_type": content_type,
                "bytes": body.len(),
                "note": "Binary response (PDF/image); open in browser or download via run_command to parse."
            })
            .to_string(),
            !(200..400).contains(&status),
        );
    }

    let raw_text = String::from_utf8_lossy(&body).into_owned();
    let is_html = ct_low.contains("text/html")
        || ct_low.contains("application/xhtml")
        || (!ct_low.contains("xml") && !ct_low.contains("json") && raw_text.trim_start().starts_with("<!DOCTYPE"));
    let processed = if extract_text && is_html {
        html_to_readable_text(&raw_text)
    } else {
        raw_text
    };
    let total_chars = processed.chars().count();
    let truncated = total_chars > max_chars;
    let text: String = processed.chars().take(max_chars).collect();
    let ok = (200..400).contains(&status);
    (
        json!({
            "ok": ok,
            "status": status,
            "final_url": final_url,
            "content_type": content_type,
            "truncated": truncated,
            "text": text,
        })
        .to_string(),
        !ok,
    )
}

/// Probe installed local office/data CLI & Python libraries and CJK font once
/// at startup so the agent immediately knows what capabilities are available
/// without wasting turns probing the host environment.
pub(crate) fn detect_office_toolchain() -> &'static str {
    TOOLCHAIN_SUMMARY
        .get_or_init(|| {
            let mut parts: Vec<String> = Vec::new();

            let cli_candidates = [
                "libreoffice",
                "pandoc",
                "pdftotext",
                "pdftoppm",
                "qpdf",
                "jq",
                "rg",
                "sqlite3",
                "ffmpeg",
            ];
            let mut cli_found = Vec::new();
            for bin in cli_candidates {
                if command_on_path(bin) {
                    cli_found.push(bin);
                }
            }
            if !cli_found.is_empty() {
                parts.push(format!("CLI=[{}]", cli_found.join(", ")));
            }

            let py_bin = if command_on_path("python3") {
                Some("python3")
            } else if command_on_path("python") {
                Some("python")
            } else {
                None
            };
            if let Some(py) = py_bin {
                let script = "import importlib.util as u; mods=['openpyxl','xlsxwriter','docx','pptx','pandas','matplotlib','pypdf','pdfplumber','reportlab','bs4','markdown','tabulate','PIL']; print(','.join(m for m in mods if u.find_spec(m)))";
                if let Ok(out) = std::process::Command::new(py)
                    .args(["-c", script])
                    .output()
                {
                    if out.status.success() {
                        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        if !s.is_empty() {
                            parts.push(format!("Python({})=[{}]", py, s.replace(',', ", ")));
                        }
                    }
                }
            }

            #[cfg(not(windows))]
            if command_on_path("fc-list") {
                if let Ok(out) = std::process::Command::new("fc-list")
                    .args([":lang=zh", "family"])
                    .output()
                {
                    if out.status.success() {
                        let stdout = String::from_utf8_lossy(&out.stdout);
                        let preferred = [
                            "Noto Sans CJK SC",
                            "WenQuanYi Micro Hei",
                            "WenQuanYi Zen Hei",
                            "PingFang SC",
                            "Source Han Sans SC",
                            "AR PL UMing CN",
                        ];
                        let chosen = preferred
                            .iter()
                            .find(|&&f| stdout.lines().any(|l| l.split(',').any(|p| p.trim() == f)))
                            .copied()
                            .or_else(|| {
                                stdout
                                    .lines()
                                    .next()
                                    .and_then(|l| l.split(',').next())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                            });
                        if let Some(font) = chosen {
                            parts.push(format!(
                                "CJK font=\"{}\" (set matplotlib rcParams['font.sans-serif'] to avoid missing Chinese glyphs)",
                                font
                            ));
                        }
                    }
                }
            }

            parts.join("; ")
        })
        .as_str()
}

fn command_on_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    #[cfg(windows)]
    let exts: &[&str] = &[".exe", ".cmd", ".bat", ""];
    #[cfg(not(windows))]
    let exts: &[&str] = &[""];

    for dir in std::env::split_paths(&paths) {
        for ext in exts {
            let p = dir.join(format!("{}{}", bin, ext));
            if p.is_file() {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn read_write_and_list_dir_work_and_block_protected_paths() {
        let dir = std::env::temp_dir().join(format!("kv-io-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().into_owned();

        let (wout, werr) = tool_write_file(
            &json!({"path": "sub/notes.txt", "content": "line1\nline2\nline3\n"}),
            Some(&dir_s),
        );
        assert!(!werr, "write_file failed: {}", wout);
        let wv: Value = serde_json::from_str(&wout).unwrap();
        assert_eq!(wv["created"], true);

        let (aout, aerr) = tool_write_file(
            &json!({"path": "sub/notes.txt", "content": "line4\n", "append": true}),
            Some(&dir_s),
        );
        assert!(!aerr, "append failed: {}", aout);

        let (rout, rerr) = tool_read_file(
            &json!({"path": "sub/notes.txt", "start_line": 2, "end_line": 4}),
            Some(&dir_s),
        );
        assert!(!rerr, "read_file failed: {}", rout);
        let rv: Value = serde_json::from_str(&rout).unwrap();
        assert_eq!(rv["total_lines"], 4);
        assert_eq!(rv["start_line"], 2);
        assert_eq!(rv["end_line"], 4);
        assert_eq!(rv["content"].as_str().unwrap(), "line2\nline3\nline4\n");

        // Binary rejection
        std::fs::write(dir.join("bin.dat"), b"\x00\x01\x02\x03").unwrap();
        let (bout, berr) = tool_read_file(&json!({"path": "bin.dat"}), Some(&dir_s));
        assert!(berr);
        assert!(bout.contains("binary"));

        // Directory listing
        let (lout, lerr) = tool_list_dir(&json!({"path": "."}), Some(&dir_s));
        assert!(!lerr);
        let lv: Value = serde_json::from_str(&lout).unwrap();
        assert_eq!(lv["total"], 2);
        assert_eq!(lv["entries"][0]["kind"], "dir");

        // Protected paths blocked
        assert!(is_protected_read_path(Path::new("/etc/shadow")));
        assert!(is_protected_write_path(Path::new("/etc/hosts")));
        let (_, perr) = tool_read_file(&json!({"path": "/etc/passwd"}), None);
        assert!(perr);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn html_strip_and_ssrf_guard_behave_safely() {
        let html = "<html><head><style>body{color:red}</style></head><body><h1>Title</h1><p>Hello &amp; world</p><script>alert(1)</script></body></html>";
        let txt = html_to_readable_text(html);
        assert!(txt.contains("Title"));
        assert!(txt.contains("Hello & world"));
        assert!(!txt.contains("alert(1)"));
        assert!(!txt.contains("color:red"));

        assert!(is_disallowed_fetch_host("localhost"));
        assert!(is_disallowed_fetch_host("127.0.0.1"));
        assert!(is_disallowed_fetch_host("169.254.169.254"));
        assert!(is_disallowed_fetch_host("192.168.1.1"));
        assert!(!is_disallowed_fetch_host("example.org"));
    }

    #[tokio::test]
    async fn fetch_url_blocks_local_by_default_and_extracts_html_in_test_mode() {
        let (out, err) = tool_fetch_url(
            &json!({"url": "http://127.0.0.1:18200/health"}),
            CancellationToken::new(),
        )
        .await;
        assert!(err);
        assert!(out.contains("disallowed") || out.contains("refused"));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = "<html><body><h1>Demo Paper</h1><p>Full-duplex streaming.</p></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (ok_out, ok_err) = fetch_url_inner(
            &json!({"url": format!("http://{}/", addr)}),
            true,
            CancellationToken::new(),
        )
        .await;
        assert!(!ok_err, "fetch failed: {}", ok_out);
        let v: Value = serde_json::from_str(&ok_out).unwrap();
        assert_eq!(v["status"], 200);
        assert!(v["text"].as_str().unwrap().contains("Demo Paper"));
        assert!(v["text"].as_str().unwrap().contains("Full-duplex streaming."));
    }
}
