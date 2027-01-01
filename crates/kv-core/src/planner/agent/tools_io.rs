//! Native file, directory, viewer-opener, read-only URL fetcher, and office
//! toolchain discovery helpers for the desktop agent.

use super::guardrails::{has_gui_lock_file, is_file_write_locked};
use crate::audit::{AuditActionKind, AuditLogger, AuditOutcome, SnapshotStore};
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

static SCRIPT_STYLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<(?:script|style|noscript|svg)[^>]*>.*?</(?:script|style|noscript|svg)>")
        .unwrap()
});
static BLOCK_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)</?(?:p|div|br|li|tr|h[1-6]|section|article|header|footer|pre|blockquote|hr)[^>]*>",
    )
    .unwrap()
});
static ANY_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").unwrap());
static MULTI_NL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());
static MULTI_WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]{2,}").unwrap());

static TOOLCHAIN_SUMMARY: OnceLock<String> = OnceLock::new();
static PYTHON_BIN: OnceLock<Option<String>> = OnceLock::new();

fn hidden_cmd(bin: &str) -> std::process::Command {
    #[allow(unused_mut)]
    let mut c = std::process::Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

#[cfg(windows)]
fn run_powershell_encoded(script: &str, envs: &[(&str, &str)]) -> Result<String, String> {
    let utf16: Vec<u8> = script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let mut cmd = hidden_cmd("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded]);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to spawn powershell: {}", e))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout_err = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Err(if !err.is_empty() {
            err
        } else if !stdout_err.is_empty() {
            stdout_err
        } else {
            format!("powershell exited with {:?}", out.status.code())
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(windows)]
fn extract_ooxml_via_dotnet(path: &Path, ext: &str) -> Result<String, String> {
    let body = match ext {
        "xlsx" => {
            r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
Add-Type -AssemblyName System.IO.Compression
$fs = New-Object System.IO.FileStream($env:KVDIVE_DOC_PATH, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, ([System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete))
$z = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Read, $false)
try {
    $shared = New-Object System.Collections.Generic.List[string]
    $ssEntry = $z.GetEntry('xl/sharedStrings.xml')
    if ($null -ne $ssEntry) {
        $sr = New-Object System.IO.StreamReader($ssEntry.Open(), [System.Text.Encoding]::UTF8)
        [xml]$ssXml = $sr.ReadToEnd(); $sr.Close()
        foreach ($si in $ssXml.SelectNodes("//*[local-name()='si']")) {
            $txt = (($si.SelectNodes(".//*[local-name()='t']") | ForEach-Object { $_.InnerText }) -join '')
            $shared.Add($txt)
        }
    }
    $sheetNames = @()
    $wbEntry = $z.GetEntry('xl/workbook.xml')
    if ($null -ne $wbEntry) {
        $sr = New-Object System.IO.StreamReader($wbEntry.Open(), [System.Text.Encoding]::UTF8)
        [xml]$wbXml = $sr.ReadToEnd(); $sr.Close()
        foreach ($sh in $wbXml.SelectNodes("//*[local-name()='sheet']")) {
            $sheetNames += $sh.GetAttribute('name')
        }
    }
    $sheets = $z.Entries | Where-Object { $_.FullName -match '^xl/worksheets/sheet\d+\.xml$' } | Sort-Object { [int]([regex]::Match($_.FullName, '\d+').Value) }
    $sIdx = 0
    foreach ($shEntry in $sheets) {
        $label = if ($sIdx -lt $sheetNames.Count -and $sheetNames[$sIdx]) { $sheetNames[$sIdx] } else { $shEntry.FullName }
        $sIdx++
        Write-Output "=== Sheet: $label ==="
        $sr = New-Object System.IO.StreamReader($shEntry.Open(), [System.Text.Encoding]::UTF8)
        [xml]$sXml = $sr.ReadToEnd(); $sr.Close()
        $rowCount = 0
        foreach ($r in $sXml.SelectNodes("//*[local-name()='row']")) {
            $rowCount++
            if ($rowCount -gt 150) { Write-Output '... [sheet truncated at 150 rows]'; break }
            $vals = @()
            foreach ($c in $r.SelectNodes("./*[local-name()='c']")) {
                $t = $c.GetAttribute('t')
                $fNode = $c.SelectSingleNode("./*[local-name()='f']")
                $vNode = $c.SelectSingleNode("./*[local-name()='v']")
                $isNode = $c.SelectSingleNode("./*[local-name()='is']")
                if ($null -ne $fNode -and $fNode.InnerText) {
                    $vals += ('=' + $fNode.InnerText)
                } elseif ($t -eq 'inlineStr' -and $null -ne $isNode) {
                    $vals += (($isNode.SelectNodes(".//*[local-name()='t']") | ForEach-Object { $_.InnerText }) -join '')
                } elseif ($null -ne $vNode) {
                    $raw = $vNode.InnerText
                    if ($t -eq 's') {
                        $idx = 0
                        if ([int]::TryParse($raw, [ref]$idx) -and $idx -ge 0 -and $idx -lt $shared.Count) {
                            $vals += $shared[$idx]
                        } else { $vals += $raw }
                    } else { $vals += $raw }
                } else { $vals += '' }
            }
            if (($vals | Where-Object { $_ -ne '' }).Count -gt 0) {
                Write-Output ($vals -join "`t")
            }
        }
    }
} finally { $z.Dispose() }
"#
        }
        "docx" => {
            r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
Add-Type -AssemblyName System.IO.Compression
$fs = New-Object System.IO.FileStream($env:KVDIVE_DOC_PATH, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, ([System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete))
$z = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Read, $false)
try {
    $entry = $z.GetEntry('word/document.xml')
    if ($null -eq $entry) { throw 'word/document.xml not found' }
    $sr = New-Object System.IO.StreamReader($entry.Open(), [System.Text.Encoding]::UTF8)
    [xml]$x = $sr.ReadToEnd(); $sr.Close()
    $body = $x.SelectSingleNode("//*[local-name()='body']")
    if ($null -eq $body) { return }
    $tblIdx = 0
    foreach ($node in $body.ChildNodes) {
        if ($node.LocalName -eq 'p') {
            $txt = (($node.SelectNodes(".//*[local-name()='t']") | ForEach-Object { $_.InnerText }) -join '').Trim()
            if ($txt) {
                $stNode = $node.SelectSingleNode("./*[local-name()='pPr']/*[local-name()='pStyle']")
                $st = if ($null -ne $stNode) { $stNode.GetAttribute('val', 'http://schemas.openxmlformats.org/wordprocessingml/2006/main') } else { '' }
                if ($st -and ($st -match 'Heading|Title|1|2|3')) { Write-Output "[$st] $txt" } else { Write-Output $txt }
            }
        } elseif ($node.LocalName -eq 'tbl') {
            $tblIdx++
            Write-Output "=== Table $tblIdx ==="
            $rc = 0
            foreach ($tr in $node.SelectNodes("./*[local-name()='tr']")) {
                $rc++
                if ($rc -gt 100) { break }
                $cells = @()
                foreach ($tc in $tr.SelectNodes("./*[local-name()='tc']")) {
                    $ct = (($tc.SelectNodes(".//*[local-name()='t']") | ForEach-Object { $_.InnerText }) -join ' ').Trim()
                    $cells += ($ct -replace '\s+', ' ')
                }
                Write-Output ($cells -join "`t")
            }
        }
    }
} finally { $z.Dispose() }
"#
        }
        "pptx" => {
            r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
Add-Type -AssemblyName System.IO.Compression
$fs = New-Object System.IO.FileStream($env:KVDIVE_DOC_PATH, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, ([System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete))
$z = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Read, $false)
try {
    $slides = $z.Entries | Where-Object { $_.FullName -match '^ppt/slides/slide\d+\.xml$' } | Sort-Object { [int]([regex]::Match($_.FullName, '\d+').Value) }
    $total = @($slides).Count
    $idx = 0
    foreach ($sEntry in $slides) {
        $idx++
        Write-Output "=== Slide $idx/$total ==="
        $sr = New-Object System.IO.StreamReader($sEntry.Open(), [System.Text.Encoding]::UTF8)
        [xml]$x = $sr.ReadToEnd(); $sr.Close()
        foreach ($p in $x.SelectNodes("//*[local-name()='p']")) {
            $txt = (($p.SelectNodes(".//*[local-name()='t']") | ForEach-Object { $_.InnerText }) -join '').Trim()
            if ($txt) { Write-Output $txt }
        }
    }
} finally { $z.Dispose() }
"#
        }
        "ods" => {
            r#"
import sys, zipfile, xml.etree.ElementTree as ET
p = sys.argv[1]
ns = {
    "office": "urn:oasis:names:tc:opendocument:xmlns:office:1.0",
    "table": "urn:oasis:names:tc:opendocument:xmlns:table:1.0",
    "text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0",
}
with zipfile.ZipFile(p) as z:
    root = ET.fromstring(z.read("content.xml"))
for tbl in root.findall(".//table:table", ns):
    name = tbl.attrib.get(f"{{{ns['table']}}}name", "Sheet1")
    print(f"=== Sheet: {name} ===")
    row_idx = 0
    for tr in tbl.findall("table:table-row", ns):
        if row_idx >= 150:
            print("... [sheet truncated at 150 rows]")
            break
        row_rep = int(tr.attrib.get(f"{{{ns['table']}}}number-rows-repeated", "1"))
        vals = []
        for tc in tr.findall("table:table-cell", ns):
            col_rep = int(tc.attrib.get(f"{{{ns['table']}}}number-columns-repeated", "1"))
            txt = "".join(tc.itertext()).strip()
            val = tc.attrib.get(f"{{{ns['office']}}}value")
            formula = tc.attrib.get(f"{{{ns['table']}}}formula")
            if formula:
                disp = f"{formula} [{txt or val or ''}]".strip()
            elif txt and val is not None:
                same_num = False
                try:
                    same_num = abs(float(txt) - float(val)) < 1e-9
                except Exception:
                    same_num = (txt == val)
                disp = txt if same_num else f"{txt} [office:value={val}]"
            elif txt:
                disp = txt
            elif val is not None:
                disp = val
            else:
                disp = ""
            eff = min(col_rep, 16) if not disp else min(col_rep, 64)
            vals.extend([disp] * eff)
        while vals and not vals[-1]:
            vals.pop()
        if not vals:
            continue
        for _ in range(min(row_rep, 32)):
            row_idx += 1
            print(f"R{row_idx}\t" + "\t".join(vals))
            if row_idx >= 150:
                break
"#
        }
        "odt" => {
            r#"
import sys, zipfile, xml.etree.ElementTree as ET
p = sys.argv[1]
ns = {
    "style": "urn:oasis:names:tc:opendocument:xmlns:style:1.0",
    "fo": "urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0",
    "text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0",
}
sub_styles, sup_styles = set(), set()
with zipfile.ZipFile(p) as z:
    for xml_name in ("content.xml", "styles.xml"):
        if xml_name not in z.namelist():
            continue
        r = ET.fromstring(z.read(xml_name))
        for st in r.findall(".//style:style", ns):
            sn = st.attrib.get(f"{{{ns['style']}}}name", "")
            tp = st.find("style:text-properties", ns)
            if tp is not None:
                pos = (tp.attrib.get(f"{{{ns['fo']}}}text-position") or "").strip().lower()
                if pos.startswith("sub") or pos.startswith("-"):
                    sub_styles.add(sn)
                elif pos.startswith("super") or (pos and pos[0].isdigit() and not pos.startswith("0%")):
                    sup_styles.add(sn)
    root = ET.fromstring(z.read("content.xml"))
def render(el):
    out = [el.text or ""]
    for ch in el:
        tag = ch.tag.split("}")[-1]
        inner = render(ch)
        if tag == "span":
            sn = ch.attrib.get(f"{{{ns['text']}}}style-name", "")
            if sn in sub_styles:
                out.append(f"<sub>{inner}</sub>")
            elif sn in sup_styles:
                out.append(f"<sup>{inner}</sup>")
            else:
                out.append(inner)
        else:
            out.append(inner)
        if ch.tail:
            out.append(ch.tail)
    return "".join(out)
for para in root.findall(".//text:p", ns):
    t = render(para).strip()
    if t:
        print(t)
"#
        }
        "odp" => {
            r#"
import sys, zipfile, xml.etree.ElementTree as ET
p = sys.argv[1]
ns = {
    "draw": "urn:oasis:names:tc:opendocument:xmlns:drawing:1.0",
    "text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0",
}
with zipfile.ZipFile(p) as z:
    root = ET.fromstring(z.read("content.xml"))
pages = root.findall(".//draw:page", ns)
for idx, pg in enumerate(pages, 1):
    print(f"=== Slide {idx}/{len(pages)} ===")
    for para in pg.findall(".//text:p", ns):
        t = "".join(para.itertext()).strip()
        if t:
            print(t)
"#
        }
        _ => return Err(format!("unsupported office extension '{}'", ext)),
    };
    let path_str = path.to_string_lossy().into_owned();
    run_powershell_encoded(body, &[("KVDIVE_DOC_PATH", &path_str)])
}

#[cfg(windows)]
fn render_pdf_page_winrt(
    pdf_path: &Path,
    png_dir: &Path,
    png_name: &str,
    page_1idx: u32,
) -> Result<PathBuf, String> {
    let script = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
})[0]
$asTaskAction = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncAction'
})[0]
function Await-Op($op, $resType) {
    $t = $asTaskGeneric.MakeGenericMethod($resType).Invoke($null, @($op))
    $t.Wait()
    return $t.Result
}
function Await-Act($act) {
    $t = $asTaskAction.Invoke($null, @($act))
    $t.Wait()
}
$sf = Await-Op ([Windows.Storage.StorageFile, Windows.Storage, ContentType=WindowsRuntime]::GetFileFromPathAsync($env:KVDIVE_PDF_IN)) ([Windows.Storage.StorageFile])
$pdoc = Await-Op ([Windows.Data.Pdf.PdfDocument, Windows.Data.Pdf, ContentType=WindowsRuntime]::LoadFromFileAsync($sf)) ([Windows.Data.Pdf.PdfDocument])
$pgNum = [int]$env:KVDIVE_PDF_PAGE
if ($pgNum -lt 1 -or $pgNum -gt $pdoc.PageCount) {
    throw "page $pgNum out of range (PDF has $($pdoc.PageCount) pages)"
}
$page = $pdoc.GetPage([uint32]($pgNum - 1))
$outFolder = Await-Op ([Windows.Storage.StorageFolder, Windows.Storage, ContentType=WindowsRuntime]::GetFolderFromPathAsync($env:KVDIVE_PNG_DIR)) ([Windows.Storage.StorageFolder])
$outFile = Await-Op ($outFolder.CreateFileAsync($env:KVDIVE_PNG_NAME, [Windows.Storage.CreationCollisionOption]::ReplaceExisting)) ([Windows.Storage.StorageFile])
$stream = Await-Op ($outFile.OpenAsync([Windows.Storage.FileAccessMode]::ReadWrite)) ([Windows.Storage.Streams.IRandomAccessStream])
try {
    $opts = New-Object Windows.Data.Pdf.PdfPageRenderOptions
    $opts.DestinationWidth = [uint32]1400
    Await-Act ($page.RenderToStreamAsync($stream, $opts))
} finally {
    $stream.Dispose()
    $page.Dispose()
}
"#;
    let pdf_s = pdf_path.to_string_lossy().into_owned();
    let dir_s = png_dir.to_string_lossy().into_owned();
    let pg_s = page_1idx.to_string();
    run_powershell_encoded(
        script,
        &[
            ("KVDIVE_PDF_IN", &pdf_s),
            ("KVDIVE_PNG_DIR", &dir_s),
            ("KVDIVE_PNG_NAME", png_name),
            ("KVDIVE_PDF_PAGE", &pg_s),
        ],
    )?;
    let out_path = png_dir.join(png_name);
    if !out_path.is_file() {
        return Err(format!(
            "WinRT PDF renderer did not create {}",
            out_path.display()
        ));
    }
    Ok(out_path)
}

