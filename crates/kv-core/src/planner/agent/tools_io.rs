//! Native file, directory, viewer-opener, read-only URL fetcher, and office
//! toolchain discovery helpers for the desktop agent.

use super::exec::{has_gui_lock_file, is_file_write_locked};
use crate::planner::worker::{expand_path, open_in_default_viewer};
use crate::types::DesktopBackend;
use base64::Engine;
use image::ImageReader;
use regex::Regex;
use serde_json::{json, Value};
use std::io::{Cursor, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};
use std::time::{Duration, SystemTime};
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

fn extract_office_or_pdf_text(path: &Path, ext: &str) -> Result<String, String> {
    let path_str = path.to_string_lossy().into_owned();
    if ext == "pdf" {
        if command_on_path("pdftotext") {
            if let Ok(out) = std::process::Command::new("pdftotext")
                .args(["-layout", &path_str, "-"])
                .output()
            {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).into_owned();
                    if !s.trim().is_empty() {
                        return Ok(s);
                    }
                }
            }
        }
        let py = find_python_bin().ok_or_else(|| "neither pdftotext nor python3 found".to_string())?;
        let script = r#"
import sys
p = sys.argv[1]
try:
    from pypdf import PdfReader
    r = PdfReader(p)
    for i, pg in enumerate(r.pages, 1):
        print(f"=== Page {i}/{len(r.pages)} ===")
        print(pg.extract_text() or "")
except Exception:
    import pdfplumber
    with pdfplumber.open(p) as pdf:
        for i, pg in enumerate(pdf.pages, 1):
            print(f"=== Page {i}/{len(pdf.pages)} ===")
            print(pg.extract_text() or "")
"#;
        return run_python_extract(py, script, &path_str);
    }

    let py = find_python_bin().ok_or_else(|| "python3 not found for office document extraction".to_string())?;
    let script = match ext {
        "xlsx" => r#"
import sys, zipfile, xml.etree.ElementTree as ET
p = sys.argv[1]
try:
    import openpyxl
    wb = openpyxl.load_workbook(p, data_only=False)
    for ws in wb.worksheets:
        print(f"=== Sheet: {ws.title} (rows={ws.max_row}, cols={ws.max_column}) ===")
        for idx, row in enumerate(ws.iter_rows(values_only=True), 1):
            if idx > 150:
                print("... [sheet truncated at 150 rows]")
                break
            if any(v is not None for v in row):
                print("\t".join("" if v is None else str(v) for v in row))
except ImportError:
    with zipfile.ZipFile(p) as z:
        shared = []
        if "xl/sharedStrings.xml" in z.namelist():
            root = ET.fromstring(z.read("xl/sharedStrings.xml"))
            for si in root.findall(".//{*}si"):
                shared.append("".join(t.text or "" for t in si.findall(".//{*}t")))
        for name in sorted(n for n in z.namelist() if n.startswith("xl/worksheets/sheet") and n.endswith(".xml")):
            print(f"=== {name} ===")
            root = ET.fromstring(z.read(name))
            for r in root.findall(".//{*}row")[:150]:
                vals = []
                for c in r.findall("{*}c"):
                    t = c.attrib.get("t", "")
                    f_el = c.find("{*}f")
                    v_el = c.find("{*}v")
                    if f_el is not None and f_el.text:
                        vals.append("=" + f_el.text)
                    elif v_el is not None and v_el.text is not None:
                        vals.append(shared[int(v_el.text)] if t == "s" and int(v_el.text) < len(shared) else v_el.text)
                    else:
                        vals.append("")
                if any(vals):
                    print("\t".join(vals))
"#,
        "docx" => r#"
import sys, zipfile, xml.etree.ElementTree as ET
p = sys.argv[1]
try:
    import docx
    d = docx.Document(p)
    for para in d.paragraphs:
        t = para.text.strip()
        if t:
            st = para.style.name if para.style else ""
            print(f"[{st}] {t}" if st and "Heading" in st else t)
    for ti, tbl in enumerate(d.tables, 1):
        print(f"=== Table {ti} ===")
        for row in tbl.rows[:100]:
            print("\t".join(c.text.strip().replace("\n", " ") for c in row.cells))
except ImportError:
    with zipfile.ZipFile(p) as z:
        root = ET.fromstring(z.read("word/document.xml"))
        for para in root.findall(".//{*}p"):
            txt = "".join(t.text or "" for t in para.findall(".//{*}t")).strip()
            if txt:
                print(txt)
"#,
        "pptx" => r#"
import sys, zipfile, xml.etree.ElementTree as ET, re
p = sys.argv[1]
try:
    from pptx import Presentation
    prs = Presentation(p)
    for idx, slide in enumerate(prs.slides, 1):
        print(f"=== Slide {idx}/{len(prs.slides)} ===")
        for sh in slide.shapes:
            if sh.has_text_frame:
                for para in sh.text_frame.paragraphs:
                    t = para.text.strip()
                    if t:
                        print(t)
            if sh.has_table:
                print("[Table]")
                for row in sh.table.rows:
                    print("\t".join(c.text.strip().replace("\n", " ") for c in row.cells))
except ImportError:
    with zipfile.ZipFile(p) as z:
        slides = sorted(
            [n for n in z.namelist() if re.match(r"ppt/slides/slide\d+\.xml$", n)],
            key=lambda s: int(re.search(r"(\d+)", s).group(1))
        )
        for idx, sname in enumerate(slides, 1):
            print(f"=== Slide {idx}/{len(slides)} ===")
            root = ET.fromstring(z.read(sname))
            for para in root.findall(".//{*}p"):
                txt = "".join(t.text or "" for t in para.findall(".//{*}t")).strip()
                if txt:
                    print(txt)
"#,
        _ => return Err(format!("unsupported office extension '{}'", ext)),
    };
    run_python_extract(py, script, &path_str)
}