fn find_libreoffice_bin() -> Option<String> {
    if command_on_path("libreoffice") {
        return Some("libreoffice".into());
    }
    if command_on_path("soffice") {
        return Some("soffice".into());
    }
    #[cfg(windows)]
    {
        for p in [
            r"C:\Program Files\LibreOffice\program\soffice.exe",
            r"C:\Program Files (x86)\LibreOffice\program\soffice.exe",
        ] {
            if Path::new(p).is_file() {
                return Some(p.into());
            }
        }
    }
    None
}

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
    rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
    });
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
            if let Ok(out) = hidden_cmd("pdftotext")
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
        let Some(py) = find_python_bin() else {
            return Err(
                "neither pdftotext nor Python (pypdf/pdfplumber) is installed — use preview_doc to visually inspect PDF pages"
                    .to_string(),
            );
        };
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

    let Some(py) = find_python_bin() else {
        #[cfg(windows)]
        {
            return extract_ooxml_via_dotnet(path, ext);
        }
        #[cfg(not(windows))]
        return Err("python3 not found for office document extraction".to_string());
    };
    let script = match ext {
        "xlsx" => {
            r#"
import re, sys, zipfile, xml.etree.ElementTree as ET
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
        names = set(z.namelist())
        shared = []
        if "xl/sharedStrings.xml" in names:
            root = ET.fromstring(z.read("xl/sharedStrings.xml"))
            for si in root.findall(".//{*}si"):
                shared.append("".join(t.text or "" for t in si.findall(".//{*}t")))
        sheet_names = []
        if "xl/workbook.xml" in names:
            wb_root = ET.fromstring(z.read("xl/workbook.xml"))
            for sh in wb_root.findall(".//{*}sheet"):
                sheet_names.append(sh.attrib.get("name", ""))
        sheets = sorted(
            [n for n in z.namelist() if re.match(r"^xl/worksheets/sheet\d+\.xml$", n)],
            key=lambda s: int(re.search(r"(\d+)", s).group(1)),
        )
        for idx, name in enumerate(sheets):
            label = sheet_names[idx] if idx < len(sheet_names) and sheet_names[idx] else name
            print(f"=== Sheet: {label} ===")
            root = ET.fromstring(z.read(name))
            for r in root.findall(".//{*}row")[:150]:
                vals = []
                for c in r.findall("{*}c"):
                    t = c.attrib.get("t", "")
                    f_el = c.find("{*}f")
                    v_el = c.find("{*}v")
                    is_el = c.find("{*}is")
                    if f_el is not None and f_el.text:
                        vals.append("=" + f_el.text)
                    elif t == "inlineStr" and is_el is not None:
                        vals.append("".join(tn.text or "" for tn in is_el.findall(".//{*}t")))
                    elif v_el is not None and v_el.text is not None:
                        vals.append(shared[int(v_el.text)] if t == "s" and int(v_el.text) < len(shared) else v_el.text)
                    else:
                        vals.append("")
                if any(vals):
                    print("\t".join(vals))
"#
        }
        "docx" => {
            r#"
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
"#
        }
        "pptx" => {
            r#"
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
"#
        }
        "ods" => {
            r#"
import sys, zipfile, xml.etree.ElementTree as ET
p = sys.argv[1]
ns = {
    "office": "urn:oasis:names:tc:opendocument:xmlns:office:1.0",
    "table": "urn:oasis:names:tc:opendocument:xmlns:table:1.0",
    "text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0",
}
with zipfile.ZipFile(p) as z:
    root = ET.fromstring(z.read("content.xml"))
for tbl in root.findall(".//table:table", ns):
    name = tbl.attrib.get(f"{{{ns['table']}}}name", "Sheet1")
    print(f"=== Sheet: {name} ===")
    row_idx = 0
    for tr in tbl.findall("table:table-row", ns):
        if row_idx >= 150:
            print("... [sheet truncated at 150 rows]")
            break
        row_rep = int(tr.attrib.get(f"{{{ns['table']}}}number-rows-repeated", "1"))
        vals = []
        for tc in tr.findall("table:table-cell", ns):
            col_rep = int(tc.attrib.get(f"{{{ns['table']}}}number-columns-repeated", "1"))
            txt = "".join(tc.itertext()).strip()
            val = tc.attrib.get(f"{{{ns['office']}}}value")
            formula = tc.attrib.get(f"{{{ns['table']}}}formula")
            if formula:
                disp = f"{formula} [{txt or val or ''}]".strip()
            elif txt and val is not None:
                same_num = False
                try:
                    same_num = abs(float(txt) - float(val)) < 1e-9
                except Exception:
                    same_num = (txt == val)
                disp = txt if same_num else f"{txt} [office:value={val}]"
            elif txt:
                disp = txt
            elif val is not None:
                disp = val
            else:
                disp = ""
            eff = min(col_rep, 16) if not disp else min(col_rep, 64)
            vals.extend([disp] * eff)
        while vals and not vals[-1]:
            vals.pop()
        if not vals:
            continue
        for _ in range(min(row_rep, 32)):
            row_idx += 1
            print(f"R{row_idx}\t" + "\t".join(vals))
            if row_idx >= 150:
                break
"#
        }
        "odt" => {
            r#"
import sys, zipfile, xml.etree.ElementTree as ET
p = sys.argv[1]
ns = {
    "style": "urn:oasis:names:tc:opendocument:xmlns:style:1.0",
    "fo": "urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0",
    "text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0",
}
sub_styles, sup_styles = set(), set()
with zipfile.ZipFile(p) as z:
    for xml_name in ("content.xml", "styles.xml"):
        if xml_name not in z.namelist():
            continue
        r = ET.fromstring(z.read(xml_name))
        for st in r.findall(".//style:style", ns):
            sn = st.attrib.get(f"{{{ns['style']}}}name", "")
            tp = st.find("style:text-properties", ns)
            if tp is not None:
                pos = (tp.attrib.get(f"{{{ns['fo']}}}text-position") or "").strip().lower()
                if pos.startswith("sub") or pos.startswith("-"):
                    sub_styles.add(sn)
                elif pos.startswith("super") or (pos and pos[0].isdigit() and not pos.startswith("0%")):
                    sup_styles.add(sn)
    root = ET.fromstring(z.read("content.xml"))
def render(el):
    out = [el.text or ""]
    for ch in el:
        tag = ch.tag.split("}")[-1]
        inner = render(ch)
        if tag == "span":
            sn = ch.attrib.get(f"{{{ns['text']}}}style-name", "")
            if sn in sub_styles:
                out.append(f"<sub>{inner}</sub>")
            elif sn in sup_styles:
                out.append(f"<sup>{inner}</sup>")
            else:
                out.append(inner)
        else:
            out.append(inner)
        if ch.tail:
            out.append(ch.tail)
    return "".join(out)
for para in root.findall(".//text:p", ns):
    t = render(para).strip()
    if t:
        print(t)
"#
        }
        "odp" => {
            r#"
import sys, zipfile, xml.etree.ElementTree as ET
p = sys.argv[1]
ns = {
    "draw": "urn:oasis:names:tc:opendocument:xmlns:drawing:1.0",
    "text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0",
}
with zipfile.ZipFile(p) as z:
    root = ET.fromstring(z.read("content.xml"))
pages = root.findall(".//draw:page", ns)
for idx, pg in enumerate(pages, 1):
    print(f"=== Slide {idx}/{len(pages)} ===")
    for para in pg.findall(".//text:p", ns):
        t = "".join(para.itertext()).strip()
        if t:
            print(t)
"#
        }
        _ => return Err(format!("unsupported office extension '{}'", ext)),
    };
    run_python_extract(py, script, &path_str)
}

fn python_bin_works(bin: &str) -> bool {
    hidden_cmd(bin)
        .args(["-c", "import sys; print(sys.version_info[0])"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn find_python_bin() -> Option<&'static str> {
    PYTHON_BIN
        .get_or_init(|| {
            if let Ok(env_py) = std::env::var("DIVE_PYTHON") {
                let trimmed = env_py.trim();
                if !trimmed.is_empty() && python_bin_works(trimmed) {
                    return Some(trimmed.to_string());
                }
            }
            #[cfg(windows)]
            let names: &[&str] = &["python", "python3"];
            #[cfg(not(windows))]
            let names: &[&str] = &["python3", "python"];

            if let Some(paths) = std::env::var_os("PATH") {
                #[cfg(windows)]
                let exts: &[&str] = &[".exe", ".cmd", ".bat"];
                #[cfg(not(windows))]
                let exts: &[&str] = &[""];

                for bin in names {
                    for dir in std::env::split_paths(&paths) {
                        #[cfg(windows)]
                        {
                            let dir_low = dir.to_string_lossy().to_ascii_lowercase();
                            if dir_low.contains("\\microsoft\\windowsapps") {
                                continue;
                            }
                        }
                        for ext in exts {
                            let cand = dir.join(format!("{}{}", bin, ext));
                            if cand.is_file() {
                                let s = cand.to_string_lossy().into_owned();
                                if python_bin_works(&s) {
                                    return Some(s);
                                }
                            }
                        }
                    }
                }
            }
            None
        })
        .as_deref()
}

fn run_python_extract(py: &str, script: &str, file_path: &str) -> Result<String, String> {
    let out = hidden_cmd(py)
        .env("PYTHONIOENCODING", "utf-8")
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
    let Some(raw) = args
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return ("error: missing path".into(), true);
    };
    let path = resolve_user_path(raw, default_cwd);
    if is_protected_read_path(&path) {
        return (
            "error: refused to read protected system/credential file".into(),
            true,
        );
    }
    if !path.is_file() {
        return (format!("error: file not found: {}", path.display()), true);
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (text, format_label) = if matches!(
        ext.as_str(),
        "pdf" | "xlsx" | "docx" | "pptx" | "ods" | "odt" | "odp"
    ) {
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
            return (
                format!("error: failed to read file: {}", path.display()),
                true,
            );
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

const AUTO_SNAPSHOT_MAX_BYTES: u64 = 20 * 1024 * 1024;

fn auto_snapshot_enabled() -> bool {
    match std::env::var("DIVE_AUTO_SNAPSHOT") {
        Ok(v) => {
            let t = v.trim();
            t.is_empty()
                || (t != "0" && !t.eq_ignore_ascii_case("false") && !t.eq_ignore_ascii_case("off"))
        }
        Err(_) => true,
    }
}

fn auto_snapshot_with_store(
    store: &SnapshotStore,
    path: &Path,
    reason: &str,
) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > AUTO_SNAPSHOT_MAX_BYTES {
        return None;
    }
    let outcome = store
        .create_snapshot(&[path.to_path_buf()], reason, true)
        .ok()?;
    if outcome.manifest.files.is_empty() {
        return None;
    }
    Some(outcome.manifest.id)
}

fn is_executable_or_shortcut_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "exe"
            | "dll"
            | "msi"
            | "bat"
            | "cmd"
            | "com"
            | "lnk"
            | "app"
            | "sh"
            | "ps1"
            | "vbs"
            | "scr"
            | "pif"
            | "url"
    )
}

/// Pre-open byte buffer for a local file about to be handed to a GUI application (`launch_app`
/// or `open_file`). Capturing bytes *before* launch avoids Windows exclusive-lock sharing errors
/// (e.g. Office locking `.docx`/`.xlsx`), while committing only after the launch succeeds avoids
/// recording spurious snapshots on failed opens.
pub(crate) struct PendingGuiSnapshot {
    path: PathBuf,
    bytes: Vec<u8>,
}

impl PendingGuiSnapshot {
    pub(crate) fn commit_with_store(
        self,
        store: &SnapshotStore,
        tool_name: &str,
    ) -> Option<String> {
        let outcome = store
            .create_snapshot_from_bytes(&self.path, &self.bytes, &format!("auto:{}", tool_name))
            .ok()?;
        if outcome.manifest.files.is_empty() {
            return None;
        }
        Some(outcome.manifest.id)
    }

    pub(crate) fn commit(self, tool_name: &str) -> Option<String> {
        let path_display = self.path.display().to_string();
        let store = SnapshotStore::default_store();
        let snap_id = self.commit_with_store(&store, tool_name)?;
        let _ = AuditLogger::default_logger().record(
            AuditActionKind::FileMutation,
            format!("{}: pre-open GUI snapshot for {}", tool_name, path_display),
            Some(path_display),
            AuditOutcome::Ok,
            Some(snap_id.clone()),
        );
        Some(snap_id)
    }
}

pub(crate) fn capture_pending_gui_snapshot(
    raw: &str,
    default_cwd: Option<&str>,
    require_path_sep: bool,
) -> Option<PendingGuiSnapshot> {
    if !auto_snapshot_enabled() {
        return None;
    }
    let cleaned = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if cleaned.is_empty() {
        return None;
    }
    if require_path_sep {
        let looks_like_path = cleaned.contains('/')
            || cleaned.contains('\\')
            || cleaned.starts_with("~/")
            || (cleaned.len() >= 2 && cleaned.as_bytes()[1] == b':');
        if !looks_like_path {
            return None;
        }
    }
    let path = resolve_user_path(cleaned, default_cwd);
    if is_protected_write_path(&path) || is_executable_or_shortcut_ext(&path) {
        return None;
    }
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() == 0
        || meta.len() > AUTO_SNAPSHOT_MAX_BYTES
    {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    Some(PendingGuiSnapshot { path, bytes })
}

fn auto_snapshot_before_mutation(path: &Path, tool_name: &str) -> Option<String> {
    if !auto_snapshot_enabled() {
        return None;
    }
    let store = SnapshotStore::default_store();
    let snap_id = auto_snapshot_with_store(&store, path, &format!("auto:{}", tool_name))?;
    let _ = AuditLogger::default_logger().record(
        AuditActionKind::FileMutation,
        format!("{}: pre-edit snapshot for {}", tool_name, path.display()),
        Some(path.to_string_lossy().into_owned()),
        AuditOutcome::Ok,
        Some(snap_id.clone()),
    );
    Some(snap_id)
}

pub(crate) fn tool_edit_file(args: &Value, default_cwd: Option<&str>) -> (String, bool) {
    let Some(raw) = args
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return ("error: missing path".into(), true);
    };
    let Some(old_text) = args
        .get("old_text")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    else {
        return ("error: missing or empty old_text".into(), true);
    };
    let Some(new_text) = args.get("new_text").and_then(|v| v.as_str()) else {
        return ("error: missing new_text".into(), true);
    };
    let replace_all = args
        .get("replace_all")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let path = resolve_user_path(raw, default_cwd);
    if let Err(err) = crate::policy::SecurityPolicy::from_env().check_file_mutation(&path, "edit_file") {
        return (format!("error: {err}"), true);
    }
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
            format!(
                "error: {} is a binary file and cannot be text-patched",
                path.display()
            ),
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
    let snapshot_id = auto_snapshot_before_mutation(&path, "edit_file");
    match std::fs::write(&path, updated.as_bytes()) {
        Ok(()) => {
            let mut receipt = json!({
                "ok": true,
                "path": path_str,
                "replacements": if replace_all { count } else { 1 },
                "bytes_before": bytes.len(),
                "bytes_after": updated.len(),
                "gui_lock_file": has_gui_lock_file(&path_str),
            });
            if let Some(sid) = snapshot_id {
                receipt["snapshot_id"] = json!(sid);
            }
            (receipt.to_string(), false)
        }
        Err(e) => (
            format!("error: failed to write {}: {}", path.display(), e),
            true,
        ),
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

/// Extract a character-safe snippet centered around `[byte_start..byte_end]` so matches deep
/// inside long lines (e.g. single-line JSON/HTML) remain clearly visible to the agent.
fn extract_match_snippet(
    line: &str,
    byte_start: usize,
    byte_end: usize,
    radius_chars: usize,
) -> String {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    if chars.len() <= radius_chars * 2 + 20 {
        return line.trim().to_string();
    }
    let start_idx = chars
        .iter()
        .position(|(b, _)| *b >= byte_start)
        .unwrap_or(0);
    let end_idx = chars
        .iter()
        .position(|(b, _)| *b >= byte_end)
        .unwrap_or(chars.len());
    let win_start = start_idx.saturating_sub(radius_chars);
    let win_end = (end_idx + radius_chars).min(chars.len());
    let slice: String = chars[win_start..win_end].iter().map(|(_, c)| *c).collect();
    let trimmed = slice.trim();
    match (win_start > 0, win_end < chars.len()) {
        (true, true) => format!("…{}…", trimmed),
        (true, false) => format!("…{}", trimmed),
        (false, true) => format!("{}…", trimmed),
        (false, false) => trimmed.to_string(),
    }
}

fn is_minified_web_asset(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "html" | "htm" | "js" | "mjs" | "cjs" | "css" | "svg" | "map"
            )
        })
        .unwrap_or(false)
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
    let mut skipped_minified = 0usize;
    const MAX_VISITED: usize = 4000;
    const MAX_DEPTH: usize = 6;
    const MINIFIED_LINE_LIMIT: usize = 16 * 1024;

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
                let web_asset = is_minified_web_asset(&p);
                let mut file_skipped_minified = false;
                for (i, line) in text.lines().enumerate() {
                    if web_asset && line.len() > MINIFIED_LINE_LIMIT {
                        file_skipped_minified = true;
                        continue;
                    }
                    let match_span = if let Some(ref re) = content_re {
                        re.find(line).map(|m| (m.start(), m.end()))
                    } else if let Some(ref low) = content_low {
                        line.to_lowercase()
                            .find(low)
                            .map(|pos| (pos, (pos + low.len()).min(line.len())))
                    } else {
                        None
                    };
                    if let Some((ms, me)) = match_span {
                        let snippet = extract_match_snippet(line, ms, me, 80);
                        matched_lines.push(json!({"line": i + 1, "text": snippet}));
                        if matched_lines.len() >= 3 {
                            break;
                        }
                    }
                }
                if matched_lines.is_empty() {
                    if file_skipped_minified {
                        skipped_minified += 1;
                    }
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
            let rel = p
                .strip_prefix(&root)
                .unwrap_or(&p)
                .to_string_lossy()
                .into_owned();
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
            "skipped_minified_files": skipped_minified,
            "total_matches": total_hits,
            "truncated": truncated,
            "results": results,
        })
        .to_string(),
        false,
    )
}