fn find_python_bin() -> Option<&'static str> {
    if command_on_path("python3") {
        Some("python3")
    } else if command_on_path("python") {
        Some("python")
    } else {
        None
    }
}

fn run_python_extract(py: &str, script: &str, file_path: &str) -> Result<String, String> {
    let out = std::process::Command::new(py)
        .args(["-c", script, file_path])
        .output()
        .map_err(|e| format!("failed to spawn {}: {}", py, e))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("{} exited with {:?}", py, out.status.code())
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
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

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (text, format_label) = if matches!(ext.as_str(), "pdf" | "xlsx" | "docx" | "pptx") {
        match extract_office_or_pdf_text(&path, &ext) {
            Ok(extracted) => (extracted, Some(ext.clone())),
            Err(e) => {
                return (
                    format!(
                        "error: failed to extract {} document {}: {}",
                        ext,
                        path.display(),
                        e
                    ),
                    true,
                );
            }
        }
    } else {
        let Ok(bytes) = std::fs::read(&path) else {
            return (format!("error: failed to read file: {}", path.display()), true);
        };
        let sample = &bytes[..bytes.len().min(4096)];
        if sample.contains(&0) {
            return (
                format!(
                    "error: {} appears to be a binary file ({} bytes) — use preview_doc for images/PDFs/office previews or Python via run_command to inspect it.",
                    path.display(),
                    bytes.len()
                ),
                true,
            );
        }
        (String::from_utf8_lossy(&bytes).into_owned(), None)
    };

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
    for (idx, line) in all_lines
        .iter()
        .enumerate()
        .take(total_lines.min(end_line))
        .skip(start_line - 1)
    {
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
    let mut obj = json!({
        "ok": true,
        "path": path.to_string_lossy(),
        "total_lines": total_lines,
        "start_line": start_line,
        "end_line": last_shown,
        "truncated": truncated,
        "content": out,
    });
    if let Some(fmt) = format_label {
        obj["format"] = Value::String(fmt);
    }
    (obj.to_string(), false)
}

pub(crate) fn tool_edit_file(args: &Value, default_cwd: Option<&str>) -> (String, bool) {
    let Some(raw) = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) else {
        return ("error: missing path".into(), true);
    };
    let Some(old_text) = args.get("old_text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return ("error: missing or empty old_text".into(), true);
    };
    let Some(new_text) = args.get("new_text").and_then(|v| v.as_str()) else {
        return ("error: missing new_text".into(), true);
    };
    let replace_all = args.get("replace_all").and_then(|v| v.as_bool()).unwrap_or(false);
    let path = resolve_user_path(raw, default_cwd);
    if is_protected_write_path(&path) {
        return (
            format!("error: refused to edit protected path: {}", path.display()),
            true,
        );
    }
    if !path.is_file() {
        return (format!("error: file not found: {}", path.display()), true);
    }
    let path_str = path.to_string_lossy().into_owned();
    if is_file_write_locked(&path_str) {
        return (
            json!({
                "ok": false,
                "path": path_str,
                "write_locked_by_app": true,
                "error": "file is exclusively locked by a running GUI application"
            })
            .to_string(),
            true,
        );
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return (format!("error: failed to read {}", path.display()), true);
    };
    if bytes[..bytes.len().min(4096)].contains(&0) {
        return (
            format!("error: {} is a binary file and cannot be text-patched", path.display()),
            true,
        );
    }
    let content = String::from_utf8_lossy(&bytes).into_owned();
    let count = content.matches(old_text).count();
    if count == 0 {
        return (
            format!(
                "error: old_text not found in {}; call read_file first to verify exact text",
                path.display()
            ),
            true,
        );
    }
    if count > 1 && !replace_all {
        return (
            format!(
                "error: old_text matched {} occurrences in {}; include more surrounding context or pass replace_all=true",
                count,
                path.display()
            ),
            true,
        );
    }
    let updated = if replace_all {
        content.replace(old_text, new_text)
    } else {
        content.replacen(old_text, new_text, 1)
    };
    match std::fs::write(&path, updated.as_bytes()) {
        Ok(()) => (
            json!({
                "ok": true,
                "path": path_str,
                "replacements": if replace_all { count } else { 1 },
                "bytes_before": bytes.len(),
                "bytes_after": updated.len(),
                "gui_lock_file": has_gui_lock_file(&path_str),
            })
            .to_string(),
            false,
        ),
        Err(e) => (format!("error: failed to write {}: {}", path.display(), e), true),
    }
}