fn encode_image_to_jpeg_data_url(
    img_path: &Path,
    max_edge: u32,
) -> Result<(String, u32, u32), String> {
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
    let Some(raw) = args
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return ("error: missing path".into(), None, true);
    };
    let page = args
        .get("page")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1) as u32;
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
        return (
            format!("error: failed to create temp dir: {}", e),
            None,
            true,
        );
    }

    let pdf_path = if ext == "pdf" {
        path.clone()
    } else if matches!(
        ext.as_str(),
        "pptx" | "docx" | "xlsx" | "odp" | "odt" | "ods"
    ) {
        if let Some(lo_bin) = find_libreoffice_bin() {
            let lo_prof = tmp_dir.join("lo-profile");
            let norm_prof = lo_prof.to_string_lossy().replace('\\', "/");
            let prof_uri = if norm_prof.starts_with('/') {
                format!("file://{}", norm_prof)
            } else {
                format!("file:///{}", norm_prof)
            };
            let status = hidden_cmd(&lo_bin)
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
                    return (
                        format!("error: failed to spawn {}: {}", lo_bin, e),
                        None,
                        true,
                    );
                }
            }
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("doc");
            let candidate = tmp_dir.join(format!("{}.pdf", stem));
            if candidate.is_file() {
                candidate
            } else {
                let found = std::fs::read_dir(&tmp_dir).ok().and_then(|mut rd| {
                    rd.find_map(|e| {
                        let p = e.ok()?.path();
                        (p.extension().and_then(|x| x.to_str()) == Some("pdf")).then_some(p)
                    })
                });
                match found {
                    Some(p) => p,
                    None => {
                        let _ = std::fs::remove_dir_all(&tmp_dir);
                        return (
                            "error: PDF output not found after libreoffice conversion".into(),
                            None,
                            true,
                        );
                    }
                }
            }
        } else {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return (
                "error: libreoffice/soffice not found for headless office-to-PDF preview; use open_file + screenshot to visually inspect this document or install LibreOffice"
                    .into(),
                None,
                true,
            );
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

    let png_path = if command_on_path("pdftoppm") {
        let prefix = tmp_dir.join("page");
        let page_s = page.to_string();
        let render = hidden_cmd("pdftoppm")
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
        match render {
            Ok(o) if o.status.success() => std::fs::read_dir(&tmp_dir).ok().and_then(|mut rd| {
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
                return (
                    format!("error: failed to spawn pdftoppm: {}", e),
                    None,
                    true,
                );
            }
        }
    } else {
        #[cfg(windows)]
        {
            match render_pdf_page_winrt(&pdf_path, &tmp_dir, "page.png", page) {
                Ok(p) => Some(p),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&tmp_dir);
                    return (
                        format!("error: WinRT PDF preview failed: {}", e),
                        None,
                        true,
                    );
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return ("error: pdftoppm not found on PATH".into(), None, true);
        }
    };

    let Some(png) = png_path else {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return (
            format!(
                "error: page {} could not be rendered (check page count)",
                page
            ),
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
    let Some(raw) = args
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return ("error: missing path".into(), true);
    };
    let Some(content) = args.get("content").and_then(|v| v.as_str()) else {
        return ("error: missing content".into(), true);
    };
    let append = args
        .get("append")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let path = resolve_user_path(raw, default_cwd);
    if let Err(err) = crate::policy::SecurityPolicy::from_env().check_file_mutation(&path, "write_file") {
        return (format!("error: {err}"), true);
    }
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
    let snapshot_id = if existed && path.is_file() {
        auto_snapshot_before_mutation(&path, "write_file")
    } else {
        None
    };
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
            let size = std::fs::metadata(&path)
                .map(|m| m.len())
                .unwrap_or(content.len() as u64);
            let gui_lock = has_gui_lock_file(&path_str);
            let mut receipt = json!({
                "ok": true,
                "path": path_str,
                "bytes_written": content.len(),
                "file_size": size,
                "created": !existed,
                "append": append,
                "gui_lock_file": gui_lock,
            });
            if let Some(sid) = snapshot_id {
                receipt["snapshot_id"] = json!(sid);
            }
            (receipt.to_string(), false)
        }
        Err(e) => (
            format!("error: failed to write {}: {}", path.display(), e),
            true,
        ),
    }
}