fn name_matches_pattern(name: &str, pat: &str) -> bool {
    let low_name = name.to_ascii_lowercase();
    let low_pat = pat.trim().to_ascii_lowercase();
    if low_pat.is_empty() || low_pat == "*" {
        return true;
    }
    if !low_pat.contains('*') {
        return low_name.contains(&low_pat);
    }
    let parts: Vec<&str> = low_pat.split('*').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }
    let mut cursor = 0usize;
    for part in parts {
        let Some(pos) = low_name[cursor..].find(part) else {
            return false;
        };
        cursor += pos + part.len();
    }
    true
}

pub(crate) fn tool_search_files(args: &Value, default_cwd: Option<&str>) -> (String, bool) {
    let raw_root = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let root = resolve_user_path(raw_root, default_cwd);
    if !root.is_dir() {
        return (
            format!("error: search directory does not exist: {}", root.display()),
            true,
        );
    }
    let name_pat = args
        .get("name_pattern")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let content_pat = args
        .get("content_pattern")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let max_results = args
        .get("max_results")
        .and_then(|v| v.as_u64())
        .unwrap_or(20)
        .clamp(1, 60) as usize;

    let content_re = content_pat.and_then(|p| Regex::new(&format!("(?i){}", p)).ok());
    let content_low = content_pat.map(|p| p.to_lowercase());

    let mut stack: Vec<(PathBuf, usize)> = vec![(root.clone(), 0)];
    let mut hits: Vec<(SystemTime, PathBuf, u64, Vec<Value>)> = Vec::new();
    let mut visited = 0usize;
    const MAX_VISITED: usize = 4000;
    const MAX_DEPTH: usize = 6;

    while let Some((dir, depth)) = stack.pop() {
        if visited >= MAX_VISITED {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.')
                || matches!(
                    name.as_str(),
                    "node_modules" | "target" | "__pycache__" | ".git" | "venv" | ".venv"
                )
            {
                continue;
            }
            let p = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                if depth < MAX_DEPTH {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            visited += 1;
            if visited > MAX_VISITED {
                break;
            }
            if let Some(np) = name_pat {
                if !name_matches_pattern(&name, np) {
                    continue;
                }
            }
            let mut matched_lines = Vec::new();
            if content_pat.is_some() {
                if meta.len() > 2 * 1024 * 1024 || is_protected_read_path(&p) {
                    continue;
                }
                let Ok(bytes) = std::fs::read(&p) else {
                    continue;
                };
                if bytes[..bytes.len().min(2048)].contains(&0) {
                    continue;
                }
                let text = String::from_utf8_lossy(&bytes);
                for (i, line) in text.lines().enumerate() {
                    let is_match = if let Some(ref re) = content_re {
                        re.is_match(line)
                    } else if let Some(ref low) = content_low {
                        line.to_lowercase().contains(low)
                    } else {
                        false
                    };
                    if is_match {
                        let snippet: String = line.trim().chars().take(160).collect();
                        matched_lines.push(json!({"line": i + 1, "text": snippet}));
                        if matched_lines.len() >= 3 {
                            break;
                        }
                    }
                }
                if matched_lines.is_empty() {
                    continue;
                }
            }
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            hits.push((mtime, p, meta.len(), matched_lines));
        }
    }

    hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let total_hits = hits.len();
    let truncated = total_hits > max_results || visited >= MAX_VISITED;
    let results: Vec<Value> = hits
        .into_iter()
        .take(max_results)
        .map(|(_, p, size, lines)| {
            let rel = p.strip_prefix(&root).unwrap_or(&p).to_string_lossy().into_owned();
            let mut m = json!({
                "path": p.to_string_lossy(),
                "rel": rel,
                "size": size,
            });
            if !lines.is_empty() {
                m["matches"] = Value::Array(lines);
            }
            m
        })
        .collect();

    (
        json!({
            "ok": true,
            "root": root.to_string_lossy(),
            "scanned_files": visited,
            "total_matches": total_hits,
            "truncated": truncated,
            "results": results,
        })
        .to_string(),
        false,
    )
}

fn encode_image_to_jpeg_data_url(img_path: &Path, max_edge: u32) -> Result<(String, u32, u32), String> {
    let reader = ImageReader::open(img_path)
        .map_err(|e| format!("failed to open image {}: {}", img_path.display(), e))?;
    let mut img = reader
        .decode()
        .map_err(|e| format!("failed to decode image {}: {}", img_path.display(), e))?;
    let (w, h) = (img.width(), img.height());
    if w > max_edge || h > max_edge {
        img = img.thumbnail(max_edge, max_edge);
    }
    let (rw, rh) = (img.width(), img.height());
    let rgb = img.to_rgb8();
    let mut buf = Cursor::new(Vec::new());
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 86);
    enc.encode_image(&rgb)
        .map_err(|e| format!("jpeg encode failed: {}", e))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(buf.into_inner());
    Ok((format!("data:image/jpeg;base64,{}", b64), rw, rh))
}

pub(crate) fn tool_preview_doc(
    args: &Value,
    default_cwd: Option<&str>,
    max_edge: u32,
) -> (String, Option<String>, bool) {
    let Some(raw) = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) else {
        return ("error: missing path".into(), None, true);
    };
    let page = args.get("page").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as u32;
    let path = resolve_user_path(raw, default_cwd);
    if !path.is_file() {
        return (
            format!("error: file not found: {}", path.display()),
            None,
            true,
        );
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if matches!(ext.as_str(), "png" | "jpg" | "jpeg") {
        return match encode_image_to_jpeg_data_url(&path, max_edge) {
            Ok((url, w, h)) => (
                json!({
                    "ok": true,
                    "path": path.to_string_lossy(),
                    "page": 1,
                    "width": w,
                    "height": h,
                })
                .to_string(),
                Some(url),
                false,
            ),
            Err(e) => (format!("error: {}", e), None, true),
        };
    }

    let tmp_dir = std::env::temp_dir().join(format!(
        "kvdive-preview-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    if let Err(e) = std::fs::create_dir_all(&tmp_dir) {
        return (format!("error: failed to create temp dir: {}", e), None, true);
    }

    let pdf_path = if ext == "pdf" {
        path.clone()
    } else if matches!(ext.as_str(), "pptx" | "docx" | "xlsx" | "odp" | "odt" | "ods") {
        let lo_bin = if command_on_path("libreoffice") {
            "libreoffice"
        } else if command_on_path("soffice") {
            "soffice"
        } else {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return (
                "error: libreoffice/soffice not found on PATH for office document preview".into(),
                None,
                true,
            );
        };
        let lo_prof = tmp_dir.join("lo-profile");
        let prof_uri = format!("file://{}", lo_prof.to_string_lossy().replace('\\', "/"));
        let status = std::process::Command::new(lo_bin)
            .args([
                &format!("-env:UserInstallation={}", prof_uri),
                "--headless",
                "--norestore",
                "--convert-to",
                "pdf",
                "--outdir",
                &tmp_dir.to_string_lossy(),
                &path.to_string_lossy(),
            ])
            .output();
        match status {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                let _ = std::fs::remove_dir_all(&tmp_dir);
                return (
                    format!("error: libreoffice conversion failed: {}", err),
                    None,
                    true,
                );
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&tmp_dir);
                return (format!("error: failed to spawn {}: {}", lo_bin, e), None, true);
            }
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("doc");
        let candidate = tmp_dir.join(format!("{}.pdf", stem));
        if candidate.is_file() {
            candidate
        } else {
            let found = std::fs::read_dir(&tmp_dir)
                .ok()
                .and_then(|mut rd| {
                    rd.find_map(|e| {
                        let p = e.ok()?.path();
                        (p.extension().and_then(|x| x.to_str()) == Some("pdf")).then_some(p)
                    })
                });
            match found {
                Some(p) => p,
                None => {
                    let _ = std::fs::remove_dir_all(&tmp_dir);
                    return ("error: PDF output not found after libreoffice conversion".into(), None, true);
                }
            }
        }
    } else {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return (
            format!(
                "error: preview_doc supports pdf, pptx, docx, xlsx, odp, odt, ods, png, jpg (got '{}')",
                ext
            ),
            None,
            true,
        );
    };

    if !command_on_path("pdftoppm") {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return ("error: pdftoppm not found on PATH".into(), None, true);
    }

    let prefix = tmp_dir.join("page");
    let page_s = page.to_string();
    let render = std::process::Command::new("pdftoppm")
        .args([
            "-png",
            "-r",
            "140",
            "-f",
            &page_s,
            "-l",
            &page_s,
            &pdf_path.to_string_lossy(),
            &prefix.to_string_lossy(),
        ])
        .output();
    let png_path = match render {
        Ok(o) if o.status.success() => std::fs::read_dir(&tmp_dir)
            .ok()
            .and_then(|mut rd| {
                rd.find_map(|e| {
                    let p = e.ok()?.path();
                    (p.extension().and_then(|x| x.to_str()) == Some("png")).then_some(p)
                })
            }),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return (format!("error: pdftoppm failed: {}", err), None, true);
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return (format!("error: failed to spawn pdftoppm: {}", e), None, true);
        }
    };

    let Some(png) = png_path else {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return (
            format!("error: page {} could not be rendered (check page count)", page),
            None,
            true,
        );
    };

    let res = encode_image_to_jpeg_data_url(&png, max_edge);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    match res {
        Ok((url, w, h)) => (
            json!({
                "ok": true,
                "path": path.to_string_lossy(),
                "page": page,
                "width": w,
                "height": h,
                "note": "Rendered document page attached below for visual layout inspection."
            })
            .to_string(),
            Some(url),
            false,
        ),
        Err(e) => (format!("error: {}", e), None, true),
    }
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

        // Surgical edit_file
        let (eout, eerr) = tool_edit_file(
            &json!({"path": "sub/notes.txt", "old_text": "line2", "new_text": "line2-edited"}),
            Some(&dir_s),
        );
        assert!(!eerr, "edit_file failed: {}", eout);
        let ev: Value = serde_json::from_str(&eout).unwrap();
        assert_eq!(ev["replacements"], 1);
        let after_edit = std::fs::read_to_string(dir.join("sub/notes.txt")).unwrap();
        assert!(after_edit.contains("line2-edited"));

        // Ambiguous edit_file rejected cleanly
        let (_, dup_err) = tool_edit_file(
            &json!({"path": "sub/notes.txt", "old_text": "line", "new_text": "row"}),
            Some(&dir_s),
        );
        assert!(dup_err);

        // Recursive search_files by filename and content
        let (sout, serr) = tool_search_files(
            &json!({"path": ".", "name_pattern": "*.txt", "content_pattern": "line2-edited"}),
            Some(&dir_s),
        );
        assert!(!serr, "search_files failed: {}", sout);
        let sv: Value = serde_json::from_str(&sout).unwrap();
        assert_eq!(sv["total_matches"], 1);
        assert_eq!(sv["results"][0]["matches"][0]["line"], 2);

        // preview_doc on PNG image
        let img = image::RgbImage::from_pixel(32, 24, image::Rgb([30, 120, 210]));
        let png_p = dir.join("sample.png");
        img.save(&png_p).unwrap();
        let (pout, pimg, perr) = tool_preview_doc(&json!({"path": "sample.png"}), Some(&dir_s), 512);
        assert!(!perr, "preview_doc png failed: {}", pout);
        assert!(pimg.unwrap().starts_with("data:image/jpeg;base64,"));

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