/// Safely move or rename a single regular local file (never deletes files or directories,
/// rejects symlinks, protected system paths, and GUI write-locked files, auto-creates
/// destination subdirectories, and records a pre-overwrite rollback snapshot + audit entry).
pub(crate) fn tool_move_file(args: &Value, default_cwd: Option<&str>) -> (String, bool) {
    let Some(raw_src) = args
        .get("source")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return ("error: missing source path".into(), true);
    };
    let Some(raw_dst) = args
        .get("destination")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return ("error: missing destination path".into(), true);
    };
    let overwrite = args
        .get("overwrite")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let src = resolve_user_path(raw_src, default_cwd);
    let policy = crate::policy::SecurityPolicy::from_env();
    if let Err(err) = policy.check_file_mutation(&src, "move_file") {
        return (format!("error: {err}"), true);
    }
    if is_protected_write_path(&src) {
        return (
            format!("error: refused to move protected path: {}", src.display()),
            true,
        );
    }
    let Ok(src_meta) = std::fs::symlink_metadata(&src) else {
        return (
            format!("error: source file not found: {}", src.display()),
            true,
        );
    };
    if src_meta.file_type().is_symlink() {
        return (
            format!("error: refused to move symlink: {}", src.display()),
            true,
        );
    }
    if !src_meta.is_file() {
        return (
            format!(
                "error: move_file only moves regular files (got non-file {})",
                src.display()
            ),
            true,
        );
    }
    let src_str = src.to_string_lossy().into_owned();
    if is_file_write_locked(&src_str) {
        return (
            json!({
                "ok": false,
                "source": src_str,
                "write_locked_by_app": true,
                "error": "source file is exclusively locked by a running GUI application"
            })
            .to_string(),
            true,
        );
    }
    let Some(src_name) = src.file_name() else {
        return (
            format!("error: cannot determine filename for {}", src.display()),
            true,
        );
    };

    let dst_raw_trimmed = raw_dst.trim();
    let dst_hint_dir = dst_raw_trimmed.ends_with('/') || dst_raw_trimmed.ends_with('\\');
    let dst_base = resolve_user_path(dst_raw_trimmed, default_cwd);
    let dst_missing = std::fs::symlink_metadata(&dst_base).is_err();
    let dst_is_dotfile = dst_base
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|s| s.starts_with('.'));
    let inferred_new_dir = !dst_hint_dir
        && dst_missing
        && src.extension().is_some()
        && dst_base.extension().is_none()
        && !dst_is_dotfile;
    let dest_path = if dst_hint_dir || dst_base.is_dir() || inferred_new_dir {
        dst_base.join(src_name)
    } else {
        dst_base
    };

    if let Err(err) = policy.check_file_mutation(&dest_path, "move_file") {
        return (format!("error: {err}"), true);
    }
    if is_protected_write_path(&dest_path) {
        return (
            format!(
                "error: refused to move into protected destination: {}",
                dest_path.display()
            ),
            true,
        );
    }
    if src == dest_path {
        return (
            json!({
                "ok": true,
                "source": src_str,
                "destination": dest_path.to_string_lossy(),
                "bytes": src_meta.len(),
                "unchanged": true
            })
            .to_string(),
            false,
        );
    }

    let mut overwritten = false;
    let mut snapshot_id = None;
    if let Ok(dst_meta) = std::fs::symlink_metadata(&dest_path) {
        if dst_meta.file_type().is_symlink() || dst_meta.is_dir() {
            return (
                format!(
                    "error: destination exists as symlink or directory: {}",
                    dest_path.display()
                ),
                true,
            );
        }
        if !overwrite {
            return (
                format!(
                    "error: destination already exists: {} (pass overwrite=true to replace)",
                    dest_path.display()
                ),
                true,
            );
        }
        let dst_str = dest_path.to_string_lossy().into_owned();
        if is_file_write_locked(&dst_str) {
            return (
                json!({
                    "ok": false,
                    "destination": dst_str,
                    "write_locked_by_app": true,
                    "error": "destination file is exclusively locked by a running GUI application"
                })
                .to_string(),
                true,
            );
        }
        snapshot_id = auto_snapshot_before_mutation(&dest_path, "move_file");
        overwritten = true;
    }

    if let Some(parent) = dest_path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return (
                    format!("error: failed to create destination directory: {}", e),
                    true,
                );
            }
        }
    }

    let expected_len = src_meta.len();
    let move_res = match std::fs::rename(&src, &dest_path) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Cross-device/volume fallback: copy, verify length, then remove original.
            std::fs::copy(&src, &dest_path).and_then(|copied| {
                if copied != expected_len {
                    let _ = std::fs::remove_file(&dest_path);
                    return Err(std::io::Error::other(format!(
                        "copied {} bytes, expected {}",
                        copied, expected_len
                    )));
                }
                std::fs::remove_file(&src)
            })
        }
    };

    match move_res {
        Ok(()) => {
            let dst_str = dest_path.to_string_lossy().into_owned();
            let _ = AuditLogger::default_logger().record(
                AuditActionKind::FileMutation,
                format!("move_file: {} -> {}", src.display(), dest_path.display()),
                Some(dst_str.clone()),
                AuditOutcome::Ok,
                snapshot_id.clone(),
            );

            let mut receipt = json!({
                "ok": true,
                "source": src_str,
                "destination": dst_str,
                "bytes": expected_len,
                "overwritten": overwritten,
            });
            if let Some(sid) = snapshot_id {
                receipt["snapshot_id"] = json!(sid);
            }
            if inferred_new_dir {
                receipt["inferred_directory"] = json!(true);
            }
            (receipt.to_string(), false)
        }
        Err(e) => (
            format!(
                "error: failed to move {} to {}: {}",
                src.display(),
                dest_path.display(),
                e
            ),
            true,
        ),
    }
}

pub(crate) fn find_already_open_file_window<'a>(
    path: &Path,
    windows: &'a [crate::types::WindowInfo],
) -> Option<&'a crate::types::WindowInfo> {
    if !path.is_file() {
        return None;
    }
    let file_name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    if file_name.is_empty() {
        return None;
    }
    if let Some(w) = windows.iter().find(|w| {
        !w.is_self_window() && w.title.to_ascii_lowercase().contains(&file_name)
    }) {
        return Some(w);
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if stem.len() >= 4 {
        if let Some(w) = windows.iter().find(|w| {
            if w.is_self_window() {
                return false;
            }
            let title = w.title.trim().to_ascii_lowercase();
            let Some(rest) = title.strip_prefix(&stem) else {
                return false;
            };
            rest.is_empty()
                || rest.starts_with(" - ")
                || rest.starts_with(" — ")
                || rest.starts_with(" – ")
                || rest.starts_with('.')
                || rest.starts_with(" [")
        }) {
            return Some(w);
        }
    }
    None
}

pub(crate) async fn tool_open_file(
    args: &Value,
    default_cwd: Option<&str>,
    backend: &dyn DesktopBackend,
) -> (String, bool) {
    let Some(raw) = args
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    else {
        return ("error: missing path".into(), true);
    };
    let path = resolve_user_path(raw, default_cwd);
    if !path.exists() {
        return (
            format!("error: path does not exist: {}", path.display()),
            true,
        );
    }
    let pre_windows = backend.list_windows(false, false).await.unwrap_or_default();
    if let Some(existing) = find_already_open_file_window(&path, &pre_windows) {
        let _ = backend
            .window_action(existing, crate::types::WindowAction::Focus)
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        return (
            json!({
                "ok": true,
                "already_open": true,
                "focused_existing_window": true,
                "window_id": existing.id,
                "path": path.to_string_lossy(),
                "active_title": existing.title,
                "active_app": existing.name,
            })
            .to_string(),
            false,
        );
    }
    let pending_snap = if path.is_file() {
        capture_pending_gui_snapshot(&path.to_string_lossy(), None, false)
    } else {
        None
    };
    if !open_in_default_viewer(&path) {
        return (
            format!(
                "error: failed to launch default viewer for {}",
                path.display()
            ),
            true,
        );
    }
    tokio::time::sleep(Duration::from_millis(850)).await;
    let post_windows = backend.list_windows(false, false).await.unwrap_or_default();
    let pre_ids: std::collections::HashSet<&str> =
        pre_windows.iter().map(|w| w.id.as_str()).collect();
    let active = post_windows.iter().find(|w| w.active && !w.min);
    let any_new = post_windows
        .iter()
        .any(|w| !w.is_self_window() && !w.min && !pre_ids.contains(w.id.as_str()));
    let matched_after = find_already_open_file_window(&path, &post_windows).is_some();
    let (active_title, active_app) = active
        .map(|w| (w.title.clone(), w.name.clone()))
        .unwrap_or_default();
    if path.is_file()
        && (active_app.eq_ignore_ascii_case("OpenWith")
            || (active_app.is_empty() && !any_new && !matched_after))
    {
        return (
            format!(
                "error: no default application opened '{}' (the file type may have no registered default viewer on this system); launch a specific editor or viewer application first and open the file there",
                path.display()
            ),
            true,
        );
    }
    let snapshot_id = pending_snap.and_then(|s| s.commit("open_file"));
    let mut receipt = json!({
        "ok": true,
        "path": path.to_string_lossy(),
        "active_title": active_title,
        "active_app": active_app,
    });
    if let Some(sid) = snapshot_id {
        receipt["snapshot_id"] = json!(sid);
    }
    (receipt.to_string(), false)
}

#[derive(Debug, Clone, PartialEq)]
enum CalcTok {
    Num(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
    Comma,
}

fn normalize_calc_expr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '×' | '＊' => out.push('*'),
            '÷' | '／' => out.push('/'),
            '−' | '–' | '—' | '－' => out.push('-'),
            '＋' => out.push('+'),
            '，' => out.push(','),
            '（' => out.push('('),
            '）' => out.push(')'),
            _ => out.push(ch),
        }
    }
    out
}

fn tokenize_calc(src: &str) -> Result<Vec<CalcTok>, String> {
    let mut tokens = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'+' => {
                tokens.push(CalcTok::Plus);
                i += 1;
            }
            b'-' => {
                tokens.push(CalcTok::Minus);
                i += 1;
            }
            b'*' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    tokens.push(CalcTok::Caret);
                    i += 2;
                } else {
                    tokens.push(CalcTok::Star);
                    i += 1;
                }
            }
            b'/' => {
                tokens.push(CalcTok::Slash);
                i += 1;
            }
            b'%' => {
                tokens.push(CalcTok::Percent);
                i += 1;
            }
            b'^' => {
                tokens.push(CalcTok::Caret);
                i += 1;
            }
            b'(' => {
                tokens.push(CalcTok::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(CalcTok::RParen);
                i += 1;
            }
            b',' => {
                tokens.push(CalcTok::Comma);
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                let mut saw_dot = false;
                let mut saw_exp = false;
                let mut buf = String::new();
                while i < bytes.len() {
                    let c = bytes[i];
                    if c.is_ascii_digit() {
                        buf.push(c as char);
                        i += 1;
                    } else if c == b'_' {
                        i += 1;
                    } else if c == b'.' && !saw_dot && !saw_exp {
                        saw_dot = true;
                        buf.push('.');
                        i += 1;
                    } else if (c == b'e' || c == b'E') && !saw_exp && !buf.is_empty() {
                        saw_exp = true;
                        buf.push('e');
                        i += 1;
                        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                            buf.push(bytes[i] as char);
                            i += 1;
                        }
                    } else {
                        break;
                    }
                }
                let val = buf
                    .parse::<f64>()
                    .map_err(|_| format!("invalid number '{}' at offset {}", &src[start..i], start))?;
                tokens.push(CalcTok::Num(val));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                {
                    i += 1;
                }
                tokens.push(CalcTok::Ident(src[start..i].to_ascii_lowercase()));
            }
            _ => {
                return Err(format!(
                    "unexpected character '{}' at offset {}",
                    src[i..].chars().next().unwrap_or('?'),
                    i
                ));
            }
        }
    }
    Ok(tokens)
}

struct CalcParser<'a> {
    toks: &'a [CalcTok],
    pos: usize,
    depth: usize,
}

impl<'a> CalcParser<'a> {
    const MAX_DEPTH: usize = 64;
    const MAX_ARGS: usize = 256;

    fn peek(&self) -> Option<&CalcTok> {
        self.toks.get(self.pos)
    }

    fn parse_expr(&mut self) -> Result<f64, String> {
        if self.depth >= Self::MAX_DEPTH {
            return Err("expression nesting too deep".into());
        }
        self.depth += 1;
        let res = self.parse_add();
        self.depth -= 1;
        res
    }

    fn parse_add(&mut self) -> Result<f64, String> {
        let mut lhs = self.parse_mul()?;
        loop {
            match self.peek() {
                Some(CalcTok::Plus) => {
                    self.pos += 1;
                    lhs += self.parse_mul()?;
                }
                Some(CalcTok::Minus) => {
                    self.pos += 1;
                    lhs -= self.parse_mul()?;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<f64, String> {
        let mut lhs = self.parse_unary()?;
        loop {
            match self.peek() {
                Some(CalcTok::Star) => {
                    self.pos += 1;
                    lhs *= self.parse_unary()?;
                }
                Some(CalcTok::Slash) => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    if rhs == 0.0 {
                        return Err("division by zero".into());
                    }
                    lhs /= rhs;
                }
                Some(CalcTok::Percent) => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    if rhs == 0.0 {
                        return Err("modulo by zero".into());
                    }
                    lhs %= rhs;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<f64, String> {
        match self.peek() {
            Some(CalcTok::Plus) => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(CalcTok::Minus) => {
                self.pos += 1;
                Ok(-self.parse_unary()?)
            }
            _ => self.parse_pow(),
        }
    }

    fn parse_pow(&mut self) -> Result<f64, String> {
        let base = self.parse_primary()?;
        if matches!(self.peek(), Some(CalcTok::Caret)) {
            self.pos += 1;
            let exp = self.parse_unary()?;
            Ok(base.powf(exp))
        } else {
            Ok(base)
        }
    }

    fn parse_primary(&mut self) -> Result<f64, String> {
        match self.peek().cloned() {
            Some(CalcTok::Num(v)) => {
                self.pos += 1;
                Ok(v)
            }
            Some(CalcTok::LParen) => {
                self.pos += 1;
                let v = self.parse_expr()?;
                if !matches!(self.peek(), Some(CalcTok::RParen)) {
                    return Err("missing closing ')'".into());
                }
                self.pos += 1;
                Ok(v)
            }
            Some(CalcTok::Ident(name)) => {
                self.pos += 1;
                if name == "pi" && !matches!(self.peek(), Some(CalcTok::LParen)) {
                    return Ok(std::f64::consts::PI);
                }
                if name == "e" && !matches!(self.peek(), Some(CalcTok::LParen)) {
                    return Ok(std::f64::consts::E);
                }
                if !matches!(self.peek(), Some(CalcTok::LParen)) {
                    return Err(format!("unknown identifier '{}'", name));
                }
                self.pos += 1;
                let mut args = Vec::new();
                if !matches!(self.peek(), Some(CalcTok::RParen)) {
                    loop {
                        if args.len() >= Self::MAX_ARGS {
                            return Err("too many function arguments".into());
                        }
                        args.push(self.parse_expr()?);
                        if matches!(self.peek(), Some(CalcTok::Comma)) {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                }
                if !matches!(self.peek(), Some(CalcTok::RParen)) {
                    return Err(format!("missing ')' after {}()", name));
                }
                self.pos += 1;
                eval_calc_fn(&name, &args)
            }
            _ => Err("expected number, function, or '('".into()),
        }
    }
}

fn eval_calc_fn(name: &str, args: &[f64]) -> Result<f64, String> {
    match name {
        "sum" => {
            if args.is_empty() {
                return Err("sum() requires at least 1 argument".into());
            }
            Ok(args.iter().copied().sum())
        }
        "avg" | "mean" => {
            if args.is_empty() {
                return Err(format!("{}() requires at least 1 argument", name));
            }
            Ok(args.iter().copied().sum::<f64>() / (args.len() as f64))
        }
        "min" => args
            .iter()
            .copied()
            .reduce(f64::min)
            .ok_or_else(|| "min() requires at least 1 argument".into()),
        "max" => args
            .iter()
            .copied()
            .reduce(f64::max)
            .ok_or_else(|| "max() requires at least 1 argument".into()),
        "count" => Ok(args.len() as f64),
        "abs" => {
            if args.len() != 1 {
                return Err("abs() requires exactly 1 argument".into());
            }
            Ok(args[0].abs())
        }
        "floor" => {
            if args.len() != 1 {
                return Err("floor() requires exactly 1 argument".into());
            }
            Ok(args[0].floor())
        }
        "ceil" => {
            if args.len() != 1 {
                return Err("ceil() requires exactly 1 argument".into());
            }
            Ok(args[0].ceil())
        }
        "sqrt" => {
            if args.len() != 1 {
                return Err("sqrt() requires exactly 1 argument".into());
            }
            if args[0] < 0.0 {
                return Err("sqrt() of negative number".into());
            }
            Ok(args[0].sqrt())
        }
        "round" => match args.len() {
            1 => Ok(args[0].round()),
            2 => {
                let digits = args[1].round() as i32;
                if !(-12..=12).contains(&digits) {
                    return Err("round() precision must be between -12 and 12".into());
                }
                let factor = 10_f64.powi(digits);
                Ok((args[0] * factor).round() / factor)
            }
            _ => Err("round() requires 1 or 2 arguments".into()),
        },
        _ => Err(format!("unknown function '{}'", name)),
    }
}

fn format_calc_number(mut val: f64) -> String {
    if val == 0.0 {
        val = 0.0; // normalize -0.0
    }
    if val.abs() < 1e15 && (val - val.round()).abs() < 1e-11 {
        return format!("{}", val.round() as i64);
    }
    let s = format!("{:.10}", val);
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" || trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Safe, zero-side-effect pure-Rust arithmetic & aggregation evaluator so the agent never
/// has to rely on fragile mental math when shell execution is disabled (`DIVE_SHELL=0`).
pub(crate) fn tool_calc(args: &Value) -> (String, bool) {
    let Some(raw) = args
        .get("expression")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ("error: missing non-empty expression".into(), true);
    };
    if raw.chars().count() > 2048 {
        return ("error: expression exceeds 2048 character limit".into(), true);
    }
    let normalized = normalize_calc_expr(raw);
    let toks = match tokenize_calc(&normalized) {
        Ok(t) if !t.is_empty() => t,
        Ok(_) => return ("error: empty expression".into(), true),
        Err(e) => return (format!("error: {}", e), true),
    };
    let mut parser = CalcParser {
        toks: &toks,
        pos: 0,
        depth: 0,
    };
    let val = match parser.parse_expr() {
        Ok(v) => v,
        Err(e) => return (format!("error: {}", e), true),
    };
    if parser.pos != toks.len() {
        return ("error: unexpected trailing tokens in expression".into(), true);
    }
    if !val.is_finite() {
        return ("error: arithmetic result is not finite (overflow or NaN)".into(), true);
    }
    let formatted = format_calc_number(val);
    let json_num = formatted
        .parse::<i64>()
        .map(|n| json!(n))
        .or_else(|_| formatted.parse::<f64>().map(|f| json!(f)))
        .unwrap_or_else(|_| json!(val));
    (
        json!({
            "ok": true,
            "expression": raw,
            "result": formatted,
            "value": json_num,
        })
        .to_string(),
        false,
    )
}

fn is_disallowed_fetch_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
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
    let Some(raw_url) = args
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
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
    if !allow_local_for_test {
        if let Err(err) = crate::policy::SecurityPolicy::from_env().check_fetch_host(host) {
            return (format!("error: {err}"), true);
        }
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
            return Err(anyhow::anyhow!(
                "redirected to disallowed local/private host"
            ));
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
    if ct_low.contains("application/pdf")
        || ct_low.starts_with("image/")
        || ct_low.contains("octet-stream")
    {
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
        || (!ct_low.contains("xml")
            && !ct_low.contains("json")
            && raw_text.trim_start().starts_with("<!DOCTYPE"));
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

            #[cfg(windows)]
            {
                parts.push("OOXML read_file=[native .NET ZipFile (.xlsx/.docx/.pptx)]".into());
                if find_libreoffice_bin().is_some() && !cli_found.contains(&"libreoffice") {
                    parts.push("Office preview=[LibreOffice]".into());
                }
                if !cli_found.contains(&"pdftoppm") {
                    parts.push("PDF preview=[WinRT Windows.Data.Pdf]".into());
                }
            }

            if let Some(py) = find_python_bin() {
                let script = "import importlib.util as u; mods=['openpyxl','xlsxwriter','docx','pptx','pandas','matplotlib','pypdf','pdfplumber','reportlab','bs4','markdown','tabulate','PIL']; print(','.join(m for m in mods if u.find_spec(m)))";
                if let Ok(out) = hidden_cmd(py)
                    .args(["-c", script])
                    .output()
                {
                    if out.status.success() {
                        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        if !s.is_empty() {
                            parts.push(format!("Python=[{}]", s.replace(',', ", ")));
                        }
                    }
                }
            }

            #[cfg(windows)]
            parts.push(
                "CJK font=\"Microsoft YaHei\" (Windows built-in CJK font)".into(),
            );

            #[cfg(not(windows))]
            if command_on_path("fc-list") {
                if let Ok(out) = hidden_cmd("fc-list")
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
    #[test]
    fn find_already_open_file_window_matches_filename_and_stem_safely() {
        let dir = std::env::temp_dir().join("kvdive_open_file_test");
        let _ = std::fs::create_dir_all(&dir);
        let target = dir.join("GitHub_Summary.docx");
        std::fs::write(&target, b"test").unwrap();

        let mk = |id: &str, title: &str, app: &str| crate::types::WindowInfo {
            id: id.into(),
            pid: 100,
            title: title.into(),
            name: app.into(),
            ..Default::default()
        };
        let wins = vec![
            mk("1", "kvmem/kvdive - Browser", "browser"),
            mk("2", "GitHub_Summary.docx - LibreOffice Writer", "soffice.bin"),
        ];
        let matched = super::find_already_open_file_window(&target, &wins);
        assert_eq!(matched.map(|w| w.id.as_str()), Some("2"));

        let wins_stem = vec![mk("3", "GitHub_Summary - Document Editor", "doc-editor")];
        let matched_stem = super::find_already_open_file_window(&target, &wins_stem);
        assert_eq!(matched_stem.map(|w| w.id.as_str()), Some("3"));

        let wins_none = vec![mk("4", "Other_Notes.docx - LibreOffice Writer", "soffice.bin")];
        assert!(super::find_already_open_file_window(&target, &wins_none).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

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

        // Long single-line file: match deep in the line must appear in centered snippet
        let long_prefix = "x".repeat(2500);
        let long_suffix = "y".repeat(2500);
        std::fs::write(
            dir.join("long_data.txt"),
            format!("{}Release Code: ZETA-9901{}", long_prefix, long_suffix),
        )
        .unwrap();
        // Minified 24KB single-line HTML bundle must be skipped rather than polluting results
        std::fs::write(
            dir.join("bundle.html"),
            format!("<script>{}Release Code: NOISE-0000{}</script>", "a".repeat(20_000), "b".repeat(5_000)),
        )
        .unwrap();
        let (lsout, lserr) = tool_search_files(
            &json!({"path": ".", "content_pattern": "Release Code:\\s*[A-Z0-9-]+"}),
            Some(&dir_s),
        );
        assert!(!lserr, "long-line search_files failed: {}", lsout);
        let lsv: Value = serde_json::from_str(&lsout).unwrap();
        assert_eq!(lsv["total_matches"], 1, "minified HTML bundle should be skipped");
        assert_eq!(lsv["skipped_minified_files"], 1);
        let snip = lsv["results"][0]["matches"][0]["text"].as_str().unwrap_or("");
        assert!(
            snip.contains("Release Code: ZETA-9901"),
            "snippet must center on match instead of line prefix: {}",
            snip
        );

        // preview_doc on PNG image
        let img = image::RgbImage::from_pixel(32, 24, image::Rgb([30, 120, 210]));
        let png_p = dir.join("sample.png");
        img.save(&png_p).unwrap();
        let (pout, pimg, perr) =
            tool_preview_doc(&json!({"path": "sample.png"}), Some(&dir_s), 512);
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
                let body =
                    "<html><body><h1>Demo Paper</h1><p>Full-duplex streaming.</p></body></html>";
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
        assert!(v["text"]
            .as_str()
            .unwrap()
            .contains("Full-duplex streaming."));
    }

    #[cfg(windows)]
    #[test]
    fn windows_native_ooxml_read_winrt_pdf_preview_and_python_stub_filter() {
        // 1. Never return broken Microsoft Store WindowsApps python stub
        if let Some(py) = find_python_bin() {
            assert!(
                !py.to_ascii_lowercase().contains("\\microsoft\\windowsapps"),
                "must skip WindowsApps Store stub, got {py}"
            );
        }

        // 2. Toolchain summary includes Windows CJK font info
        let tc = detect_office_toolchain();
        assert!(tc.contains("Microsoft YaHei"), "unexpected toolchain: {tc}");

        // 3. Create minimal valid .docx, .xlsx, .pptx, and .pdf via .NET / raw bytes
        let dir = std::env::temp_dir().join(format!("kv-win-office-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().into_owned();

        let mk_script = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
function Write-Zip($zipPath, $entries) {
    $z = [System.IO.Compression.ZipFile]::Open($zipPath, 'Create')
    try {
        foreach ($k in $entries.Keys) {
            $e = $z.CreateEntry($k)
            $sw = New-Object System.IO.StreamWriter($e.Open(), [System.Text.Encoding]::UTF8)
            $sw.Write($entries[$k])
            $sw.Close()
        }
    } finally { $z.Dispose() }
}
Write-Zip (Join-Path $env:D 'sample.docx') @{
    'word/document.xml' = '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>季度汇报 286500</w:t></w:r></w:p></w:body></w:document>'
}
Write-Zip (Join-Path $env:D 'sample.xlsx') @{
    'xl/workbook.xml' = '<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheets><sheet name="Sales" sheetId="1"/></sheets></workbook>'
    'xl/sharedStrings.xml' = '<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>总计</t></si></sst>'
    'xl/worksheets/sheet1.xml' = '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><f>SUM(B2:B3)</f><v>420</v></c></row></sheetData></worksheet>'
}
Write-Zip (Join-Path $env:D 'sample.pptx') @{
    'ppt/slides/slide1.xml' = '<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Q3 Review Slide</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>'
}
"#;
        run_powershell_encoded(mk_script, &[("D", &dir_s)]).expect("create test OOXML files");

        let (dout, derr) = tool_read_file(&json!({"path": "sample.docx"}), Some(&dir_s));
        assert!(!derr, "docx read failed: {dout}");
        assert!(dout.contains("季度汇报 286500"), "docx out: {dout}");

        let (xout, xerr) = tool_read_file(&json!({"path": "sample.xlsx"}), Some(&dir_s));
        assert!(!xerr, "xlsx read failed: {xout}");
        assert!(
            xout.contains("Sales") && xout.contains("总计") && xout.contains("=SUM(B2:B3)"),
            "xlsx out: {xout}"
        );

        let (pout, perr) = tool_read_file(&json!({"path": "sample.pptx"}), Some(&dir_s));
        assert!(!perr, "pptx read failed: {pout}");
        assert!(
            pout.contains("Slide 1/1") && pout.contains("Q3 Review Slide"),
            "pptx out: {pout}"
        );

        // 4. Minimal valid 1-page PDF preview via native WinRT Windows.Data.Pdf
        let pdf_bytes = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 200]>>endobj\nxref\n0 4\n0000000000 65535 f \n0000000009 00000 n \n0000000056 00000 n \n0000000111 00000 n \ntrailer<</Size 4/Root 1 0 R>>\nstartxref\n181\n%%EOF\n";
        std::fs::write(dir.join("sample.pdf"), pdf_bytes).unwrap();
        let (pv_out, pv_img, pv_err) =
            tool_preview_doc(&json!({"path": "sample.pdf", "page": 1}), Some(&dir_s), 512);
        assert!(!pv_err, "pdf preview failed: {pv_out}");
        assert!(
            pv_img
                .as_deref()
                .map(|s| s.starts_with("data:image/jpeg;base64,"))
                .unwrap_or(false),
            "expected jpeg preview data url"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn read_file_extracts_odf_ods_odt_subscripts_and_odp_slides() {
        let dir = std::env::temp_dir().join(format!("kv-odf-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().into_owned();

        let py = find_python_bin().expect("python3 available on linux/mac");
        let mk_script = r#"
import sys, zipfile
from pathlib import Path
d = Path(sys.argv[1])
def wzip(p, mime, xml):
    with zipfile.ZipFile(p, "w") as z:
        z.writestr("mimetype", mime)
        z.writestr("content.xml", xml)
wzip(d / "sheet.ods", "application/vnd.oasis.opendocument.spreadsheet", '''<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
 xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
 xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
 <office:body><office:spreadsheet><table:table table:name="Budget">
  <table:table-row>
   <table:table-cell office:value-type="string"><text:p>合计</text:p></table:table-cell>
   <table:table-cell office:value-type="float" office:value="420" table:formula="of:=SUM([.B2:.B5])"><text:p>420</text:p></table:table-cell>
  </table:table-row>
  <table:table-row>
   <table:table-cell office:value-type="string"><text:p>工时</text:p></table:table-cell>
   <table:table-cell office:value-type="float" office:value="38"><text:p>52</text:p></table:table-cell>
  </table:table-row>
 </table:table></office:spreadsheet></office:body>
</office:document-content>''')
wzip(d / "chem.odt", "application/vnd.oasis.opendocument.text", '''<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
 xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
 xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0"
 xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
 <office:automatic-styles><style:style style:name="Sub1" style:family="text"><style:text-properties fo:text-position="sub 58%"/></style:style></office:automatic-styles>
 <office:body><office:text><text:p>水是 H<text:span text:style-name="Sub1">2</text:span>O</text:p></office:text></office:body>
</office:document-content>''')
wzip(d / "deck.odp", "application/vnd.oasis.opendocument.presentation", '''<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
 xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
 xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
 <office:body><office:presentation>
  <draw:page draw:name="page1"><draw:frame><draw:text-box><text:p>封面标题</text:p></draw:text-box></draw:frame></draw:page>
  <draw:page draw:name="page2"><draw:frame><draw:text-box><text:p>下季度目标</text:p></draw:text-box></draw:frame></draw:page>
 </office:presentation></office:body>
</office:document-content>''')
"#;
        run_python_extract(py, mk_script, &dir_s).expect("create ODF fixtures");

        let (sout, serr) = tool_read_file(&json!({"path": "sheet.ods"}), Some(&dir_s));
        assert!(!serr, "ods failed: {sout}");
        assert!(
            sout.contains("Budget")
                && sout.contains("SUM")
                && sout.contains("420")
                && sout.contains("52 [office:value=38]"),
            "ods: {sout}"
        );

        let (tout, terr) = tool_read_file(&json!({"path": "chem.odt"}), Some(&dir_s));
        assert!(!terr, "odt failed: {tout}");
        assert!(tout.contains("H<sub>2</sub>O"), "odt: {tout}");

        let (pout, perr) = tool_read_file(&json!({"path": "deck.odp"}), Some(&dir_s));
        assert!(!perr, "odp failed: {pout}");
        assert!(
            pout.contains("Slide 2/2") && pout.contains("下季度目标"),
            "odp: {pout}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_file_and_auto_snapshot_rollback_work_safely() {
        let dir = std::env::temp_dir().join(format!(
            "kvdive_move_snap_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().into_owned();

        // Create two notes and move one into a new archive subdirectory (trailing slash)
        let note_a = dir.join("note_a.txt");
        let note_b = dir.join("note_b.txt");
        std::fs::write(&note_a, "alpha payload\n").unwrap();
        std::fs::write(&note_b, "beta payload\n").unwrap();

        let (mout, merr) = tool_move_file(
            &json!({"source": "note_a.txt", "destination": "archived/"}),
            Some(&dir_s),
        );
        assert!(!merr, "move_file failed: {mout}");
        let mv: Value = serde_json::from_str(&mout).unwrap();
        assert_eq!(mv["ok"], true);
        assert!(!note_a.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("archived/note_a.txt")).unwrap(),
            "alpha payload\n"
        );

        // Moving note_b onto existing archived/note_a.txt without overwrite=true must refuse
        let (clob_out, clob_err) = tool_move_file(
            &json!({"source": "note_b.txt", "destination": "archived/note_a.txt"}),
            Some(&dir_s),
        );
        assert!(clob_err, "expected clobber guard: {clob_out}");
        assert!(note_b.exists());

        // Moving a second file into a brand-new extensionless folder name (without trailing '/')
        // must infer a subdirectory rather than turning the file into an extensionless blob.
        let note_c = dir.join("note_c.txt");
        let note_d = dir.join("note_d.txt");
        std::fs::write(&note_c, "gamma payload\n").unwrap();
        std::fs::write(&note_d, "delta payload\n").unwrap();
        let (m1, e1) = tool_move_file(
            &json!({"source": "note_c.txt", "destination": "archived_txt"}),
            Some(&dir_s),
        );
        assert!(!e1, "extensionless dir move 1 failed: {m1}");
        let mv1: Value = serde_json::from_str(&m1).unwrap();
        assert_eq!(mv1["inferred_directory"], true);
        let (m2, e2) = tool_move_file(
            &json!({"source": "note_d.txt", "destination": "archived_txt"}),
            Some(&dir_s),
        );
        assert!(!e2, "extensionless dir move 2 failed: {m2}");
        assert!(dir.join("archived_txt").is_dir());
        assert_eq!(
            std::fs::read_to_string(dir.join("archived_txt/note_c.txt")).unwrap(),
            "gamma payload\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("archived_txt/note_d.txt")).unwrap(),
            "delta payload\n"
        );

        // Moving a directory must be rejected
        let (_, dir_err) = tool_move_file(
            &json!({"source": "archived", "destination": "archived2"}),
            Some(&dir_s),
        );
        assert!(dir_err);

        // Pre-edit snapshot helper creates a valid restorable SHA-256 snapshot
        let snap_root = dir.join("snaps");
        let store = SnapshotStore::new(snap_root, crate::audit::SnapshotLimits::default());
        let target = dir.join("report.md");
        std::fs::write(&target, "original content v1\n").unwrap();
        let snap_id = auto_snapshot_with_store(&store, &target, "auto:edit_file")
            .expect("snapshot created");
        std::fs::write(&target, "mutated content v2\n").unwrap();
        let restored = store
            .restore_snapshot(Some(&snap_id), false)
            .expect("restore succeeds");
        assert_eq!(restored.items.len(), 1);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "original content v1\n"
        );

        // Pending GUI snapshot captures pre-open bytes cleanly and restores after corruption,
        // while ignoring bare app names and executable paths.
        let doc = dir.join("report_draft.docx");
        std::fs::write(&doc, b"PK\x03\x04original-docx-bytes").unwrap();
        assert!(capture_pending_gui_snapshot("notepad", Some(&dir_s), true).is_none());
        let exe_path = dir.join("tool.exe");
        std::fs::write(&exe_path, b"MZ-fake").unwrap();
        assert!(capture_pending_gui_snapshot(&exe_path.to_string_lossy(), None, true).is_none());

        let pending = capture_pending_gui_snapshot(&doc.to_string_lossy(), None, true)
            .expect("docx pending snapshot captured");
        let gui_snap_id = pending
            .commit_with_store(&store, "launch_app")
            .expect("gui snapshot committed");
        std::fs::write(&doc, b"corrupted-by-gui-editor").unwrap();
        store
            .restore_snapshot(Some(&gui_snap_id), false)
            .expect("gui snapshot restored");
        assert_eq!(
            std::fs::read(&doc).unwrap(),
            b"PK\x03\x04original-docx-bytes"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_calc_evaluates_exact_arithmetic_aggregations_and_rejects_errors() {
        let eval = |expr: &str| -> (Value, bool) {
            let (out, err) = tool_calc(&json!({"expression": expr}));
            (serde_json::from_str(&out).unwrap_or(json!({"raw": out})), err)
        };
        let (v1, e1) = eval("1850 + 420 + 630 + 350");
        assert!(!e1);
        assert_eq!(v1["result"], "3250");
        assert_eq!(v1["value"], 3250);

        let (v2, e2) = eval("sum(1480, 320, 260, 440) - 2200");
        assert!(!e2);
        assert_eq!(v2["result"], "300");

        let (v3, e3) = eval("0.1 + 0.2");
        assert!(!e3);
        assert_eq!(v3["result"], "0.3");

        let (v4, e4) = eval("round(avg(10， 20， 35) × 2, 2)");
        assert!(!e4);
        assert_eq!(v4["result"], "43.33");

        let (v5, e5) = eval("2 ^ 3 ^ 2 + min(9, 4) * max(2, 5)");
        assert!(!e5);
        assert_eq!(v5["result"], "532");

        let (_, e_div) = eval("10 / 0");
        assert!(e_div);
        let (_, e_bad) = eval("import_os()");
        assert!(e_bad);
    }
}
