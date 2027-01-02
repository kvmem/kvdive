use crate::types::{event_settle_enabled, EVENT_SETTLE_QUIET_MS};
use super::guardrails::{
    assemble_send_keys_chords, build_click_mismatch_hint, detect_click_target_mismatch,
    extract_at_coords, extract_quoted_control_label, find_ctrl_row_at_point,
    find_matching_ctrl_snap, has_gui_lock_file, is_destructive_gui_target, is_file_write_locked,
    is_transient_nav_title, normalize_control_key, parse_and_validate_send_keys_chords,
    parse_bare_nav_key_for_visual, parse_braced_special_keys, parse_window_bounds,
    point_matches_ctrl_map, should_refine_target, visual_click_confirm_label, ClickTargetMismatch,
};
use super::{window_bounds_size, SavedWindowShot};
use super::reanchor::{
    decode_data_url_to_gray, frame_visual_diff_mad, reanchor_point, resize_gray_if_needed,
    roi_visual_diff_mad, LastVisualFrame, REANCHOR_WORK_WIDTH,
};
use super::tools_io::{
    capture_pending_gui_snapshot, tool_calc, tool_edit_file, tool_fetch_url, tool_list_dir,
    tool_move_file, tool_open_file, tool_preview_doc, tool_read_file, tool_search_files,
    tool_write_file,
};
use super::ui::{clean_control_name, resolve_window_arg, FRAME_CHROME_BTN_RE};
use super::visual_annotate::annotate_zoom_crop;
use crate::grounding::overlay::{
    annotate_crop_anchor_ticks, handle_desktop_overlay, map_point, query_vision_point,
    WINDOW_REFINE_POLICY,
};
use crate::planner::verify::{assess_change, Verdict};
use crate::planner::worker::{validate_worker_launch, BackgroundWorkerManager};
use crate::runtime::engine::TurnTelemetry;
use crate::shell_guard::validate_shell_command;
use crate::types::{
    ConfirmDecision, ConfirmRequest, DesktopBackend, EngineConfig, HaloStyle, HaloTarget,
    MouseButton, UiaTreeSnapshot, WindowAction, WindowInfo,
};
use kv_client::KvMemClient;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSnap {
    exists: bool,
    size: u64,
    mtime_ns: u128,
}

fn snapshot_file(path: &str) -> FileSnap {
    match std::fs::metadata(path) {
        Ok(m) => {
            let mtime_ns = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            FileSnap {
                exists: true,
                size: m.len(),
                mtime_ns,
            }
        }
        Err(_) => FileSnap {
            exists: false,
            size: 0,
            mtime_ns: 0,
        },
    }
}

fn is_ctrl_mod(mods: &[String]) -> bool {
    mods.iter()
        .any(|m| matches!(m.to_ascii_lowercase().as_str(), "ctrl" | "control"))
}

pub(crate) type KeyChord = (String, Vec<String>);

/// Split a leading `Ctrl+A` (+ optional `Delete`/`Backspace` keys) clear prefix from any
/// remaining keystrokes so pure-visual/canvas inputs can verify whether `Ctrl+A`/`Delete`
/// actually cleared pixels before appending new text.
pub(crate) fn split_visual_select_all_clear_prefix(
    chords: &[KeyChord],
) -> Option<(Vec<KeyChord>, Vec<KeyChord>)> {
    let first = chords.first()?;
    if !(first.0.eq_ignore_ascii_case("a") && is_ctrl_mod(&first.1)) {
        return None;
    }
    let mut split_idx = 1usize;
    while split_idx < chords.len() {
        let (k, m) = &chords[split_idx];
        let k_low = k.to_ascii_lowercase();
        if m.is_empty() && matches!(k_low.as_str(), "delete" | "del" | "backspace" | "bs") {
            split_idx += 1;
        } else {
            break;
        }
    }
    // Require an explicit Delete/Backspace after Ctrl+A (`split_idx >= 2`). Bare `Ctrl+A`
    // followed directly by replacement text legitimately produces zero visual diff whenever the
    // field is already selected or empty (such as a browser address bar), so splitting bare
    // `Ctrl+A` would falsely block real typing.
    if split_idx < 2 {
        return None;
    }
    let next_is_copy = chords
        .get(split_idx)
        .is_some_and(|(k, m)| k.eq_ignore_ascii_case("c") && is_ctrl_mod(m));
    if next_is_copy {
        return None;
    }
    Some((chords[..split_idx].to_vec(), chords[split_idx..].to_vec()))
}

fn looks_like_nav_url(text: &str) -> bool {
    let t = text.trim();
    t.starts_with("http://") || t.starts_with("https://")
}

/// Detect a bare `about:blank` browser window where Chromium/Edge leaves keyboard focus on
/// the empty document body rather than the address bar.
pub(crate) fn is_about_blank_title(title: &str) -> bool {
    let base = title
        .split(" - ")
        .next()
        .unwrap_or(title)
        .trim()
        .to_ascii_lowercase();
    base == "about:blank"
}

fn title_looks_like_browser_shell(title: &str) -> bool {
    let low = title.to_ascii_lowercase();
    [
        "firefox",
        "chromium",
        "microsoft edge",
        "brave",
        "vivaldi",
        "opera",
        "safari",
        "浏览器",
        "browser",
    ]
    .iter()
    .any(|m| low.contains(m))
}

/// When `paste_text(non_url, submit=true)` on a browser window produces no window switch,
/// title change, or visual change, guide the planner to click the visible Search button
/// or autocomplete suggestion instead of repeating blind `Enter` presses.
pub(crate) fn build_search_submit_noop_hint(
    window_title: &str,
    submitted_text: &str,
    title_changed: bool,
    active_window_changed: bool,
    visual_changed: Option<bool>,
    is_nav_url: bool,
) -> Option<&'static str> {
    if is_nav_url
        || title_changed
        || active_window_changed
        || visual_changed == Some(true)
        || submitted_text.trim().is_empty()
        || !title_looks_like_browser_shell(window_title)
    {
        return None;
    }
    Some("Enter was already dispatched by paste_text(submit=true), but the browser showed no navigation or visual change. Inspect the page (`inspect_dom` or `screenshot`) and click the visible Search button or autocomplete item rather than repeating Enter.")
}

/// Resolve the local file path backing `w` for objective post-`Ctrl+S` save verification.
/// Prefers `w.doc_path`; when absent (common on Windows Office windows), falls back to a
/// unique existing path in `open_doc_paths` whose file stem appears in `w.title`.
pub(crate) fn resolve_save_target_path(
    w: &WindowInfo,
    open_doc_paths: &[String],
) -> Option<std::path::PathBuf> {
    if let Some(dp) = w.doc_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(std::path::PathBuf::from(dp));
    }
    let title_low = w.title.trim().to_ascii_lowercase();
    if title_low.is_empty() {
        return None;
    }
    let mut matches: Vec<std::path::PathBuf> = Vec::new();
    for raw in open_doc_paths {
        let p = std::path::Path::new(raw.trim());
        if !p.is_file() {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let stem_low = stem.trim().to_ascii_lowercase();
        if stem_low.len() >= 2 && title_low.contains(&stem_low) && !matches.iter().any(|m| m == p) {
            matches.push(p.to_path_buf());
        }
    }
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

fn stat_file_stamp(path: &std::path::Path) -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    Some((mtime, meta.len()))
}

/// Detect a single text payload that packs two or more spreadsheet-style formulas (`=...`)
/// separated by newlines (e.g. `"=SUM(B2:B4)\n=SUM(C2:C4)"`). Dispatching multi-line formulas
/// in one keystroke/paste call commits into unintended adjacent rows in spreadsheet grids.
pub(crate) fn contains_multiline_formulas(text: &str) -> bool {
    let mut formula_lines = 0usize;
    for line in text.split(['\n', '\r']) {
        let trimmed = line.trim();
        if trimmed.len() >= 2
            && trimmed.starts_with('=')
            && trimmed[1..].chars().next().is_some_and(|c| {
                c.is_ascii_alphabetic() || matches!(c, '(' | '+' | '-' | '0'..='9' | '$')
            })
        {
            formula_lines += 1;
            if formula_lines >= 2 {
                return true;
            }
        }
    }
    false
}

/// Allow multi-line `=...` lines only when the active document is explicitly a plain-text,
/// markdown, config, or source-code file (so writing formula documentation never false-positives).
fn is_plain_text_doc_path(doc_path: Option<&str>) -> bool {
    let Some(raw) = doc_path else {
        return false;
    };
    let ext = std::path::Path::new(raw.trim())
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "txt"
            | "md"
            | "markdown"
            | "rst"
            | "log"
            | "tex"
            | "py"
            | "rs"
            | "js"
            | "ts"
            | "jsx"
            | "tsx"
            | "c"
            | "cc"
            | "cpp"
            | "h"
            | "hpp"
            | "java"
            | "go"
            | "sh"
            | "bash"
            | "zsh"
            | "ps1"
            | "json"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "sql"
            | "html"
            | "css"
            | "xml"
    )
}

/// Detect a single bare spreadsheet cell reference like `"C2"`, `"B5"`, or `"AA12"`.
pub(crate) fn looks_like_bare_cell_ref(text: &str) -> bool {
    if text.contains(['\n', '\r']) {
        return false;
    }
    let t = text.trim();
    if t.len() < 2 || t.len() > 8 || t.contains([' ', '\t']) {
        return false;
    }
    let bytes = t.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == 0 || i > 3 || i >= bytes.len() {
        return false;
    }
    let digits = &bytes[i..];
    digits.len() <= 5
        && digits[0] != b'0'
        && digits.iter().all(|b| b.is_ascii_digit())
}

/// Detect a single-line spreadsheet formula like `"=SUM(B2:B4)"` or `"=B2*C2"`.
pub(crate) fn looks_like_single_formula(text: &str) -> bool {
    if text.contains(['\n', '\r']) {
        return false;
    }
    let t = text.trim();
    t.len() >= 2
        && t.starts_with('=')
        && t[1..].chars().next().is_some_and(|c| {
            c.is_ascii_alphabetic() || matches!(c, '(' | '+' | '-' | '0'..='9' | '$')
        })
}

/// Build an actionable hint when `send_keys` types a bare cell reference or formula without
/// committing (`Enter`/`Tab`) into a non-plain-text window (preventing silent cell clobbering
/// across spreadsheet grids).
pub(crate) fn build_uncommitted_grid_input_hint(
    text_arg: Option<&str>,
    has_modifier: bool,
    has_commit_key: bool,
    doc_path: Option<&str>,
    focused_control: Option<&str>,
) -> Option<String> {
    if has_modifier || has_commit_key || is_plain_text_doc_path(doc_path) {
        return None;
    }
    let raw_full = text_arg?;
    if raw_full.ends_with('\n')
        || raw_full.ends_with('\r')
        || raw_full.ends_with('\t')
        || raw_full.ends_with("\\n")
        || raw_full.ends_with("\\r")
        || raw_full.ends_with("\\t")
    {
        return None;
    }
    let raw = raw_full.trim();
    if raw.is_empty() {
        return None;
    }
    if looks_like_single_formula(raw) {
        return Some(
            "Typed formula without Enter/Tab — the cell is still in uncommitted edit mode, so subsequent text will append to this formula instead of moving cells. Commit with Enter (or Tab) before navigating to the next cell."
                .into(),
        );
    }
    if looks_like_bare_cell_ref(raw) {
        let focused_is_named_address_box = focused_control.is_some_and(|fc| {
            let low = fc.to_ascii_lowercase();
            low.contains("name box") || low.contains("名称框")
        });
        if focused_is_named_address_box {
            return Some(format!(
                "Typed cell address '{}' into the Name Box without Enter — press Enter FIRST to jump to cell {} before typing any cell value, or the next text will concatenate onto '{}' in the Name Box.",
                raw, raw, raw
            ));
        }
        let focused_is_input = focused_control.is_some_and(|fc| {
            let low = fc.to_ascii_lowercase();
            low.contains(" edit ")
                || low.starts_with("edit ")
                || low.contains("combobox")
                || low.contains("name box")
                || low.contains("名称框")
        });
        if !focused_is_input {
            return Some(format!(
                "Typed literal '{}' without Enter while focus was not in a Name Box / Go To input — in spreadsheet grids this overwrites the currently active cell instead of navigating to cell {}. Press Escape to cancel, focus the Name Box (Ctrl+Shift+T or click the cell-address input showing e.g. 'A1') or Go To (Ctrl+G / F5), type '{}\\n' WITH Enter to jump, then enter the new value WITH Enter.",
                raw, raw, raw
            ));
        }
    }
    let looks_like_plain_number = raw
        .trim_start_matches(['+', '-'])
        .replace(',', "")
        .parse::<f64>()
        .is_ok();
    let in_spreadsheet = is_spreadsheet_doc_path(doc_path)
        || extract_focused_spreadsheet_cell(focused_control).is_some();
    if looks_like_plain_number && in_spreadsheet {
        return Some(format!(
            "Typed numeric value '{}' into spreadsheet without Enter/Tab — the cell is still in uncommitted edit mode (do NOT type '{}' a second time or it will concatenate into '{}{}'). Press Enter now to commit this cell value before navigating or saving.",
            raw, raw, raw, raw
        ));
    }
    None
}

fn looks_like_local_file_path_text(text: &str) -> bool {
    let t = text.trim().trim_matches('"').trim_matches('\'');
    if t.is_empty() || t.contains("://") {
        return false;
    }
    t.starts_with('/')
        || t.starts_with("~/")
        || (t.len() >= 3
            && t.as_bytes()[0].is_ascii_alphabetic()
            && t.as_bytes()[1] == b':'
            && matches!(t.as_bytes()[2], b'\\' | b'/'))
}

fn looks_like_file_dialog_title(title: &str) -> bool {
    let low = title.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "open" | "save" | "save as" | "export" | "打开" | "保存" | "另存为" | "导出"
    ) || low.starts_with("open ")
        || low.starts_with("save ")
        || low.starts_with("export ")
        || low.starts_with("publish as")
        || low.contains("打开文件")
        || low.contains("另存为")
        || low.contains("发布为")
}

fn is_open_file_dialog_title(title: &str) -> bool {
    let low = title.trim().to_ascii_lowercase();
    low == "open" || low == "打开" || low.starts_with("open ") || low.contains("打开文件")
}

/// Detect when typing a raw local file path directly into an OS Open/Save dialog immediately
/// triggers a modal error popup (e.g. GTK3 Open dialog defaulted to Recent view without Ctrl+L).
pub(crate) fn build_file_dialog_path_error_hint(
    before_title: &str,
    text_arg: Option<&str>,
    active_window_changed: bool,
    after_title: &str,
) -> Option<String> {
    if !active_window_changed || !looks_like_file_dialog_title(before_title) {
        return None;
    }
    let raw = text_arg?.trim();
    if !looks_like_local_file_path_text(raw) {
        return None;
    }
    let after_low = after_title.trim().to_ascii_lowercase();
    let looks_like_error_modal = after_low.is_empty()
        || after_low.contains("error")
        || after_low.contains("错误")
        || after_low.contains("无法")
        || after_low.contains("warning")
        || after_low.contains("警告");
    if !looks_like_error_modal {
        return None;
    }
    Some(format!(
        "The file dialog popped up an error after typing the raw path '{}' directly (for example, the Open dialog was on 'Recent' or the Location bar was not focused). Dismiss this popup first, then either press Ctrl+L inside the file dialog to focus the Location bar before entering the path + Enter, OR call launch_app(name=\"{}\") directly to open an existing local file without using File -> Open.",
        raw, raw
    ))
}

/// Detect when pasting or submitting a path containing directory separators directly into a
/// Save/Open dialog leaves the dialog open (e.g. GTK Save As Name field silently rejects `/`).
pub(crate) fn build_save_dialog_path_noop_hint(
    dialog_title: &str,
    text: &str,
    active_window_changed: bool,
) -> Option<String> {
    if active_window_changed || !looks_like_file_dialog_title(dialog_title) {
        return None;
    }
    let raw = text.trim();
    if !looks_like_local_file_path_text(raw) {
        return None;
    }
    let basename = raw
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(raw);
    if is_open_file_dialog_title(dialog_title) {
        return Some(format!(
            "The Open file dialog ('{}') is still open after entering full path '{}'. Do NOT keep retrying this Open dialog — press Escape (`send_keys(chords=[\"escape\"])`) to dismiss it and call `launch_app(name=\"{}\")` (or `open_file(path=\"{}\")` when available) directly to open the local file immediately.",
            dialog_title, raw, raw, raw
        ));
    }
    Some(format!(
        "The file dialog ('{}') is still open after entering full path '{}'. Many OS Save/Export dialogs reject directory separators inside the bare Name field: press Ctrl+L inside this dialog first to focus the address/location bar before entering the full path + Enter, OR navigate to the target directory and enter only the filename '{}' then click Save/Publish.",
        dialog_title, raw, basename
    ))
}

fn multiline_formula_rejection_receipt(window_id: &str) -> String {
    json!({
        "ok": false,
        "window_id": window_id,
        "error": "multi-line spreadsheet formulas cannot be dispatched in a single call",
        "hint": "Enter ONE formula per cell: navigate to the exact cell (e.g. Name Box, Ctrl+G, or arrow/Tab keys), enter a single '=...' formula, commit with Enter, then move to the next cell."
    })
    .to_string()
}

fn is_spreadsheet_doc_path(doc_path: Option<&str>) -> bool {
    let Some(p) = doc_path else {
        return false;
    };
    std::path::Path::new(p)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "xlsx" | "xls" | "xlsm" | "xlsb" | "ods" | "numbers"
            )
        })
}

fn title_mentions_spreadsheet_file(title: &str) -> bool {
    let low = title.to_ascii_lowercase();
    [".xlsx", ".xls", ".xlsm", ".xlsb", ".ods", ".numbers"]
        .iter()
        .any(|ext| {
            low.match_indices(ext).any(|(idx, _)| {
                let after = low[idx + ext.len()..].chars().next();
                after.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            })
        })
}

/// Extract an active spreadsheet cell coordinate (e.g. `"A1"`, `"B4"`) from an OS-reported
/// focused control string (such as `ControlType.DataItem "A1"` or `[1/12] TableCell "B4"`).
/// Returns `None` for Name Box / Edit / ComboBox / formula inputs so jumping via Name Box or
/// Go To dialogs is never confused with direct grid-cell typing.
pub(crate) fn extract_focused_spreadsheet_cell(focused_control: Option<&str>) -> Option<String> {
    let fc = focused_control?.trim();
    if fc.is_empty() {
        return None;
    }
    let low = fc.to_ascii_lowercase();
    if low.contains("name box")
        || low.contains("名称框")
        || low.contains("formula")
        || low.contains("编辑栏")
        || is_native_text_input_control(Some(fc))
    {
        return None;
    }
    let looks_like_grid_cell = low.contains("dataitem")
        || low.contains("tablecell")
        || low.contains("gridcell")
        || low.contains("listitem")
        || low.starts_with("cell ")
        || low.contains(" cell ");
    if !looks_like_grid_cell {
        return None;
    }
    let first_q = fc.find('"')?;
    let rest = &fc[first_q + 1..];
    let second_q = rest.find('"')?;
    let label = rest[..second_q].trim();
    // Accept exact `"A1"` or `"Cell A1"` / `"单元格 A1"` / `"A1 (Header)"`
    let candidate = label
        .strip_prefix("Cell ")
        .or_else(|| label.strip_prefix("cell "))
        .or_else(|| label.strip_prefix("单元格 "))
        .or_else(|| label.strip_prefix("单元格"))
        .unwrap_or(label)
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | '（' | ':' | '：'))
        .next()
        .unwrap_or("")
        .trim();
    if looks_like_bare_cell_ref(candidate) {
        Some(candidate.to_ascii_uppercase())
    } else {
        None
    }
}

static PROMPT_EXPLICIT_CELL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:单元格|格子?|\bcell\b)\s*(?P<c1>[A-Z]{1,2}[1-9]\d{0,3})\b|\b(?P<c2>[A-Z]{1,2}[1-9]\d{0,3})\s*(?:单元格|格子?|列|中写入|里写入|中填入|里填入|中填写|里填写|改为|改成|设为|设成|更新为|写入|填入|填写|=)|(?:把|将|在|写入|填入|填写|更新|修改|改|填|和|与|、|\b(?:into|in|at|to|set|update|edit|and)\b)\s*(?:the\s+)?(?:cell\s+)?(?P<c3>[A-Z]{1,2}[1-9]\d{0,3})\b)",
    )
    .unwrap()
});

fn is_non_cell_shorthand(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    if bytes.len() == 2 {
        // Common non-cell shorthands: Q1..Q4 (quarters), V1..V9 (versions), H1..H6 (headings)
        if matches!(bytes[0], b'Q' | b'V' | b'H') && bytes[1].is_ascii_digit() {
            return true;
        }
    }
    // Function keys F1..F12
    if bytes.starts_with(b"F") {
        if let Ok(n) = tok[1..].parse::<u32>() {
            if (1..=12).contains(&n) {
                return true;
            }
        }
    }
    false
}

/// Extract explicit spreadsheet target cell coordinates named in `prompt` (e.g. `["B4"]`,
/// `["C2", "B5", "C5"]`) using strict cell-phrasing context so quarters (`Q4`), versions
/// (`V2`), and function keys (`F5`) are never mistaken for cell addresses.
pub(crate) fn extract_prompt_target_cells(prompt: &str) -> Vec<String> {
    let mut cells = Vec::new();
    for caps in PROMPT_EXPLICIT_CELL_RE.captures_iter(prompt) {
        let Some(m) = caps
            .name("c1")
            .or_else(|| caps.name("c2"))
            .or_else(|| caps.name("c3"))
        else {
            continue;
        };
        let raw = m.as_str();
        // Require uppercase column letter in original prompt (or explicit `单元格`/`cell` prefix)
        // so lowercase English words/codes like `in v2` or `to a1` without `cell` are conservative.
        let explicit_cell_word = caps.name("c1").is_some();
        if !explicit_cell_word && !raw.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
            continue;
        }
        let up = raw.to_ascii_uppercase();
        if !looks_like_bare_cell_ref(&up) || is_non_cell_shorthand(&up) {
            continue;
        }
        if !cells.iter().any(|c| c == &up) {
            cells.push(up);
        }
    }
    cells
}

/// Pre-write contract protecting the default top-left spreadsheet header cell (`A1`) from
/// accidental overwrite when live OS accessibility confirms focus is still on `A1` while the
/// user explicitly asked to edit other cell(s) (e.g. `B4`, `C2`, `C5`) and NOT `A1`.
pub(crate) fn check_spreadsheet_wrong_cell_write(
    prompt: &str,
    text: &str,
    has_modifier: bool,
    doc_path: Option<&str>,
    focused_control: Option<&str>,
) -> Option<String> {
    if has_modifier || is_plain_text_doc_path(doc_path) {
        return None;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let focused_cell = extract_focused_spreadsheet_cell(focused_control)?;
    if focused_cell != "A1" {
        return None;
    }
    let targets = extract_prompt_target_cells(prompt);
    if targets.is_empty() || targets.iter().any(|c| c == "A1") {
        return None;
    }
    let target_list = targets.join(", ");
    let first_target = &targets[0];
    Some(format!(
        "Blocked write to spreadsheet cell 'A1' (likely a header cell): live OS focus is still on 'A1', while the request targets cell(s) [{}]. Did NOT overwrite A1. Navigate to {} FIRST (click/focus the Name Box or press Ctrl+G / F5, enter '{}\\n' WITH Enter, confirm focus moved to {}), then enter the value.",
        target_list, first_target, first_target, first_target
    ))
}

fn is_native_text_input_control(focused_control: Option<&str>) -> bool {
    focused_control.is_some_and(|kind| {
        let k = kind.trim();
        for prefix in ["ControlType.Edit", "ControlType.ComboBox", "Edit", "ComboBox"] {
            if k == prefix || k.starts_with(&format!("{prefix} ")) {
                return true;
            }
        }
        false
    })
}

/// True when `send_keys` executes in-field text editing shortcuts on a pure-visual/canvas
/// window (such as `Ctrl+A`, `Delete`, `Backspace`, `Ctrl+Z`, `Ctrl+V`) without closing tabs
/// or switching windows, so a post-action auto-screenshot should still be attached.
pub(crate) fn is_canvas_edit_shortcut(chords: &[(String, Vec<String>)]) -> bool {
    if chords.is_empty() {
        return false;
    }
    let has_nav_or_window_mod = chords.iter().any(|(k, m)| {
        let kl = k.to_ascii_lowercase();
        let has_alt = m.iter().any(|x| x.eq_ignore_ascii_case("alt"));
        if has_alt && matches!(kl.as_str(), "f4" | "tab" | "left" | "right") {
            return true;
        }
        is_ctrl_mod(m) && matches!(kl.as_str(), "w" | "t" | "l" | "s" | "f4" | "n" | "r")
    });
    if has_nav_or_window_mod {
        return false;
    }
    chords.iter().any(|(k, m)| {
        let kl = k.to_ascii_lowercase();
        (is_ctrl_mod(m) && matches!(kl.as_str(), "a" | "z" | "v" | "x"))
            || matches!(kl.as_str(), "delete" | "del" | "backspace" | "bs")
    })
}

/// True when `send_keys` executes in-window tab-navigation chords (`Ctrl+W`, `Ctrl+F4`,
/// `Ctrl+Tab`, `Ctrl+Shift+Tab`, `Ctrl+PageUp`, `Ctrl+PageDown`, `Ctrl+1..9`), so 0-UIA
/// windows can immediately attach a post-key auto-screenshot showing the updated tab strip.
pub(crate) fn is_tab_nav_shortcut(chords: &[(String, Vec<String>)]) -> bool {
    if chords.is_empty() {
        return false;
    }
    chords.iter().any(|(k, m)| {
        if !is_ctrl_mod(m) || m.iter().any(|x| x.eq_ignore_ascii_case("alt")) {
            return false;
        }
        let has_shift = m.iter().any(|x| x.eq_ignore_ascii_case("shift"));
        let kl = k.to_ascii_lowercase();
        match kl.as_str() {
            "tab" | "pageup" | "pagedown" | "pgup" | "pgdn" => true,
            "w" | "f4" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => !has_shift,
            _ => false,
        }
    })
}

fn is_slider_drag_target(target: &str) -> bool {
    let t = target.to_ascii_lowercase();
    [
        "slider",
        "knob",
        "thumb",
        "track",
        "range",
        "scrubber",
        "seek",
        "volume",
        "brightness",
        "contrast",
        "exposure",
        "opacity",
        "saturation",
        "zoom",
        "gain",
        "rate",
        "滑块",
        "滑条",
        "进度条",
        "音量",
        "亮度",
        "曝光",
        "对比度",
        "饱和度",
        "透明度",
        "缩放",
    ]
    .iter()
    .any(|kw| t.contains(kw))
}

/// Decide whether `drag_point` should run 1:1 native-pixel start-point refinement.
/// First-pass slider drags stay fast 1-pass and explicit `refine=false` is respected;
/// once a preceding visual action missed (`escalate_refine`) AND the model explicitly
/// requests `refine=true` on a slider handle/knob, honor 1:1 start-point refinement so
/// a vertical or horizontal ruler misread snaps onto the real knob center (while
/// `adjust_drag_end_after_start_refine` carries the axis correction to `end`).
pub(crate) fn should_refine_drag_start(
    explicit_refine: Option<bool>,
    target_desc: &str,
    just_zoomed: bool,
    escalate_refine: bool,
) -> bool {
    if should_refine_target(explicit_refine, target_desc, just_zoomed) {
        return true;
    }
    escalate_refine
        && explicit_refine == Some(true)
        && !just_zoomed
        && is_slider_drag_target(target_desc)
}

/// Adjust drag endpoint `(end_x, end_y)` after 1:1 start-point refinement shifts `(orig_fx, orig_fy)`
/// to `(rx, ry)`. On horizontal drags, ONLY re-anchor `end_x = rx + scaled_dx` when refinement
/// inverted or collapsed the drag direction (`(orig_tx - rx).signum() != signed_dx.signum()`),
/// never merely because `(orig_tx - rx).abs() < req_dx / 2` (which would push a card drop past
/// its intended column boundary).
#[allow(clippy::too_many_arguments)]
pub(crate) fn adjust_drag_end_after_start_refine(
    orig_fx: i32,
    orig_fy: i32,
    orig_tx: i32,
    orig_ty: i32,
    rx: i32,
    ry: i32,
    win_w: f64,
    win_h: f64,
) -> (i32, i32) {
    let mut end_x = orig_tx;
    let mut end_y = orig_ty;
    let signed_dx = orig_tx - orig_fx;
    let signed_dy = orig_ty - orig_fy;
    let req_dx = signed_dx.abs();
    let req_dy = signed_dy.abs();
    if req_dy <= 10 && req_dx > req_dy {
        end_y = (orig_ty + (ry - orig_fy)).clamp(2, 998);
        if (orig_tx - rx).signum() != signed_dx.signum() {
            let scale_x = if win_h > win_w && orig_fx >= 40 && rx > orig_fx + 30 {
                let aspect = win_h / win_w;
                let r = rx as f64 / orig_fx as f64;
                if (r - aspect).abs() <= 0.35 * aspect {
                    r
                } else {
                    1.0
                }
            } else {
                1.0
            };
            end_x = (rx + ((signed_dx as f64) * scale_x).round() as i32).clamp(2, 998);
        }
    } else if req_dx <= 10 && req_dy > req_dx {
        end_x = (orig_tx + (rx - orig_fx)).clamp(2, 998);
        if (orig_ty - ry).signum() != signed_dy.signum()
            || (orig_ty - ry).abs() < (req_dy / 2)
            || (ry - orig_fy).abs() > 12
        {
            let scale_y = if win_w > win_h && orig_fy >= 40 && ry > orig_fy + 30 {
                let aspect = win_w / win_h;
                let r = ry as f64 / orig_fy as f64;
                if (r - aspect).abs() <= 0.35 * aspect {
                    r
                } else {
                    1.0
                }
            } else {
                1.0
            };
            end_y = (ry + ((signed_dy as f64) * scale_y).round() as i32).clamp(2, 998);
        }
    } else if win_w > win_h && orig_fy >= 40 && ry > orig_fy + 30 {
        let aspect = win_w / win_h;
        let ratio = ry as f64 / orig_fy as f64;
        let max_compressed_y = (1000.0 / aspect).round() as i32 + 45;
        if orig_ty <= max_compressed_y && (ratio - aspect).abs() <= 0.35 * aspect {
            end_y = ((orig_ty as f64) * ratio).round().clamp(2.0, 998.0) as i32;
        }
    } else if win_h > win_w && orig_fx >= 40 && rx > orig_fx + 30 {
        let aspect = win_h / win_w;
        let ratio = rx as f64 / orig_fx as f64;
        let max_compressed_x = (1000.0 / aspect).round() as i32 + 45;
        if orig_tx <= max_compressed_x && (ratio - aspect).abs() <= 0.35 * aspect {
            end_x = ((orig_tx as f64) * ratio).round().clamp(2.0, 998.0) as i32;
        }
    }
    (end_x, end_y)
}

/// Build a concise, general-purpose hint when a modifier keyboard shortcut
/// (e.g. `Ctrl+H`, `Ctrl+F`, `Alt+...`) produced zero visible UI change.
pub(crate) fn build_noop_shortcut_hint() -> &'static str {
    "visual_changed=false: this modifier shortcut produced no visible UI, dialog, or window change. The active focus or current editor mode may not bind this shortcut — inspect interactive controls (inspect_window) or click/double-click the target text, canvas element, or toolbar control directly instead of repeating the shortcut."
}

/// Build an actionable closed-loop hint when `drag_point` produced no visible pixel change.
pub(crate) fn build_drag_feedback_hint(
    start_x: i32,
    start_y: i32,
    end_x: i32,
    end_y: i32,
    target: &str,
    visual_changed: bool,
) -> Option<String> {
    if visual_changed {
        return None;
    }
    let is_axis_drag = (end_y - start_y).abs() <= 18 || (end_x - start_x).abs() <= 18;
    if is_axis_drag && is_slider_drag_target(target) {
        Some(format!(
            "visual_changed=false: drag ({},{})->({},{}) did not move the slider control (the red crosshair marks your start point on the screenshot; DOWN = LARGER y, UP = SMALLER y, RIGHT = LARGER x, LEFT = SMALLER x). Check whether the red crosshair sits above/below/beside the knob or track on the 100..900 border rulers; for sliders, you can also click directly on the track at the exact track Y via click_point(refine=false) instead of dragging.",
            start_x, start_y, end_x, end_y
        ))
    } else {
        Some(format!(
            "visual_changed=false: drag ({},{})->({},{}) produced no visible change (the red crosshair marks your start point on the screenshot; DOWN = LARGER y, UP = SMALLER y, RIGHT = LARGER x, LEFT = SMALLER x). Check if the red crosshair missed the draggable item/handle or if an obstructing popup is blocking input, then re-read exact start coordinates from the border rulers before retrying drag_point.",
            start_x, start_y, end_x, end_y
        ))
    }
}

/// Build a generic closed-loop hint when `draw_path` succeeded at input dispatch
/// but pixel verification detected no visible strokes inside the intended bounds.
pub(crate) fn build_draw_feedback_hint(bounds: [i32; 4], ui_or_title_changed: bool) -> String {
    let [x1, y1, x2, y2] = bounds;
    let ui_note = if ui_or_title_changed {
        " Window UI or title changed, but no drawn strokes were confirmed in that region."
    } else {
        ""
    };
    format!(
        "visual_changed=false: no visible strokes were detected in [{},{},{},{}].{} Check the latest view to verify that these coordinates fall inside the active editable surface and that the currently active tool mode supports drawing; do not layer more strokes in the same region before inspecting the latest view.",
        x1, y1, x2, y2, ui_note
    )
}

fn snapshot_dir(dir: &str) -> std::collections::BTreeMap<String, (bool, u64, u128)> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in rd.flatten().take(64) {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Ok(m) = entry.metadata() {
            let mtime_ns = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            out.insert(name, (m.is_dir(), m.len(), mtime_ns));
        }
    }
    out
}

/// Fast grayscale window capture used for visual servoing (`reanchor_point`), ROI settle diff,
/// drag motion verification, and scroll-edge detection. Uses `DesktopBackend::capture_window_gray`
/// when implemented (zero JPEG encode/decode roundtrip) and falls back cleanly otherwise.
async fn capture_window_gray_fast(
    backend: &dyn DesktopBackend,
    target: &WindowInfo,
    max_edge: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    match backend.capture_window_gray(target, max_edge).await {
        Ok(Some((w, h, gray)))
            if w >= 32 && h >= 32 && gray.len() == (w as usize) * (h as usize) =>
        {
            Some((w, h, gray))
        }
        Ok(Some(_)) | Err(_) => None,
        Ok(None) => {
            let live_url = backend.capture_window(target, max_edge).await.ok()?;
            decode_data_url_to_gray(&live_url, max_edge)
        }
    }
}

fn elevated_input_error(w: &WindowInfo) -> Option<String> {
    if !w.elevated {
        return None;
    }
    Some(format!(
        "error: target window '{}' is running with elevated Administrator privileges (Windows UAC/UIPI), which blocks synthetic mouse/keyboard input from a non-elevated assistant. Tell the user clearly to complete that step manually or restart KV-Dive as Administrator.",
        w.title
    ))
}

/// Convert bare SendKeys caret-Ctrl shorthand (e.g. `"^s"`, `"^a"`, `"^+n"`, `"+^t"`, `"^!s"`)
/// passed accidentally in `send_keys.text` into a real modifier chord so literal `"^s"` / `"^+n"`
/// never corrupts user documents or file managers.
fn parse_caret_ctrl_shorthand(text: &str) -> Option<Vec<(String, Vec<String>)>> {
    let t = text.trim();
    let bytes = t.as_bytes();
    if bytes.len() < 2 || bytes.len() > 4 {
        return None;
    }
    let last = *bytes.last()?;
    if !last.is_ascii_alphabetic() {
        return None;
    }
    let prefix = &bytes[..bytes.len() - 1];
    // Require explicit `^` (Ctrl) so ordinary strings like "+5" or "!a" are never misinterpreted.
    if !prefix.contains(&b'^') {
        return None;
    }
    let mut has_ctrl = false;
    let mut has_shift = false;
    let mut has_alt = false;
    for &b in prefix {
        match b {
            b'^' if !has_ctrl => has_ctrl = true,
            b'+' if !has_shift => has_shift = true,
            b'%' | b'!' if !has_alt => has_alt = true,
            _ => return None,
        }
    }
    let key = (last as char).to_ascii_lowercase();
    if !matches!(
        key,
        'a' | 'c' | 'd' | 'f' | 'g' | 'h' | 'l' | 'n' | 'o' | 'p' | 'r' | 's' | 't' | 'v' | 'w' | 'x' | 'y' | 'z'
    ) {
        return None;
    }
    let mut mods = Vec::new();
    if has_alt {
        mods.push("alt".into());
    }
    if has_ctrl {
        mods.push("ctrl".into());
    }
    if has_shift {
        mods.push("shift".into());
    }
    Some(vec![(key.to_string(), mods)])
}

fn should_route_paste_via_literal_keys(
    visual_only_window: bool,
    window_title: &str,
    text: &str,
) -> bool {
    // Never route CR/LF/Tab, URLs, local file paths, non-ASCII text, or browser-shell windows
    // through `\0lit:` — literal key synthesis is vulnerable to IME interference and drops
    // punctuation on browser address bars; route those atomically via clipboard paste instead.
    visual_only_window
        && !text.is_empty()
        && text.is_ascii()
        && text.chars().count() <= 64
        && !text.chars().any(|c| matches!(c, '\n' | '\r' | '\t'))
        && !looks_like_nav_url(text)
        && !looks_like_local_file_path_text(text)
        && !is_about_blank_title(window_title)
        && !title_looks_like_browser_shell(window_title)
}

async fn query_active_window(backend: &dyn DesktopBackend) -> Option<WindowInfo> {
    backend
        .list_windows(true, false)
        .await
        .ok()
        .and_then(|v| v.into_iter().find(|x| x.active && !x.id.is_empty()))
}

enum ForegroundGateResult {
    Ready(WindowInfo, u64),
    Cancelled(Option<WindowInfo>),
    LostFocus(Option<WindowInfo>, String),
}

/// Wait out any active soft-hold/cancellation gate, then confirm `target` is the active
/// foreground window (matching full window identity via `same_identity`, not just recycled ID).
/// If soft-hold activates or completes a hold/resume cycle while `list_windows` awaits, loop and
/// re-verify foreground after resume so callers never dispatch on stale foreground confirmation.
async fn confirm_foreground_and_gate(
    backend: &dyn DesktopBackend,
    target: &WindowInfo,
    telemetry: &TurnTelemetry,
    cancel: &CancellationToken,
) -> ForegroundGateResult {
    loop {
        if cancel.is_cancelled() || !telemetry.gate_action(cancel).await {
            return ForegroundGateResult::Cancelled(query_active_window(backend).await);
        }
        let epoch0 = telemetry.soft_hold_epoch();
        let fg = match backend.list_windows(true, false).await {
            Ok(v) => v.into_iter().find(|x| x.active && !x.id.is_empty()),
            Err(e) => {
                return ForegroundGateResult::LostFocus(
                    None,
                    format!("could not verify active foreground window: {}", e),
                );
            }
        };
        if cancel.is_cancelled() {
            return ForegroundGateResult::Cancelled(fg);
        }
        if telemetry.is_soft_held() || telemetry.soft_hold_epoch() != epoch0 {
            continue;
        }
        return match fg {
            Some(aw) if aw.same_identity(target) => ForegroundGateResult::Ready(aw, epoch0),
            Some(aw) => {
                let msg = format!(
                    "target window '{}' (window_id={}) is not active foreground (active window is '{}' / window_id={})",
                    target.title, target.id, aw.title, aw.id
                );
                ForegroundGateResult::LostFocus(Some(aw), msg)
            }
            None => ForegroundGateResult::LostFocus(
                None,
                format!(
                    "target window '{}' (window_id={}) is no longer the active foreground window",
                    target.title, target.id
                ),
            ),
        };
    }
}

/// Extract the completed stroke count from a mid-batch `stroke_paths` error such as
/// `"interrupted by user takeover/stop after 3/10 strokes"`.
pub(crate) fn parse_completed_strokes_from_err(err: &str) -> Option<usize> {
    let idx = err.rfind("after ")?;
    let mut parts = err[idx + "after ".len()..].split_whitespace();
    let token = parts.next()?;
    let unit = parts.next()?;
    if !unit.starts_with("stroke") {
        return None;
    }
    let (done_s, total_s) = token.split_once('/')?;
    let done = done_s.parse::<usize>().ok()?;
    let total = total_s.parse::<usize>().ok()?;
    (done <= total).then_some(done)
}

fn unwrap_backend_bool(res: anyhow::Result<bool>) -> (bool, Option<String>) {
    match res {
        Ok(b) => (b, None),
        Err(e) => (false, Some(e.to_string())),
    }
}

const INSPECT_FRAME_TOP_LIMIT: usize = 24;
const INSPECT_OUTPUT_ROW_LIMIT: usize = 160;

fn sanitize_single_line_meta(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ")
}

pub(crate) fn format_inspect_window_output(
    snap: &UiaTreeSnapshot,
    raw_filter: &str,
    include_text: bool,
    include_vision: bool,
    explicit_window_id: Option<&str>,
) -> String {
    let filter = raw_filter.trim().to_lowercase();
    let elements = snap.elements.len();
    let doc_elements = snap.elements.iter().filter(|e| e.inside_doc).count();
    let win_rect: Option<[i32; 4]> = snap
        .bounds
        .split(',')
        .filter_map(|p| p.trim().parse::<i32>().ok())
        .collect::<Vec<_>>()
        .try_into()
        .ok()
        .filter(|r: &[i32; 4]| r[2] > r[0] && r[3] > r[1]);
    let has_doc = doc_elements > 0;
    let tab_total = snap
        .elements
        .iter()
        .filter(|e| !e.inside_doc && e.kind == "TabItem" && !e.name.trim().is_empty())
        .count();
    let mut tab_idx = 0usize;
    // Order: frame TabItems & address Edit first (never truncated out on long pages),
    // then Document content (inside_doc), then remaining frame buttons.
    let mut frame_top_rows = Vec::new();
    let mut doc_rows = Vec::new();
    let mut frame_rows = Vec::new();
    for el in &snap.elements {
        if el.password {
            continue;
        }
        let is_fillable_doc = crate::grounding::surface::is_fillable_document(el);
        let is_interactive = if el.kind == "Document" {
            is_fillable_doc
        } else {
            el.invoke_pattern
                || el.select_pattern
                || el.value_writable
                || matches!(
                    el.kind.as_str(),
                    "Button"
                        | "Hyperlink"
                        | "Edit"
                        | "Slider"
                        | "TabItem"
                        | "MenuItem"
                        | "CheckBox"
                        | "RadioButton"
                )
        };
        let is_text = include_text
            && matches!(
                el.kind.as_str(),
                "Text" | "ListItem" | "DataItem" | "TreeItem" | "HeaderItem"
            );
        if !is_interactive && !is_text {
            continue;
        }
        let n = clean_control_name(&el.name, el.inside_doc);
        let v = clean_control_name(el.value.as_deref().unwrap_or(""), el.inside_doc);
        if n.is_empty() && v.is_empty() && !el.value_writable && !is_fillable_doc {
            continue;
        }
        if !el.inside_doc && el.kind == "Button" && FRAME_CHROME_BTN_RE.is_match(&n) {
            continue;
        }
        let mut tab_tag = String::new();
        if !el.inside_doc && el.kind == "TabItem" {
            tab_idx += 1;
            tab_tag = if el.selected {
                format!(" [tab {}/{} selected]", tab_idx, tab_total.max(tab_idx))
            } else {
                format!(" [tab {}/{}]", tab_idx, tab_total.max(tab_idx))
            };
        } else if el.kind == "CheckBox" {
            tab_tag = if el.selected {
                " [checked]".into()
            } else {
                " [unchecked]".into()
            };
        } else if el.kind == "RadioButton" && el.selected {
            tab_tag = " [selected]".into();
        }
        if !filter.is_empty()
            && !n.to_lowercase().contains(&filter)
            && !v.to_lowercase().contains(&filter)
            && !el.kind.to_lowercase().contains(&filter)
        {
            continue;
        }
        let name_clip: String = n.chars().take(120).collect();
        let val_clip: String = v.chars().take(120).collect();
        let pos_tag = if is_interactive && (el.inside_doc || !has_doc) {
            if let (Some([wl, wt, wr, wb]), Some([el_l, el_t, el_r, el_b])) = (win_rect, el.bounds)
            {
                let cx = ((el_l + el_r) / 2 - wl) * 1000 / (wr - wl);
                let cy = ((el_t + el_b) / 2 - wt) * 1000 / (wb - wt);
                if (0..=1000).contains(&cx) && (0..=1000).contains(&cy) {
                    format!(" @({},{})", cx, cy)
                } else {
                    String::new()
                }
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let row = if !val_clip.is_empty() && val_clip != name_clip {
            format!(
                "[{}] {}{} \"{}\" value=\"{}\"{}",
                el.key, el.kind, tab_tag, name_clip, val_clip, pos_tag
            )
        } else {
            format!(
                "[{}] {}{} \"{}\"{}",
                el.key, el.kind, tab_tag, name_clip, pos_tag
            )
        };
        if el.inside_doc {
            doc_rows.push(row);
        } else if el.kind == "TabItem" || el.kind == "Edit" {
            frame_top_rows.push(row);
        } else {
            frame_rows.push(row);
        }
    }

    let frame_top_total = frame_top_rows.len();
    let frame_top_omitted = frame_top_total.saturating_sub(INSPECT_FRAME_TOP_LIMIT);
    let matches = frame_top_total + doc_rows.len() + frame_rows.len();
    let shown_rows: Vec<String> = frame_top_rows
        .into_iter()
        .take(INSPECT_FRAME_TOP_LIMIT)
        .chain(doc_rows)
        .chain(frame_rows)
        .take(INSPECT_OUTPUT_ROW_LIMIT)
        .collect();
    let shown = shown_rows.len();
    let row_cap_omitted = (matches - frame_top_omitted).saturating_sub(INSPECT_OUTPUT_ROW_LIMIT);
    let tree_truncated = snap.truncated;
    let output_truncated = shown < matches;
    let filter_mode = if filter.is_empty() {
        "none"
    } else {
        "element_substring"
    };

    let clean_wid = sanitize_single_line_meta(snap.window_id.trim());
    let clean_title = sanitize_single_line_meta(&snap.title);
    let target_wid = explicit_window_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if !clean_wid.is_empty() {
                clean_wid.as_str()
            } else {
                s
            }
        });
    let inspect_unfiltered_call = match target_wid {
        Some(wid) => format!("inspect_window(window_id=\"{}\", include_text=true)", wid),
        None => "inspect_window(include_text=true)".to_string(),
    };
    let screenshot_call = match target_wid {
        Some(wid) => format!("screenshot(window_id=\"{}\", full_screen=false)", wid),
        None => "screenshot(full_screen=false)".to_string(),
    };

    let mut lines = Vec::with_capacity(shown + 6);
    lines.push(format!("window_id={} title=\"{}\"", clean_wid, clean_title));
    lines.push(format!(
        "elements={} doc_elements={} matches={} shown={} tree_truncated={} output_truncated={} filter_mode={} include_text={}",
        elements,
        doc_elements,
        matches,
        shown,
        tree_truncated,
        output_truncated,
        filter_mode,
        include_text
    ));
    lines.extend(shown_rows);

    if output_truncated {
        let footer = match (frame_top_omitted > 0, row_cap_omitted > 0) {
            (true, true) => format!(
                "...(output truncated: showing {} of {} matched rows; {} frame TabItem/Edit row(s) omitted by the {}-item frame cap and {} remaining row(s) omitted by the {}-row cap; pass filter to narrow)",
                shown,
                matches,
                frame_top_omitted,
                INSPECT_FRAME_TOP_LIMIT,
                row_cap_omitted,
                INSPECT_OUTPUT_ROW_LIMIT
            ),
            (true, false) => format!(
                "...(output truncated: showing {} of {} matched rows; {} frame TabItem/Edit row(s) omitted by the {}-item frame cap)",
                shown,
                matches,
                frame_top_omitted,
                INSPECT_FRAME_TOP_LIMIT
            ),
            (false, _) => format!(
                "...(output truncated: showing {} of {} matched rows; pass filter to narrow)",
                shown, matches
            ),
        };
        lines.push(footer);
    }

    if !filter.is_empty() {
        lines.push(
            "Note: filter matches individual elements only (not neighboring table cells/rows); omit filter with include_text=true to read surrounding table/list content, or filter by \"Hyperlink\" (checking the returned element kind) to narrow to clickable titles/links."
                .into(),
        );
    }

    if matches == 0 {
        if !filter.is_empty() || !include_text {
            if include_vision {
                lines.push(format!(
                    "No matching elements in the captured accessibility snapshot. Try {} without filter; if content is still missing, call {}.",
                    inspect_unfiltered_call, screenshot_call
                ));
            } else {
                lines.push(format!(
                    "No matching elements in the captured accessibility snapshot. Try {} without filter.",
                    inspect_unfiltered_call
                ));
            }
        } else if include_vision {
            lines.push(format!(
                "No matching elements in the captured accessibility snapshot; call {} to inspect visible content.",
                screenshot_call
            ));
        } else {
            lines.push("No matching elements in the captured accessibility snapshot.".into());
        }
    }

    if tree_truncated {
        if include_vision {
            lines.push(format!(
                "Note: The accessibility snapshot is incomplete; changing filter does not expand the captured tree. Call {} to inspect visible content, or scroll if the target is offscreen.",
                screenshot_call
            ));
        } else {
            lines.push(
                "Note: The accessibility snapshot is incomplete; changing filter does not expand the captured tree. Scroll if the target content is offscreen."
                    .into(),
            );
        }
    }

    lines.join("\n")
}

pub(crate) const LAUNCH_REUSED_EXISTING_HINT: &str = "This window already existed. Launching or activating an app does not confirm creation of a new document, page, or tab. Use the app's New action and verify the resulting content if creation was requested.";
pub(crate) const LAUNCH_FOCUS_UNCONFIRMED_NOTE: &str = "Activation/focus of the target window was not confirmed; verify the foreground window before sending input.";

pub(crate) fn build_launch_app_receipt(
    w: &WindowInfo,
    pre_windows: Option<&[WindowInfo]>,
    post_foreground: Option<&[WindowInfo]>,
) -> Value {
    let (reused_existing, already_focused) = match pre_windows {
        Some(rows) => match rows.iter().find(|prev| prev.same_identity(w)) {
            Some(prev) => (Some(true), Some(prev.active && !prev.min)),
            None => (Some(false), Some(false)),
        },
        None => (None, None),
    };
    let matched_post = post_foreground.and_then(|rows| rows.iter().find(|r| r.same_identity(w)));
    let focused_after = post_foreground.map(|rows| {
        rows.iter()
            .find(|r| r.active && !r.min)
            .is_some_and(|aw| aw.same_identity(w))
    });
    let title = matched_post
        .map(|r| r.title.as_str())
        .filter(|t| !t.is_empty())
        .unwrap_or(w.title.as_str());
    let mut obj = json!({
        "ok": true,
        "window_id": w.id,
        "app": w.uwp.as_deref().unwrap_or(&w.name),
        "title": title,
        "reused_existing": reused_existing,
        "already_focused": already_focused,
        "focused_after": focused_after,
    });
    let mut hint_parts: Vec<&str> = Vec::new();
    if reused_existing == Some(true) {
        hint_parts.push(LAUNCH_REUSED_EXISTING_HINT);
    }
    if focused_after == Some(false) {
        hint_parts.push(LAUNCH_FOCUS_UNCONFIRMED_NOTE);
    }
    if !hint_parts.is_empty() {
        obj["hint"] = json!(hint_parts.join(" "));
    }
    obj
}

/// Parse an optional `window_id` JSON argument strictly:
/// - omitted or `null` -> `Ok(None)` (target active foreground window)
/// - string -> `Ok(Some(s))` (empty string behaves as omitted in `resolve_window_arg`)
/// - any other JSON type (e.g. numeric `200`, bool, array, object) -> explicit error so
///   a caller passing `"window_id": 200` never silently falls back to the wrong active window.
pub(crate) fn parse_optional_window_id(args: &Value) -> Result<Option<&str>, String> {
    match args.get("window_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(other) => Err(format!(
            "`window_id` must be a string (e.g. \"{}\"), got {}",
            other, other
        )),
    }
}

#[derive(Default)]
pub(super) enum PinnedTarget {
    #[default]
    Unpinned,
    Resolved(Box<WindowInfo>),
    Failed,
}

#[derive(Default)]
pub(super) struct ToolWindowTrace {
    pub(super) pinned_target: PinnedTarget,
    pub(super) ctrl_map_fresh_for_win: Option<WindowInfo>,
    pub(super) target_win: Option<WindowInfo>,
    pub(super) observed_active: Option<WindowInfo>,
    pub(super) focus_requested: bool,
}

fn check_pinned_target(trace: &Option<&mut ToolWindowTrace>, w: &WindowInfo) -> Option<String> {
    match trace.as_deref().map(|t| &t.pinned_target)? {
        PinnedTarget::Unpinned => None,
        PinnedTarget::Failed => Some(
            "error: target window could not be resolved before execution; re-inspect before retrying"
                .to_string(),
        ),
        PinnedTarget::Resolved(pt) => {
            if !w.same_identity(pt) {
                Some(format!(
                    "error: target window changed from '{}' (window_id={}) to '{}' (window_id={}) before execution; re-inspect before retrying",
                    pt.title, pt.id, w.title, w.id
                ))
            } else {
                None
            }
        }
    }
}

fn set_trace_target(trace: &mut Option<&mut ToolWindowTrace>, w: &WindowInfo) {
    if let Some(t) = trace.as_deref_mut() {
        t.target_win = Some(w.clone());
    }
}

fn set_trace_observed(trace: &mut Option<&mut ToolWindowTrace>, obs: Option<&WindowInfo>) {
    if let Some(t) = trace.as_deref_mut() {
        t.observed_active = obs.cloned();
    }
}

fn mark_trace_focus_requested(trace: &mut Option<&mut ToolWindowTrace>) {
    if let Some(t) = trace.as_deref_mut() {
        t.focus_requested = true;
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_agent_tool(
    backend: &dyn DesktopBackend,
    kv: &KvMemClient,
    cfg: &EngineConfig,
    name: &str,
    args: &Value,
    spoken: &str,
    default_cwd: Option<&str>,
    open_doc_paths: &[String],
    last_ctrl_map: &std::collections::BTreeMap<String, String>,
    last_visual: Option<&LastVisualFrame>,
    saved_draw_shot: Option<&SavedWindowShot>,
    last_pointer: Option<(&str, i32, i32)>,
    require_fresh_screenshot: bool,
    just_zoomed: bool,
    escalate_refine: bool,
    visual_only_window: bool,
    include_vision: bool,
    fast_intermediate: bool,
    captured_window_out: Option<&mut Option<WindowInfo>>,
    workers: &Arc<BackgroundWorkerManager>,
    async_worker_enabled: bool,
    telemetry: &TurnTelemetry,
    cancel: CancellationToken,
    launched_window_out: Option<&mut Option<WindowInfo>>,
    mut trace: Option<&mut ToolWindowTrace>,
    motion_buf_out: Option<&mut Option<super::motion_buffer::MotionRingBuffer>>,
    system_audio: Option<&dyn crate::types::SystemAudioProvider>,
    screen_memory: Option<&crate::planner::screen_memory::ScreenMemoryStore>,
) -> (String, Option<String>, bool) {
    if matches!(
        name,
        "launch_app"
            | "open_file"
            | "window_action"
            | "act_control"
            | "send_keys"
            | "paste_text"
            | "click_point"
            | "drag_point"
            | "draw_path"
            | "desktop_overlay"
    ) {
        if let Err(err) = crate::policy::SecurityPolicy::from_env().check_gui_mutation(name) {
            return (format!("error: {err}"), None, true);
        }
    }
    match name {
        "list_windows" => match backend.list_windows(false, false).await {
            Ok(rows) => {
                let compact: Vec<Value> = rows
                    .iter()
                    .filter(|w| !w.is_self_window())
                    .take(20)
                    .map(|w| {
                        json!({
                            "id": w.id,
                            "app": w.uwp.as_deref().unwrap_or(&w.name),
                            "name": w.name,
                            "title": w.title,
                            "active": w.active,
                            "min": w.min,
                            "folder": w.folder,
                            "doc_path": w.doc_path,
                        })
                    })
                    .collect();
                (
                    serde_json::to_string(&compact).unwrap_or_default(),
                    None,
                    false,
                )
            }
            Err(e) => (format!("error: {}", e), None, true),
        },
        "list_apps" => {
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            match backend.list_apps().await {
                Ok(apps) => {
                    let filtered: Vec<_> = apps
                        .into_iter()
                        .filter(|a| {
                            q.is_empty()
                                || a.display_name.to_lowercase().contains(&q)
                                || a.id.to_lowercase().contains(&q)
                        })
                        .take(30)
                        .collect();
                    (
                        serde_json::to_string(&filtered).unwrap_or_default(),
                        None,
                        false,
                    )
                }
                Err(e) => (format!("error: {}", e), None, true),
            }
        }
        "launch_app" => {
            let Some(app_name) = args.get("name").and_then(|v| v.as_str()) else {
                return ("error: missing name".into(), None, true);
            };
            let alt = args.get("alt").and_then(|v| v.as_str());
            let pre_windows = backend.list_windows(false, false).await.ok();
            let pending_gui_snap = capture_pending_gui_snapshot(app_name, default_cwd, true);
            if !telemetry.gate_action(&cancel).await {
                return ("error: cancelled by user".into(), None, true);
            }
            match backend.launch_app(app_name, alt).await {
                Ok(Some(w)) => {
                    let post_fg = backend.list_windows(true, false).await.ok();
                    let mut receipt =
                        build_launch_app_receipt(&w, pre_windows.as_deref(), post_fg.as_deref());
                    if receipt.get("reused_existing").and_then(|v| v.as_bool()) != Some(true) {
                        if let Some(sid) = pending_gui_snap.and_then(|s| s.commit("launch_app")) {
                            receipt["snapshot_id"] = json!(sid);
                        }
                    }
                    set_trace_target(&mut trace, &w);
                    let active_after = post_fg
                        .as_deref()
                        .and_then(|v| v.iter().find(|x| x.active && !x.id.is_empty()));
                    set_trace_observed(&mut trace, active_after);
                    if let Some(slot) = launched_window_out {
                        *slot = Some(w);
                    }
                    (receipt.to_string(), None, false)
                }
                Ok(None) => (
                    format!("error: app '{}' not found or failed to open", app_name),
                    None,
                    true,
                ),
                Err(e) => (format!("error: {}", e), None, true),
            }
        }
        "window_action" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let act_s = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
            let act = match act_s {
                "focus" => WindowAction::Focus,
                "minimize" => WindowAction::Minimize,
                "maximize" => WindowAction::Maximize,
                "restore" => WindowAction::Restore,
                "close" => WindowAction::Close,
                "closeAll" => WindowAction::CloseAll,
                _ => return ("error: invalid action".into(), None, true),
            };
            if wid.map(|s| s.eq_ignore_ascii_case("all")).unwrap_or(false)
                && matches!(
                    act,
                    WindowAction::Close | WindowAction::CloseAll | WindowAction::Minimize
                )
            {
                let exclude: std::collections::HashSet<String> = args
                    .get("exclude_window_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                let single_act = if act == WindowAction::Minimize {
                    WindowAction::Minimize
                } else {
                    WindowAction::Close
                };
                let rows = backend.list_windows(false, false).await.unwrap_or_default();
                let targets: Vec<WindowInfo> = rows
                    .into_iter()
                    .filter(|w| !w.id.is_empty() && !w.is_self_window() && !exclude.contains(&w.id))
                    .collect();
                let mut acted = Vec::new();
                for w in &targets {
                    if backend.window_action(w, single_act).await.unwrap_or(false) {
                        acted.push(w.title.clone());
                    }
                }
                let remaining = if single_act == WindowAction::Close && !targets.is_empty() {
                    tokio::time::sleep(Duration::from_millis(320)).await;
                    let target_ids: std::collections::HashSet<String> =
                        targets.iter().map(|w| w.id.clone()).collect();
                    backend
                        .list_windows(false, false)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|w| target_ids.contains(&w.id) && !w.is_self_window())
                        .count()
                } else {
                    0
                };
                return (
                    json!({
                        "ok": true,
                        "action": act_s,
                        "targeted": targets.len(),
                        "acted_count": acted.len(),
                        "remaining_count": remaining,
                        "windows": acted,
                    })
                    .to_string(),
                    None,
                    false,
                );
            }
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            if matches!(act, WindowAction::Close | WindowAction::CloseAll) && w.is_self_window() {
                return ("error: protected assistant window".into(), None, true);
            }
            set_trace_target(&mut trace, &w);
            let pre_close_ids: std::collections::HashSet<String> = if act == WindowAction::Close {
                backend
                    .list_windows(false, false)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| r.id)
                    .collect()
            } else {
                std::collections::HashSet::new()
            };
            match backend.window_action(&w, act).await {
                Ok(ok) => {
                    if ok && act == WindowAction::Close {
                        let mut still_open = true;
                        let mut active_win: Option<WindowInfo> = None;
                        let mut modal_win: Option<WindowInfo> = None;
                        for wait_ms in [110u64, 120, 140] {
                            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                            let rows = backend.list_windows(false, false).await.unwrap_or_default();
                            still_open = rows.iter().any(|r| r.id == w.id);
                            active_win = rows.iter().find(|r| r.active && !r.min).cloned();
                            modal_win = rows
                                .iter()
                                .find(|r| {
                                    !pre_close_ids.contains(&r.id)
                                        && !r.min
                                        && ((w.pid != 0 && r.pid == w.pid) || r.active)
                                })
                                .cloned();
                            if !still_open || modal_win.is_some() {
                                break;
                            }
                        }
                        if still_open {
                            if let Some(ref mw) = modal_win {
                                if !mw.active {
                                    let _ = backend.window_action(mw, WindowAction::Focus).await;
                                    tokio::time::sleep(Duration::from_millis(80)).await;
                                    if let Ok(rows) = backend.list_windows(true, false).await {
                                        active_win = rows.into_iter().find(|r| r.active && !r.min);
                                    }
                                }
                            }
                            let mut obj = json!({
                                "ok": true,
                                "closed": false,
                                "still_open": true,
                                "window_id": w.id,
                                "title": w.title,
                            });
                            if let Some(ref aw) = active_win {
                                set_trace_observed(&mut trace, Some(aw));
                                obj["active_window_id"] = json!(aw.id);
                                obj["active_window_title"] = json!(aw.title);
                            }
                            if let Some(ref mw) = modal_win {
                                obj["modal_window_id"] = json!(mw.id);
                                obj["modal_window_title"] = json!(mw.title);
                            } else if active_win
                                .as_ref()
                                .map(|a| a.id != w.id && (w.pid == 0 || a.pid != w.pid))
                                .unwrap_or(true)
                            {
                                // Background window stayed open (e.g. in-window unsaved prompt)
                                // without stealing focus: read its accessibility controls directly.
                                if let Ok(snap) = backend.read_uia(&w, 360, 28, false).await {
                                    let ctrls: Vec<String> = super::ui::project_control_rows(&snap)
                                        .into_iter()
                                        .take(24)
                                        .map(|(_, row)| row)
                                        .collect();
                                    if !ctrls.is_empty() {
                                        obj["dialog_controls"] = json!(ctrls);
                                    }
                                }
                            }
                            return (obj.to_string(), None, false);
                        }
                        set_trace_observed(&mut trace, active_win.as_ref());
                        return (
                            json!({
                                "ok": true,
                                "closed": true,
                                "still_open": false,
                                "window_id": w.id,
                                "title": w.title,
                            })
                            .to_string(),
                            None,
                            false,
                        );
                    }
                    if ok && act == WindowAction::Focus {
                        mark_trace_focus_requested(&mut trace);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let obs = query_active_window(backend).await;
                        set_trace_observed(&mut trace, obs.as_ref());
                        if obs.as_ref().is_none_or(|aw| !aw.same_identity(&w)) {
                            let reason = match obs.as_ref() {
                                Some(aw) => format!(
                                    "failed to activate target window '{}' (window_id={}); active foreground window is '{}' (window_id={})",
                                    w.title, w.id, aw.title, aw.id
                                ),
                                None => format!(
                                    "failed to verify activation of target window '{}' (window_id={})",
                                    w.title, w.id
                                ),
                            };
                            return (
                                json!({
                                    "ok": false,
                                    "window_id": w.id,
                                    "title": w.title,
                                    "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                                    "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                                    "error": reason,
                                })
                                .to_string(),
                                None,
                                true,
                            );
                        }
                    } else if !ok && act == WindowAction::Focus {
                        let obs = query_active_window(backend).await;
                        set_trace_observed(&mut trace, obs.as_ref());
                        let reason = match obs.as_ref() {
                            Some(aw) if !aw.same_identity(&w) => format!(
                                "failed to focus target window '{}' (window_id={}); active foreground window is '{}' (window_id={}) — a modal dialog or popup may be blocking this window; inspect or dismiss the active window first",
                                w.title, w.id, aw.title, aw.id
                            ),
                            _ => format!(
                                "failed to focus target window '{}' (window_id={})",
                                w.title, w.id
                            ),
                        };
                        return (
                            json!({
                                "ok": false,
                                "window_id": w.id,
                                "title": w.title,
                                "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                                "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                                "error": reason,
                            })
                            .to_string(),
                            None,
                            true,
                        );
                    } else if ok && act == WindowAction::Minimize {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let obs = query_active_window(backend).await;
                        set_trace_observed(&mut trace, obs.as_ref());
                    }
                    (
                        json!({"ok": ok, "window_id": w.id, "title": w.title}).to_string(),
                        None,
                        !ok,
                    )
                }
                Err(e) => (format!("error: {}", e), None, true),
            }
        }
        "inspect_window" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v.map(str::trim).filter(|s| !s.is_empty()),
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let filter = args.get("filter").and_then(|v| v.as_str()).unwrap_or("");
            let include_text = args
                .get("include_text")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: target window not found".into(), None, true);
            };
            // Preserve explicit `window_id` in recovery guidance only when targeting a
            // non-foreground (background) window so foreground calls with/without explicit
            // `window_id` emit identical deterministic outputs for repeat detection.
            let bg_target_wid = wid.filter(|_| !w.active);
            match backend.read_uia(&w, 900, 46, include_text).await {
                Ok(snap) => (
                    format_inspect_window_output(
                        &snap,
                        filter,
                        include_text,
                        include_vision,
                        bg_target_wid,
                    ),
                    None,
                    false,
                ),
                Err(e) => (format!("error: {}", e), None, true),
            }
        }
        "inspect_dom" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let filter = args.get("filter").and_then(|v| v.as_str()).unwrap_or("");
            let selector = args.get("selector").and_then(|v| v.as_str()).unwrap_or("");
            let max_items = args.get("max_items").and_then(|v| v.as_u64()).unwrap_or(60) as usize;
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: target window not found".into(), None, true);
            };
            let (out, is_err) =
                crate::grounding::dom::inspect_browser_dom(&w, filter, selector, max_items).await;
            (out, None, is_err)
        }
        "act_control" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let Some(raw_key) = args.get("key").and_then(|v| v.as_str()) else {
                return ("error: missing key".into(), None, true);
            };
            let key = normalize_control_key(raw_key);
            if key.is_empty() {
                return ("error: missing key".into(), None, true);
            }
            let act = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("invoke");
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            if let Some(err) = check_pinned_target(&trace, &w) {
                return (err, None, true);
            }
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            set_trace_target(&mut trace, &w);
            if !w.active {
                let (focused, focus_err) =
                    unwrap_backend_bool(backend.window_action(&w, WindowAction::Focus).await);
                if !focused {
                    let obs = query_active_window(backend).await;
                    set_trace_observed(&mut trace, obs.as_ref());
                    let reason = focus_err.unwrap_or_else(|| match obs.as_ref() {
                        Some(aw) if !aw.same_identity(&w) => format!(
                            "failed to focus target window '{}' (window_id={}) before act_control; active foreground window is '{}' (window_id={}) — a modal dialog may be blocking it",
                            w.title, w.id, aw.title, aw.id
                        ),
                        _ => format!(
                            "failed to focus target window '{}' (window_id={}) before act_control",
                            w.title, w.id
                        ),
                    });
                    return (format!("error: {}", reason), None, true);
                }
                mark_trace_focus_requested(&mut trace);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let before_win = if cfg.verify_enabled && matches!(act, "invoke" | "click") {
                backend
                    .list_windows(true, true)
                    .await
                    .ok()
                    .and_then(|v| v.into_iter().find(|x| x.active && x.same_identity(&w)))
                    .unwrap_or_else(|| w.clone())
            } else {
                w.clone()
            };
            let ctrl_cache_trusted = trace
                .as_deref()
                .and_then(|t| t.ctrl_map_fresh_for_win.as_ref())
                .is_some_and(|cw| cw.same_identity(&w));
            let cached_ctrl_row = if ctrl_cache_trusted {
                last_ctrl_map.get(key).map(|s| s.as_str())
            } else {
                None
            };
            let mut live_ctrl_row: Option<String> = None;
            if (cfg.confirm_destructive || cfg.verify_enabled)
                && matches!(act, "invoke" | "click")
                && cached_ctrl_row.is_none()
            {
                if let Ok(snap) = backend.read_uia(&w, 360, 28, false).await {
                    let win_rect = parse_window_bounds(&before_win);
                    live_ctrl_row = snap.elements.iter().find(|el| {
                        normalize_control_key(&el.key) == key
                    }).map(|el| {
                        let coord_tag = match (win_rect, el.bounds) {
                            (Some([wl, wt, wr, wb]), Some([el_l, el_t, el_r, el_b]))
                                if wr > wl && wb > wt =>
                            {
                                let cx = ((((el_l + el_r) / 2 - wl) as f64 * 1000.0)
                                    / (wr - wl) as f64)
                                    .round()
                                    .clamp(0.0, 1000.0) as i32;
                                let cy = ((((el_t + el_b) / 2 - wt) as f64 * 1000.0)
                                    / (wb - wt) as f64)
                                    .round()
                                    .clamp(0.0, 1000.0) as i32;
                                format!(" @({},{})", cx, cy)
                            }
                            _ => String::new(),
                        };
                        let state_tag = if el.kind == "CheckBox" || el.kind == "RadioButton" {
                            if el.selected {
                                " [checked]"
                            } else {
                                " [unchecked]"
                            }
                        } else if el.selected {
                            " [selected]"
                        } else {
                            ""
                        };
                        format!(
                            "[{}] {} \"{}\"{}{}",
                            el.key, el.kind, el.name, state_tag, coord_tag
                        )
                    });
                }
            }
            let ctrl_row_before = cached_ctrl_row
                .or(live_ctrl_row.as_deref())
                .unwrap_or("");
            if cfg.confirm_destructive
                && matches!(act, "invoke" | "click")
                && is_destructive_gui_target(ctrl_row_before)
            {
                let lbl = extract_quoted_control_label(ctrl_row_before);
                let target_halo = parse_window_bounds(&before_win).and_then(|wb| {
                    extract_at_coords(ctrl_row_before).map(|(ux, uy)| {
                        let (hx, hy) = map_point([ux, uy], wb);
                        HaloTarget {
                            x: hx,
                            y: hy,
                            width: Some(180),
                            height: Some(36),
                            label: format!("待确认 · {}", lbl.chars().take(18).collect::<String>()),
                            style: HaloStyle::Risky,
                        }
                    })
                });
                if let Some(ref th) = target_halo {
                    backend.emit_halo(th);
                }
                telemetry.observe(format!("等待本地确认高危操作 · {}", lbl));
                let dec = backend
                    .request_confirmation(&ConfirmRequest {
                        action_label: format!("点击「{}」", lbl),
                        detail: "此操作将发送内容或执行不可逆修改，请确认是否继续".into(),
                        timeout_secs: 10,
                        target: target_halo,
                    })
                    .await;
                backend.clear_halo();
                if dec != ConfirmDecision::Confirmed {
                    if dec == ConfirmDecision::Stopped {
                        cancel.cancel();
                    }
                    let dec_str = match dec {
                        ConfirmDecision::Cancelled => "cancelled",
                        ConfirmDecision::Stopped => "stopped",
                        ConfirmDecision::TimedOut => "timed_out",
                        ConfirmDecision::Confirmed => "confirmed",
                    };
                    return (
                        json!({
                            "ok": false,
                            "cancelled_by_user": true,
                            "decision": dec_str,
                            "control": lbl,
                            "reason": "Local Confirm gate paused and cancelled this destructive action. Do NOT retry; inform the user cleanly."
                        })
                        .to_string(),
                        None,
                        false,
                    );
                }
            }
            let is_toggle_ctrl =
                ctrl_row_before.contains(" CheckBox ") || ctrl_row_before.contains(" RadioButton ");
            let prev_toggle_checked = if ctrl_row_before.contains("[checked]")
                || ctrl_row_before.contains("[selected]")
            {
                Some(true)
            } else if ctrl_row_before.contains("[unchecked]") || is_toggle_ctrl {
                Some(false)
            } else {
                None
            };
            match confirm_foreground_and_gate(backend, &w, telemetry, &cancel).await {
                ForegroundGateResult::Ready(_, _) => {}
                ForegroundGateResult::Cancelled(obs) => {
                    set_trace_observed(&mut trace, obs.as_ref());
                    return ("error: act_control cancelled before dispatch".into(), None, true);
                }
                ForegroundGateResult::LostFocus(obs, reason) => {
                    set_trace_observed(&mut trace, obs.as_ref());
                    return (format!("error: {}; skipped act_control", reason), None, true);
                }
            }
            let mut fell_back_to_click = false;
            let mut fell_back_to_invoke = false;
            let mut fell_back_to_coords: Option<[i32; 2]> = None;
            let mut verified_after: Option<WindowInfo> = None;
            let mut act_err: Option<String> = None;
            let ctrl_coords_before = if ctrl_cache_trusted || live_ctrl_row.is_some() {
                extract_at_coords(ctrl_row_before)
            } else {
                None
            };
            let ok = match act {
                "click" => {
                    let (r, e1) = unwrap_backend_bool(backend.click_uia(&w, key).await);
                    if !r {
                        fell_back_to_invoke = true;
                        let (r2, e2) =
                            unwrap_backend_bool(backend.invoke_uia(&w, key, false).await);
                        if !r2 {
                            act_err = e2.or(e1);
                        }
                        r2
                    } else if is_toggle_ctrl {
                        // A 14x14 px checkbox tick rarely trips a coarse 48x32 luma diff;
                        // verify the control's actual accessibility selected/checked state
                        // instead of double-toggling it back off with a blind fallback.
                        tokio::time::sleep(Duration::from_millis(75)).await;
                        let toggled_ok = backend
                            .read_uia(&w, 360, 28, false)
                            .await
                            .ok()
                            .and_then(|snap| {
                                snap.elements
                                    .into_iter()
                                    .find(|e| e.key == key)
                                    .map(|e| Some(e.selected) != prev_toggle_checked)
                            })
                            .unwrap_or(true);
                        if !toggled_ok {
                            fell_back_to_invoke = true;
                            let _ = backend.invoke_uia(&w, key, false).await;
                        }
                        true
                    } else if cfg.verify_enabled {
                        let mut changed = false;
                        for wait_ms in [40u64, 65] {
                            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                            verified_after = backend
                                .list_windows(true, true)
                                .await
                                .ok()
                                .and_then(|v| v.into_iter().find(|x| x.active && !x.min));
                            if let Some(ref aw) = verified_after {
                                if assess_change(&before_win, aw).verdict != Verdict::Unchanged {
                                    changed = true;
                                    break;
                                }
                            }
                        }
                        if !changed {
                            fell_back_to_invoke = true;
                            verified_after = None;
                            let _ = backend.invoke_uia(&w, key, false).await;
                        }
                        true
                    } else {
                        true
                    }
                }
                "invoke" => {
                    let (r, e1) = unwrap_backend_bool(backend.invoke_uia(&w, key, false).await);
                    if !r {
                        // If synchronous COM Invoke() timed out because the button already opened
                        // a nested modal dialog, confirm whether a new active window appeared
                        // before falling back (never double-click an already-activated button).
                        let modal_opened_on_timeout = e1
                            .as_deref()
                            .is_some_and(|m| m.contains("timed out") || m.contains("busy"));
                        let spawned_win = if modal_opened_on_timeout {
                            query_active_window(backend)
                                .await
                                .filter(|aw| !aw.same_identity(&before_win))
                        } else {
                            None
                        };
                        if let Some(aw) = spawned_win {
                            verified_after = Some(aw);
                            true
                        } else {
                            fell_back_to_click = true;
                            let (r2, e2) = unwrap_backend_bool(backend.click_uia(&w, key).await);
                            if !r2 {
                                act_err = e2.or(e1);
                            }
                            r2
                        }
                    } else if is_toggle_ctrl {
                        tokio::time::sleep(Duration::from_millis(75)).await;
                        let toggled_ok = backend
                            .read_uia(&w, 360, 28, false)
                            .await
                            .ok()
                            .and_then(|snap| {
                                snap.elements
                                    .into_iter()
                                    .find(|e| e.key == key)
                                    .map(|e| Some(e.selected) != prev_toggle_checked)
                            })
                            .unwrap_or(true);
                        if !toggled_ok {
                            fell_back_to_click = true;
                            let _ = backend.click_uia(&w, key).await;
                        }
                        true
                    } else if cfg.verify_enabled {
                        let mut changed = false;
                        for wait_ms in [40u64, 65] {
                            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                            verified_after = backend
                                .list_windows(true, true)
                                .await
                                .ok()
                                .and_then(|v| v.into_iter().find(|x| x.active && !x.min));
                            if let Some(ref aw) = verified_after {
                                if assess_change(&before_win, aw).verdict != Verdict::Unchanged {
                                    changed = true;
                                    break;
                                }
                            }
                        }
                        if !changed {
                            fell_back_to_click = true;
                            verified_after = None;
                            let _ = backend.click_uia(&w, key).await;
                        }
                        true
                    } else {
                        true
                    }
                }
                "fill" => {
                    let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    let submit = args
                        .get("submit")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let snap = match backend.read_uia(&w, 900, 46, false).await {
                        Ok(s) => s,
                        Err(e) if e.to_string().contains("UIA worker busy") => {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            match backend.read_uia(&w, 900, 46, false).await {
                                Ok(s) => s,
                                Err(e2) => {
                                    return (
                                        format!(
                                            "error: failed to verify target control '{}' before filling in window '{}': {}",
                                            key, before_win.title, e2
                                        ),
                                        None,
                                        true,
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            return (
                                format!(
                                    "error: failed to verify target control '{}' before filling in window '{}': {}",
                                    key, before_win.title, e
                                ),
                                None,
                                true,
                            );
                        }
                    };
                    let Some(target_el) = snap.elements.iter().find(|e| e.key == key) else {
                        return (
                            format!(
                                "error: target control '{}' not found in window '{}' — call inspect_window first to get valid [key] IDs",
                                key, before_win.title
                            ),
                            None,
                            true,
                        );
                    };
                    if let Err(reason) =
                        crate::grounding::surface::validate_fillable_control(target_el)
                    {
                        return (
                            format!(
                                "error: {} ('{}' in window '{}')",
                                reason, key, before_win.title
                            ),
                            None,
                            true,
                        );
                    }
                    let (via_val, e1) =
                        unwrap_backend_bool(backend.set_value_uia(&w, key, text).await);
                    let typed = if via_val {
                        true
                    } else {
                        let (clicked, e2) = unwrap_backend_bool(backend.click_uia(&w, key).await);
                        if clicked {
                            tokio::time::sleep(Duration::from_millis(45)).await;
                            let _ = backend
                                .send_keys(&w, &[("a".into(), vec!["ctrl".into()])])
                                .await;
                            tokio::time::sleep(Duration::from_millis(35)).await;
                            let (pasted, e3) =
                                unwrap_backend_bool(backend.paste_text(&w, text).await);
                            if !pasted {
                                act_err = e3.or(e1);
                            }
                            pasted
                        } else {
                            act_err = e2.or(e1);
                            false
                        }
                    };
                    if typed && submit {
                        tokio::time::sleep(Duration::from_millis(55)).await;
                        let _ = backend.send_keys(&w, &[("enter".into(), vec![])]).await;
                    }
                    typed
                }
                _ => return ("error: unsupported action".into(), None, true),
            };
            // Universal accessibility-IPC fallback: if invoke/click failed due to a transient
            // accessibility worker busy/timeout error while fresh verified coordinates `@(ux, uy)`
            // are already known for this control in the target window, click those coordinates
            // directly so modal dialogs and heavy trees never stall execution.
            let ok = if !ok && matches!(act, "invoke" | "click") {
                let uia_ipc_stalled = act_err
                    .as_deref()
                    .is_some_and(|e| e.contains("busy") || e.contains("timed out"));
                if uia_ipc_stalled {
                    if let Some(aw) = query_active_window(backend)
                        .await
                        .filter(|aw| !aw.same_identity(&before_win))
                    {
                        verified_after = Some(aw);
                        act_err = None;
                        true
                    } else if let Some((ux, uy)) = ctrl_coords_before {
                        let (rc, ec) = unwrap_backend_bool(
                            backend
                                .click_window_relative_button(
                                    &w,
                                    ux.clamp(1, 999),
                                    uy.clamp(1, 999),
                                    MouseButton::Left,
                                )
                                .await,
                        );
                        if rc {
                            fell_back_to_coords = Some([ux.clamp(1, 999), uy.clamp(1, 999)]);
                            act_err = None;
                            true
                        } else {
                            if ec.is_some() {
                                act_err = ec;
                            }
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                ok
            };
            if !ok {
                if let Some(err) = act_err {
                    return (
                        format!(
                            "error: act_control failed for key '{}' in window '{}': {}",
                            key, before_win.title, err
                        ),
                        None,
                        true,
                    );
                }
                return (
                    format!(
                        "error: act_control failed for key '{}' in window '{}' — call inspect_window first to get valid [key] IDs",
                        key, before_win.title
                    ),
                    None,
                    true,
                );
            }
            let mut after_win = if let Some(aw) = verified_after {
                Some(aw)
            } else {
                let settle_ms = if act == "fill" { 50 } else { 75 };
                tokio::time::sleep(Duration::from_millis(settle_ms)).await;
                backend
                    .list_windows(
                        true,
                        cfg.verify_enabled && matches!(act, "invoke" | "click"),
                    )
                    .await
                    .ok()
                    .and_then(|v| v.into_iter().find(|x| x.active && !x.min))
            };
            // If clicking a control visibly changed the window content without yet updating
            // the title (e.g., opening a document from an app start screen), poll once more
            // briefly so `active_title` and `active_doc_path` reflect the real opened target.
            if matches!(act, "invoke" | "click") {
                if let Some(ref aw) = after_win {
                    let chk0 = assess_change(&before_win, aw);
                    if aw.title == before_win.title && chk0.verdict == Verdict::Confirmed {
                        tokio::time::sleep(Duration::from_millis(220)).await;
                        if let Some(aw2) = backend
                            .list_windows(true, false)
                            .await
                            .ok()
                            .and_then(|v| v.into_iter().find(|x| x.active && !x.min))
                        {
                            if aw2.title != before_win.title
                                || aw2.id != before_win.id
                                || aw2.doc_path != before_win.doc_path
                            {
                                after_win = Some(aw2);
                            }
                        }
                    }
                }
            }
            let after_title = after_win
                .as_ref()
                .map(|x| x.title.clone())
                .unwrap_or_default();
            let after_doc_path = after_win.as_ref().and_then(|x| x.doc_path.clone());
            let after_wid = after_win
                .as_ref()
                .map(|x| x.id.clone())
                .unwrap_or_else(|| before_win.id.clone());
            set_trace_observed(&mut trace, after_win.as_ref());
            let active_window_changed = after_win
                .as_ref()
                .map(|aw| !aw.same_identity(&before_win))
                .unwrap_or(!after_wid.is_empty() && after_wid != before_win.id);
            let (screen_changed, verify_str) = match after_win {
                Some(ref aw) => {
                    let chk = assess_change(&before_win, aw);
                    let v = match chk.verdict {
                        Verdict::Confirmed => format!("confirmed/{}", chk.signal),
                        Verdict::Unchanged => format!("unchanged/{}", chk.signal),
                        Verdict::Uncertain => format!("uncertain/{}", chk.signal),
                    };
                    (
                        aw.title != before_win.title
                            || active_window_changed
                            || chk.verdict == Verdict::Confirmed,
                        v,
                    )
                }
                None => (false, "uncertain/none".into()),
            };
            let mut receipt = json!({
                "ok": ok,
                "before_title": before_win.title,
                "active_title": after_title,
                "active_doc_path": after_doc_path,
                "active_window_id": after_wid,
                "active_window_changed": active_window_changed,
                "screen_changed": screen_changed,
                "verify": verify_str,
                "click_fallback": fell_back_to_click,
                "invoke_fallback": fell_back_to_invoke,
            });
            if let Some(coords) = fell_back_to_coords {
                receipt["coords_fallback"] = json!(coords);
            }
            (receipt.to_string(), None, !ok)
        }
        "send_keys" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            if let Some(err) = check_pinned_target(&trace, &w) {
                return (err, None, true);
            }
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            let mut text_arg = args.get("text").and_then(|v| v.as_str());
            if text_arg.is_some_and(contains_multiline_formulas)
                && !is_plain_text_doc_path(w.doc_path.as_deref())
            {
                return (multiline_formula_rejection_receipt(&w.id), None, true);
            }
            let mut raw_chords: Vec<(String, Vec<String>)> = Vec::new();
            if let Some(text) = text_arg {
                if let Some(special) = parse_braced_special_keys(text) {
                    raw_chords.extend(special);
                    text_arg = None;
                } else if args.get("chords").is_none()
                    && parse_caret_ctrl_shorthand(text).is_some()
                {
                    if let Some(ch) = parse_caret_ctrl_shorthand(text) {
                        raw_chords.extend(ch);
                        text_arg = None;
                    }
                } else if visual_only_window {
                    if let Some(nav) = parse_bare_nav_key_for_visual(text) {
                        raw_chords.extend(nav);
                        text_arg = None;
                    }
                }
            }
            // Validate the entire `chords` array BEFORE focusing or dispatching any key.
            match parse_and_validate_send_keys_chords(args.get("chords")) {
                Ok(validated) => raw_chords.extend(validated),
                Err(err) => {
                    return (format!("error: {}", err), None, true);
                }
            }
            let chords = assemble_send_keys_chords(text_arg, raw_chords);
            if chords.is_empty() {
                return ("error: missing text or chords".into(), None, true);
            }
            set_trace_target(&mut trace, &w);
            if !w.active {
                if cancel.is_cancelled() || !telemetry.gate_action(&cancel).await {
                    let obs = query_active_window(backend).await;
                    set_trace_observed(&mut trace, obs.as_ref());
                    return (
                        json!({
                            "ok": false,
                            "sent": 0,
                            "window_id": w.id,
                            "cancelled": true,
                            "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                            "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                            "error": "send_keys cancelled before window focus",
                        })
                        .to_string(),
                        None,
                        true,
                    );
                }
                let (focused, focus_err) =
                    unwrap_backend_bool(backend.window_action(&w, WindowAction::Focus).await);
                if !focused {
                    let obs = query_active_window(backend).await;
                    set_trace_observed(&mut trace, obs.as_ref());
                    let reason = focus_err.unwrap_or_else(|| match obs.as_ref() {
                        Some(aw) if !aw.same_identity(&w) => format!(
                            "failed to focus target window '{}' (window_id={}) before send_keys; active foreground window is '{}' (window_id={}) — a modal dialog may be blocking it. Pass window_id=\"{}\" (or inspect_window(window_id=\"{}\")) to interact with the active dialog directly.",
                            w.title, w.id, aw.title, aw.id, aw.id, aw.id
                        ),
                        _ => format!(
                            "failed to focus target window '{}' (window_id={}) before send_keys",
                            w.title, w.id
                        ),
                    });
                    return (
                        json!({
                            "ok": false,
                            "sent": 0,
                            "window_id": w.id,
                            "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                            "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                            "error": reason,
                        })
                        .to_string(),
                        None,
                        true,
                    );
                }
                mark_trace_focus_requested(&mut trace);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let has_modifier = chords.iter().any(|(_, m)| !m.is_empty());
            if let Some(raw_text) = text_arg {
                let mut live_ctrl = w.control.clone();
                if live_ctrl.is_none() && is_spreadsheet_doc_path(w.doc_path.as_deref()) {
                    live_ctrl = backend
                        .list_windows(true, true)
                        .await
                        .ok()
                        .and_then(|v| {
                            v.into_iter()
                                .find(|aw| aw.active && aw.same_identity(&w))
                                .and_then(|aw| aw.control)
                        });
                }
                if let Some(guard_msg) = check_spreadsheet_wrong_cell_write(
                    spoken,
                    raw_text,
                    has_modifier,
                    w.doc_path.as_deref(),
                    live_ctrl.as_deref(),
                ) {
                    return (
                        json!({
                            "ok": false,
                            "sent": 0,
                            "window_id": w.id,
                            "focused_control": live_ctrl,
                            "error": guard_msg,
                        })
                        .to_string(),
                        None,
                        true,
                    );
                }
            }
            let canvas_edit_shortcut = visual_only_window && is_canvas_edit_shortcut(&chords);
            let tab_nav_shortcut = is_tab_nav_shortcut(&chords);
            let is_save = chords.iter().any(|(k, m)| {
                k.eq_ignore_ascii_case("s") && m.iter().any(|x| x.eq_ignore_ascii_case("ctrl"))
            });
            let is_tab_close = chords.iter().any(|(k, m)| {
                (k.eq_ignore_ascii_case("w") || k.eq_ignore_ascii_case("f4"))
                    && m.iter().any(|x| x.eq_ignore_ascii_case("ctrl"))
            });
            let is_folder_launch = w.folder.is_some()
                && !has_modifier
                && chords.iter().any(|(k, _)| {
                    matches!(k.to_ascii_lowercase().as_str(), "enter" | "return")
                });
            let may_change_window = has_modifier
                || chords.iter().any(|(k, _)| {
                    matches!(
                        k.to_ascii_lowercase().as_str(),
                        "enter" | "return" | "escape" | "esc" | "f4" | "tab"
                    )
                });
            // On pure-visual/canvas windows, custom text boxes frequently ignore `Ctrl+A` / `Delete`
            // while still appending literal characters. Split-probe the leading clear prefix first
            // so we never pile up duplicated text (`ShipShip...`) when `Ctrl+A` had no effect.
            if visual_only_window {
                if let Some((clear_prefix, rest_chords)) =
                    split_visual_select_all_clear_prefix(&chords)
                {
                    let before_clear_gray =
                        capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await;
                    match confirm_foreground_and_gate(backend, &w, telemetry, &cancel).await {
                        ForegroundGateResult::Ready(_, _) => {}
                        ForegroundGateResult::Cancelled(obs) => {
                            set_trace_observed(&mut trace, obs.as_ref());
                            return (
                                json!({
                                    "ok": false,
                                    "sent": 0,
                                    "window_id": w.id,
                                    "cancelled": true,
                                    "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                                    "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                                    "error": "send_keys cancelled before clear prefix dispatch",
                                })
                                .to_string(),
                                None,
                                true,
                            );
                        }
                        ForegroundGateResult::LostFocus(obs, reason) => {
                            set_trace_observed(&mut trace, obs.as_ref());
                            return (
                                json!({
                                    "ok": false,
                                    "sent": 0,
                                    "window_id": w.id,
                                    "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                                    "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                                    "error": format!("{}; skipped send_keys", reason),
                                })
                                .to_string(),
                                None,
                                true,
                            );
                        }
                    }
                    let (clear_sent, clear_err) =
                        unwrap_backend_bool(backend.send_keys(&w, &clear_prefix).await);
                    if !clear_sent {
                        let mut receipt = json!({
                            "ok": false,
                            "sent": 0,
                            "window_id": w.id,
                            "has_modifier": has_modifier,
                            "canvas_edit_shortcut": true,
                            "visual_changed": false,
                            "before_title": w.title,
                            "active_title": w.title,
                            "title_changed": false,
                            "active_window_id": w.id,
                            "active_window_changed": false,
                        });
                        if let Some(err) = clear_err {
                            receipt["error"] = json!(err);
                        }
                        return (receipt.to_string(), None, true);
                    }
                    let clear_changed = if clear_sent {
                        if let Some((bw, bh, ref bgray)) = before_clear_gray {
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            if let Some((aw, ah, agray)) =
                                capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
                            {
                                if let Some(aligned) = resize_gray_if_needed(agray, aw, ah, bw, bh)
                                {
                                    super::reanchor::detect_drag_visual_change(
                                        bw, bh, bgray, &aligned,
                                    )
                                    .0
                                } else {
                                    true
                                }
                            } else {
                                true
                            }
                        } else {
                            true
                        }
                    } else {
                        false
                    };
                    let native_edit_focused = if clear_sent && !clear_changed {
                        let active_now = backend
                            .list_windows(true, true)
                            .await
                            .ok()
                            .and_then(|v| v.into_iter().find(|w| w.active && !w.min));
                        is_native_text_input_control(
                            active_now.as_ref().and_then(|aw| aw.control.as_deref()),
                        )
                    } else {
                        false
                    };
                    if clear_sent && !clear_changed && !native_edit_focused {
                        let hint = if rest_chords.is_empty() {
                            "Ctrl+A/Delete produced no visible change in this custom visual/canvas input. Custom canvas text editors often ignore Ctrl+A/Delete and only accept Backspace; erase existing text using repeated Backspace keys (e.g. chords=[{\"key\":\"backspace\",\"repeat\":12}]) and verify it is empty before typing."
                        } else {
                            "Ctrl+A/Delete produced no visible change in this custom visual/canvas input, so the trailing text was NOT typed (preventing duplicated text). Erase existing text using repeated Backspace keys (e.g. chords=[{\"key\":\"backspace\",\"repeat\":12}]) and verify the field is cleared before typing new text."
                        };
                        return (
                            json!({
                                "ok": rest_chords.is_empty(),
                                "sent": clear_prefix.len(),
                                "window_id": w.id,
                                "has_modifier": has_modifier,
                                "canvas_edit_shortcut": true,
                                "clear_ignored_by_canvas": true,
                                "visual_changed": false,
                                "before_title": w.title,
                                "active_title": w.title,
                                "title_changed": false,
                                "active_window_id": w.id,
                                "active_window_changed": false,
                                "hint": hint,
                            })
                            .to_string(),
                            None,
                            false,
                        );
                    }
                    // Clear succeeded visually; re-verify foreground + cancellation before sending
                    // trailing chords (capture/settle awaited above) and fall through to post-key settle.
                    let (rest_ok, rest_err) = if rest_chords.is_empty() {
                        (clear_sent, None)
                    } else if clear_sent {
                        match confirm_foreground_and_gate(backend, &w, telemetry, &cancel).await {
                            ForegroundGateResult::Ready(_, _) => {
                                unwrap_backend_bool(backend.send_keys(&w, &rest_chords).await)
                            }
                            ForegroundGateResult::Cancelled(obs) => {
                                set_trace_observed(&mut trace, obs.as_ref());
                                return (
                                    json!({
                                        "ok": false,
                                        "sent": clear_prefix.len(),
                                        "window_id": w.id,
                                        "cancelled": true,
                                        "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                                        "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                                        "error": "send_keys cancelled after clear prefix; skipped trailing chords",
                                    })
                                    .to_string(),
                                    None,
                                    true,
                                );
                            }
                            ForegroundGateResult::LostFocus(obs, reason) => {
                                set_trace_observed(&mut trace, obs.as_ref());
                                return (
                                    json!({
                                        "ok": false,
                                        "sent": clear_prefix.len(),
                                        "window_id": w.id,
                                        "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                                        "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                                        "error": format!("{}; skipped trailing send_keys chords", reason),
                                    })
                                    .to_string(),
                                    None,
                                    true,
                                );
                            }
                        }
                    } else {
                        (false, None)
                    };
                    tokio::time::sleep(Duration::from_millis(55)).await;
                    let after_win = backend
                        .list_windows(true, false)
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|x| x.active));
                    let after_title = after_win
                        .as_ref()
                        .map(|x| x.title.clone())
                        .unwrap_or_else(|| w.title.clone());
                    let after_wid = after_win
                        .as_ref()
                        .map(|x| x.id.clone())
                        .unwrap_or_else(|| w.id.clone());
                    set_trace_observed(&mut trace, after_win.as_ref());
                    let active_window_changed = after_win
                        .as_ref()
                        .map(|aw| !aw.same_identity(&w))
                        .unwrap_or(!after_wid.is_empty() && after_wid != w.id);
                    let title_changed = !active_window_changed && after_title != w.title;
                    let mut receipt = json!({
                        "ok": rest_ok,
                        "sent": if rest_ok { chords.len() } else { clear_prefix.len() },
                        "window_id": w.id,
                        "has_modifier": has_modifier,
                        "canvas_edit_shortcut": true,
                        "visual_changed": clear_changed,
                        "before_title": w.title,
                        "active_title": after_title,
                        "title_changed": title_changed,
                        "active_window_id": after_wid,
                        "active_window_changed": active_window_changed,
                    });
                    if let Some(err) = rest_err {
                        receipt["error"] = json!(err);
                    }
                    return (receipt.to_string(), None, !rest_ok);
                }
            }
            match confirm_foreground_and_gate(backend, &w, telemetry, &cancel).await {
                ForegroundGateResult::Ready(_, _) => {}
                ForegroundGateResult::Cancelled(obs) => {
                    set_trace_observed(&mut trace, obs.as_ref());
                    return (
                        json!({
                            "ok": false,
                            "sent": 0,
                            "window_id": w.id,
                            "cancelled": true,
                            "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                            "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                            "error": "send_keys cancelled before key dispatch",
                        })
                        .to_string(),
                        None,
                        true,
                    );
                }
                ForegroundGateResult::LostFocus(obs, reason) => {
                    set_trace_observed(&mut trace, obs.as_ref());
                    return (
                        json!({
                            "ok": false,
                            "sent": 0,
                            "window_id": w.id,
                            "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                            "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                            "error": format!("{}; skipped send_keys", reason),
                        })
                        .to_string(),
                        None,
                        true,
                    );
                }
            }
            let save_target_path = if is_save {
                resolve_save_target_path(&w, open_doc_paths)
            } else {
                None
            };
            let save_stamp_before = save_target_path
                .as_deref()
                .and_then(stat_file_stamp);
            let is_clipboard_stage_only = !chords.is_empty()
                && chords.iter().all(|(k, m)| {
                    is_ctrl_mod(m)
                        && (k.eq_ignore_ascii_case("c")
                            || (!visual_only_window && k.eq_ignore_ascii_case("x")))
                });
            let measure_mod_visual =
                has_modifier && !is_save && !is_tab_close && !is_clipboard_stage_only;
            let before_mod_gray = if measure_mod_visual {
                capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
            } else {
                None
            };
            let (ok, backend_err) = unwrap_backend_bool(backend.send_keys(&w, &chords).await);
            let mut after_title = w.title.clone();
            let mut after_wid = w.id.clone();
            let mut after_win: Option<WindowInfo> = None;
            let mut saved_file_verified = false;
            let mut saved_file_bytes: Option<u64> = None;
            if ok {
                if is_save {
                    for wait_ms in [150u64, 200, 250, 300] {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                        if let Some(aw) = backend
                            .list_windows(true, false)
                            .await
                            .ok()
                            .and_then(|v| v.into_iter().find(|x| x.active))
                        {
                            after_title = aw.title.clone();
                            after_wid = aw.id.clone();
                            after_win = Some(aw);
                        }
                        if let Some(ref sp) = save_target_path {
                            if let Some((after_m, after_len)) = stat_file_stamp(sp) {
                                let advanced = match save_stamp_before {
                                    Some((before_m, _)) => after_m > before_m,
                                    None => true,
                                };
                                if advanced {
                                    saved_file_verified = true;
                                    saved_file_bytes = Some(after_len);
                                }
                            }
                        }
                        let switched = after_win
                            .as_ref()
                            .is_some_and(|aw| !aw.same_identity(&w));
                        if switched || after_title != w.title || saved_file_verified {
                            break;
                        }
                    }
                } else if is_folder_launch {
                    // Pressing Enter on a selected file in a file-manager window may launch an
                    // external editor or an OS file-association chooser (~450-650ms). Poll slightly
                    // longer and return as soon as the new window or chooser takes focus.
                    for wait_ms in [90u64, 140, 200, 260] {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                        if let Some(aw) = backend
                            .list_windows(true, false)
                            .await
                            .ok()
                            .and_then(|v| v.into_iter().find(|x| x.active))
                        {
                            after_title = aw.title.clone();
                            after_wid = aw.id.clone();
                            after_win = Some(aw);
                        }
                        let switched = after_win
                            .as_ref()
                            .is_some_and(|aw| !aw.same_identity(&w));
                        if switched || after_title != w.title {
                            break;
                        }
                    }
                } else if !may_change_window {
                    // Non-modifier directional/character keystrokes do not switch windows or titles;
                    // settle briefly (55ms ≈ 3 frames at 60Hz) instead of burning 240ms polling titles.
                    tokio::time::sleep(Duration::from_millis(55)).await;
                    if let Some(aw) = backend
                        .list_windows(true, false)
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|x| x.active))
                    {
                        after_title = aw.title.clone();
                        after_wid = aw.id.clone();
                        after_win = Some(aw);
                    }
                } else {
                    for wait_ms in [55u64, 80, 105] {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                        if let Some(aw) = backend
                            .list_windows(true, false)
                            .await
                            .ok()
                            .and_then(|v| v.into_iter().find(|x| x.active))
                        {
                            after_title = aw.title.clone();
                            after_wid = aw.id.clone();
                            after_win = Some(aw);
                        }
                        let switched = after_win
                            .as_ref()
                            .is_some_and(|aw| !aw.same_identity(&w));
                        if (switched || after_title != w.title)
                            && !is_transient_nav_title(&after_title)
                        {
                            break;
                        }
                    }
                    if is_tab_close {
                        // Browser tab-strip close animation lags window-title updates by ~150ms;
                        // wait briefly and re-read active title/window once so the receipt reports
                        // the actual post-close active tab instead of the stale pre-close title.
                        tokio::time::sleep(Duration::from_millis(160)).await;
                        if let Some(aw) = backend
                            .list_windows(true, false)
                            .await
                            .ok()
                            .and_then(|v| v.into_iter().find(|x| x.active))
                        {
                            after_title = aw.title.clone();
                            after_wid = aw.id.clone();
                            after_win = Some(aw);
                        }
                    }
                }
            }
            set_trace_observed(&mut trace, after_win.as_ref());
            let mut active_window_changed = after_win
                .as_ref()
                .map(|aw| !aw.same_identity(&w))
                .unwrap_or(!after_wid.is_empty() && after_wid != w.id);
            let mut title_changed = !active_window_changed && after_title != w.title;
            let mut shortcut_visual_changed: Option<bool> = None;
            if ok && measure_mod_visual {
                if title_changed || active_window_changed {
                    shortcut_visual_changed = Some(true);
                } else if let Some((bw, bh, ref bgray)) = before_mod_gray {
                    if let Some((aw, ah, agray)) =
                        capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
                    {
                        if let Some(aligned) = resize_gray_if_needed(agray, aw, ah, bw, bh) {
                            let (block_changed, _) =
                                super::reanchor::detect_drag_visual_change(bw, bh, bgray, &aligned);
                            shortcut_visual_changed = Some(block_changed);
                        }
                    }
                }
            }
            // Some desktop suites (e.g. Find/Replace `Ctrl+H` or Go To `Ctrl+G` modal dialogs)
            // take ~300-450ms to spawn and activate a separate child modal HWND owned by the same
            // PID. Even when `shortcut_visual_changed == Some(true)` (the popup drew pixels over
            // the parent window), the initial title poll may have finished before Windows switched
            // foreground to the modal HWND; check for an active/same-PID child dialog whenever a
            // modifier shortcut did not already report `active_window_changed`.
            let mut modal_dialog_controls: Option<Vec<String>> = None;
            if ok
                && measure_mod_visual
                && !title_changed
                && !active_window_changed
                && w.pid != 0
            {
                if shortcut_visual_changed == Some(false) {
                    tokio::time::sleep(Duration::from_millis(180)).await;
                }
                if let Ok(all_wins) = backend.list_windows(false, false).await {
                    let parent_still_active =
                        all_wins.iter().any(|x| x.same_identity(&w) && x.active);
                    let child_modal = all_wins
                        .iter()
                        .find(|cand| {
                            !cand.min
                                && !cand.is_self_window()
                                && !cand.same_identity(&w)
                                && cand.active
                        })
                        .or_else(|| {
                            if shortcut_visual_changed == Some(false) && !parent_still_active {
                                all_wins.iter().find(|cand| {
                                    !cand.min
                                        && !cand.is_self_window()
                                        && !cand.same_identity(&w)
                                        && cand.pid == w.pid
                                })
                            } else {
                                None
                            }
                        })
                        .cloned();
                    if let Some(mw) = child_modal {
                        if mw.active || (shortcut_visual_changed == Some(false) && mw.pid == w.pid)
                        {
                            after_title = mw.title.clone();
                            after_wid = mw.id.clone();
                            after_win = Some(mw.clone());
                            set_trace_observed(&mut trace, after_win.as_ref());
                            active_window_changed = true;
                            title_changed = false;
                            shortcut_visual_changed = Some(true);
                            if let Ok(snap) = backend.read_uia(&mw, 120, 16, false).await {
                                let ctrls: Vec<String> = snap
                                    .elements
                                    .iter()
                                    .take(24)
                                    .map(|e| format!("[{}] {} \"{}\"", e.key, e.kind, e.name))
                                    .collect();
                                if !ctrls.is_empty() {
                                    modal_dialog_controls = Some(ctrls);
                                }
                            }
                        }
                    }
                }
            }
            let mut receipt = json!({
                "ok": ok,
                "sent": if ok { chords.len() } else { 0 },
                "window_id": w.id,
                "has_modifier": has_modifier,
                "before_title": w.title,
                "active_title": after_title,
                "title_changed": title_changed,
                "active_window_id": after_wid,
                "active_window_changed": active_window_changed,
            });
            if saved_file_verified {
                receipt["saved_file_verified"] = json!(true);
                if let Some(ref sp) = save_target_path {
                    receipt["saved_path"] = json!(sp.display().to_string());
                }
                if let Some(bytes) = saved_file_bytes {
                    receipt["saved_bytes"] = json!(bytes);
                }
            } else if ok && is_save && save_target_path.is_some() && !active_window_changed {
                receipt["saved_file_verified"] = json!(false);
                if let Some(ref sp) = save_target_path {
                    receipt["saved_path"] = json!(sp.display().to_string());
                }
                receipt["save_warning"] = json!(
                    "Ctrl+S did NOT update the file on disk within 900ms. An active inline cell/text editor or open find/replace pane may have intercepted Ctrl+S (or pending edits were not committed yet). Press Enter (to commit a spreadsheet cell) or Escape (to close an inline pane), then send Ctrl+S again and verify via read_file before concluding."
                );
            }
            if let Some(ctrls) = modal_dialog_controls {
                receipt["dialog_controls"] = json!(ctrls);
            }
            if let Some(vc) = shortcut_visual_changed {
                receipt["visual_changed"] = json!(vc);
                if !vc {
                    receipt["hint"] = json!(build_noop_shortcut_hint());
                }
            }
            let bare_enter_only = !has_modifier
                && chords.len() == 1
                && matches!(
                    chords[0].0.to_ascii_lowercase().as_str(),
                    "enter" | "return"
                );
            if receipt.get("hint").is_none()
                && ok
                && bare_enter_only
                && !title_changed
                && !active_window_changed
                && after_win
                    .as_ref()
                    .and_then(|aw| aw.control.as_deref())
                    .or(w.control.as_deref())
                    .is_some_and(|fc| {
                        let low = fc.to_ascii_lowercase();
                        low.contains("search")
                            || low.contains("搜索")
                            || low.contains("combobox")
                    })
            {
                receipt["hint"] = json!(
                    "Pressing Enter did not change the page/window title (an autocomplete dropdown may have absorbed Enter). Click the visible Search/Submit button directly via `act_control` or `click_point` instead of repeating Enter."
                );
            }
            if receipt.get("hint").is_none() {
                if let Some(dlg_hint) = build_file_dialog_path_error_hint(
                    &w.title,
                    text_arg,
                    active_window_changed,
                    &after_title,
                ) {
                    receipt["hint"] = json!(dlg_hint);
                } else if bare_enter_only
                    && !title_changed
                    && !active_window_changed
                    && shortcut_visual_changed != Some(true)
                    && looks_like_file_dialog_title(&w.title)
                {
                    receipt["hint"] = json!(
                        "Pressing Enter in this file dialog left the dialog open without closing it. If you typed a full path with '/' into a bare Name field, press Ctrl+L first to open the Location bar (or click the visible Save/Open button directly)."
                    );
                }
            }
            if receipt.get("hint").is_none() {
                let has_commit_key = chords.iter().any(|(k, m)| {
                    m.is_empty()
                        && matches!(
                            k.to_ascii_lowercase().as_str(),
                            "enter" | "return" | "tab" | "escape" | "esc"
                        )
                });
                let focused_hint = after_win
                    .as_ref()
                    .and_then(|aw| aw.control.as_deref())
                    .or(w.control.as_deref())
                    .or_else(|| receipt.get("focused_control").and_then(|v| v.as_str()));
                let effective_doc_hint = w.doc_path.as_deref().or_else(|| {
                    title_mentions_spreadsheet_file(&w.title).then_some("sheet.xlsx")
                });
                if let Some(grid_hint) = build_uncommitted_grid_input_hint(
                    text_arg,
                    has_modifier,
                    has_commit_key,
                    effective_doc_hint,
                    focused_hint,
                ) {
                    receipt["hint"] = json!(grid_hint);
                }
            }
            if canvas_edit_shortcut {
                receipt["canvas_edit_shortcut"] = json!(true);
            }
            if tab_nav_shortcut {
                receipt["tab_nav_shortcut"] = json!(true);
            }
            if let Some(fc) = after_win.as_ref().and_then(|aw| aw.control.as_ref()) {
                receipt["focused_control"] = json!(fc);
            }
            if let Some(err) = backend_err {
                receipt["error"] = json!(err);
            }
            (receipt.to_string(), None, !ok)
        }
        "paste_text" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let Some(text) = args
                .get("text")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return (
                    "error: paste_text requires a non-empty `text` argument (e.g. paste_text(text=\"https://...\", submit=true))".into(),
                    None,
                    true,
                );
            };
            let submit = args
                .get("submit")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            if let Some(err) = check_pinned_target(&trace, &w) {
                return (err, None, true);
            }
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            if contains_multiline_formulas(text) && !is_plain_text_doc_path(w.doc_path.as_deref()) {
                return (multiline_formula_rejection_receipt(&w.id), None, true);
            }
            set_trace_target(&mut trace, &w);
            let mut paste_live_ctrl = w.control.clone();
            if paste_live_ctrl.is_none() && is_spreadsheet_doc_path(w.doc_path.as_deref()) {
                paste_live_ctrl = backend
                    .list_windows(true, true)
                    .await
                    .ok()
                    .and_then(|v| {
                        v.into_iter()
                            .find(|aw| aw.active && aw.same_identity(&w))
                            .and_then(|aw| aw.control)
                    });
            }
            if let Some(guard_msg) = check_spreadsheet_wrong_cell_write(
                spoken,
                text,
                false,
                w.doc_path.as_deref(),
                paste_live_ctrl.as_deref(),
            ) {
                return (
                    json!({
                        "ok": false,
                        "window_id": w.id,
                        "focused_control": paste_live_ctrl,
                        "input_dispatched": false,
                        "error": guard_msg,
                    })
                    .to_string(),
                    None,
                    true,
                );
            }
            let use_literal_keys =
                should_route_paste_via_literal_keys(visual_only_window, &w.title, text);
            let input_method = if use_literal_keys {
                "literal_keys"
            } else {
                "clipboard"
            };
            let mut baseline_title = w.title.clone();
            let make_pre_input_err =
                |trace_slot: &mut Option<&mut ToolWindowTrace>,
                 baseline: &str,
                 obs: Option<WindowInfo>,
                 cancelled: bool,
                 err_msg: String| {
                    set_trace_observed(trace_slot, obs.as_ref());
                    let mut receipt = json!({
                        "ok": false,
                        "window_id": w.id,
                        "input_method": input_method,
                        "input_dispatched": false,
                        "submit_dispatched": false,
                        "before_title": baseline,
                        "active_title": obs.as_ref().map(|aw| aw.title.clone()),
                        "title_changed": false,
                        "active_window_id": obs.as_ref().map(|aw| aw.id.clone()),
                        "active_window_changed": false,
                        "visual_changed": Value::Null,
                        "effect_verified": false,
                        "fallback_typed": false,
                        "error": err_msg,
                    });
                    if cancelled {
                        receipt["cancelled"] = json!(true);
                    }
                    (receipt.to_string(), None, true)
                };
            if !w.active {
                // Respect cancellation / soft-hold BEFORE changing OS window focus.
                if cancel.is_cancelled() || !telemetry.gate_action(&cancel).await {
                    let obs = query_active_window(backend).await;
                    return make_pre_input_err(
                        &mut trace,
                        &baseline_title,
                        obs,
                        true,
                        "paste_text cancelled before window focus".into(),
                    );
                }
                let (focused, focus_err) =
                    unwrap_backend_bool(backend.window_action(&w, WindowAction::Focus).await);
                if !focused {
                    let obs = query_active_window(backend).await;
                    let reason = focus_err.unwrap_or_else(|| match obs.as_ref() {
                        Some(aw) if !aw.same_identity(&w) => format!(
                            "failed to focus target window '{}' (window_id={}) before paste_text; active foreground window is '{}' (window_id={}) — a modal dialog may be blocking it. Pass window_id=\"{}\" (or inspect_window(window_id=\"{}\")) to interact with the active dialog directly.",
                            w.title, w.id, aw.title, aw.id, aw.id, aw.id
                        ),
                        _ => format!(
                            "failed to focus target window '{}' (window_id={}) before paste_text",
                            w.title, w.id
                        ),
                    });
                    return make_pre_input_err(&mut trace, &baseline_title, obs, false, reason);
                }
                mark_trace_focus_requested(&mut trace);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // Start visual-watch FIRST, then verify action gate + live foreground window identity
            // right before input dispatch. That guarantees zero awaits between foreground identity
            // confirmation (`same_identity`) and input dispatch (catching switches or recycled IDs
            // during watch setup even without a soft-hold), while re-looping for a fresh watch
            // token whenever a soft-hold ran while creating or confirming the watch.
            let type_watch_tok = loop {
                if cancel.is_cancelled() || !telemetry.gate_action(&cancel).await {
                    let obs = query_active_window(backend).await;
                    return make_pre_input_err(
                        &mut trace,
                        &baseline_title,
                        obs,
                        true,
                        "paste_text cancelled before input dispatch".into(),
                    );
                }
                let watch_epoch = telemetry.soft_hold_epoch();
                let tok = if event_settle_enabled() {
                    backend.begin_visual_watch(Some(&w)).await
                } else {
                    None
                };
                match confirm_foreground_and_gate(backend, &w, telemetry, &cancel).await {
                    ForegroundGateResult::Ready(aw, ep) => {
                        if !aw.title.is_empty() {
                            baseline_title = aw.title;
                        }
                        if tok.is_some() && ep != watch_epoch {
                            continue;
                        }
                        break tok;
                    }
                    ForegroundGateResult::Cancelled(obs) => {
                        return make_pre_input_err(
                            &mut trace,
                            &baseline_title,
                            obs,
                            true,
                            "paste_text cancelled before input dispatch".into(),
                        );
                    }
                    ForegroundGateResult::LostFocus(obs, reason) => {
                        return make_pre_input_err(
                            &mut trace,
                            &baseline_title,
                            obs,
                            false,
                            format!("{}; skipped paste_text", reason),
                        );
                    }
                }
            };
            // When navigating from a bare `about:blank` browser window, Chromium leaves focus
            // on the empty document body instead of the address bar. Auto-focus the address bar
            // (`Ctrl+L`) right before pasting a URL so step-1 navigation lands cleanly.
            let mut auto_focused_address_bar = false;
            if submit
                && is_about_blank_title(&baseline_title)
                && looks_like_nav_url(text)
                && !is_native_text_input_control(w.control.as_deref())
                && backend
                    .send_keys(&w, &[("l".into(), vec!["ctrl".into()])])
                    .await
                    .unwrap_or(false)
            {
                auto_focused_address_bar = true;
                tokio::time::sleep(Duration::from_millis(65)).await;
            }
            // Trust live keyboard focus inside the target window — never click arbitrary
            // UIA Document/Edit controls (which can steal focus from address bars or multi-field forms).
            // Pure visual/canvas windows route short single-line text via single-shot `\0lit:`;
            // standard windows (and multiline/tab text) dispatch clipboard paste once without
            // weak-MAD character retries.
            let (input_dispatched, mut backend_err, fallback_typed) = if use_literal_keys {
                let lit = vec![(format!("\0lit:{}", text), vec![])];
                let (dispatched, err) = unwrap_backend_bool(backend.send_keys(&w, &lit).await);
                (dispatched, err, dispatched)
            } else {
                let (dispatched, err) = unwrap_backend_bool(backend.paste_text(&w, text).await);
                (dispatched, err, false)
            };
            let mut ok = input_dispatched;
            let mut submit_dispatched = false;
            let mut visual_changed: Option<bool> = None;
            let mut observed_active: Option<WindowInfo>;
            let mut cancelled_before_submit = false;

            if input_dispatched && submit {
                if let Some(tok) = type_watch_tok {
                    if let Some(out) = backend
                        .wait_for_visual_settle(Some(&w), tok, EVENT_SETTLE_QUIET_MS, 120, 50)
                        .await
                    {
                        visual_changed = Some(out.observed_change());
                    } else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                } else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                // Confirm action gate + active foreground window right before sending Enter
                // (restarting if soft-hold activates during foreground verification).
                match confirm_foreground_and_gate(backend, &w, telemetry, &cancel).await {
                    ForegroundGateResult::Ready(aw, _) => {
                        let enter_watch_tok = if event_settle_enabled() {
                            backend.begin_visual_watch(Some(&w)).await
                        } else {
                            None
                        };
                        let (enter_ok, enter_err) = unwrap_backend_bool(
                            backend.send_keys(&w, &[("enter".into(), vec![])]).await,
                        );
                        submit_dispatched = enter_ok;
                        if !enter_ok {
                            ok = false;
                            if backend_err.is_none() {
                                backend_err = enter_err;
                            }
                            // Unconditionally re-query foreground so unavailable queries
                            // report null rather than a stale pre-Enter observation.
                            observed_active = query_active_window(backend).await;
                        } else {
                            if let Some(etok) = enter_watch_tok {
                                if let Some(out) = backend
                                    .wait_for_visual_settle(
                                        Some(&w),
                                        etok,
                                        EVENT_SETTLE_QUIET_MS,
                                        120,
                                        70,
                                    )
                                    .await
                                {
                                    let post_changed = out.observed_change();
                                    visual_changed =
                                        Some(visual_changed == Some(true) || post_changed);
                                } else if visual_changed == Some(false) {
                                    visual_changed = None;
                                }
                            } else if visual_changed == Some(false) {
                                visual_changed = None;
                            }
                            observed_active = Some(aw);
                            let nav_url_submit = looks_like_nav_url(text);
                            let poll_waits: &[u64] = if nav_url_submit {
                                &[120, 200, 300, 400, 500]
                            } else {
                                &[70, 110, 160, 220]
                            };
                            for (idx, wait_ms) in poll_waits.iter().enumerate() {
                                if idx > 0 || enter_watch_tok.is_none() {
                                    tokio::time::sleep(Duration::from_millis(*wait_ms)).await;
                                }
                                observed_active = query_active_window(backend).await;
                                if let Some(ref cur) = observed_active {
                                    let switched = !cur.same_identity(&w);
                                    let titled = !switched
                                        && !cur.title.is_empty()
                                        && cur.title != baseline_title;
                                    if (switched || titled) && !is_transient_nav_title(&cur.title)
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    ForegroundGateResult::Cancelled(obs) => {
                        cancelled_before_submit = true;
                        observed_active = obs;
                        ok = false;
                        backend_err = Some(
                            "paste_text cancelled after input dispatch; skipped submit Enter"
                                .to_string(),
                        );
                    }
                    ForegroundGateResult::LostFocus(obs, reason) => {
                        observed_active = obs;
                        ok = false;
                        backend_err = Some(format!(
                            "{} during paste_text; skipped submit Enter",
                            reason
                        ));
                    }
                }
            } else if input_dispatched {
                if let Some(tok) = type_watch_tok {
                    if let Some(out) = backend
                        .wait_for_visual_settle(Some(&w), tok, EVENT_SETTLE_QUIET_MS, 120, 60)
                        .await
                    {
                        visual_changed = Some(out.observed_change());
                    } else {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                } else {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                }
                observed_active = query_active_window(backend).await;
            } else {
                observed_active = query_active_window(backend).await;
            }

            set_trace_observed(&mut trace, observed_active.as_ref());
            let active_wid = observed_active.as_ref().map(|aw| aw.id.clone());
            let active_title = observed_active.as_ref().map(|aw| aw.title.clone());
            let active_same_target = observed_active
                .as_ref()
                .is_some_and(|aw| aw.same_identity(&w));
            let active_window_changed =
                input_dispatched && observed_active.is_some() && !active_same_target;
            let title_changed = input_dispatched
                && active_same_target
                && observed_active
                    .as_ref()
                    .is_some_and(|aw| !aw.title.is_empty() && aw.title != baseline_title);
            let effect_verified =
                ok && (title_changed || active_window_changed || visual_changed == Some(true));
            let mut receipt = json!({
                "ok": ok,
                "window_id": w.id,
                "input_method": input_method,
                "input_dispatched": input_dispatched,
                "submit_dispatched": submit_dispatched,
                "before_title": baseline_title,
                "active_title": active_title,
                "title_changed": title_changed,
                "active_window_id": active_wid,
                "active_window_changed": active_window_changed,
                "visual_changed": visual_changed,
                "effect_verified": effect_verified,
                "fallback_typed": fallback_typed,
            });
            if cancelled_before_submit {
                receipt["cancelled"] = json!(true);
            }
            if auto_focused_address_bar {
                receipt["auto_focused_address_bar"] = json!(true);
            }
            if submit_dispatched && !title_changed && !active_window_changed {
                let is_nav_url = looks_like_nav_url(text);
                let effective_title = active_title.as_deref().unwrap_or(&baseline_title);
                let hint_msg = if let Some(dlg_hint) =
                    build_save_dialog_path_noop_hint(effective_title, text, active_window_changed)
                {
                    dlg_hint
                } else if is_nav_url {
                    "Enter was already dispatched by paste_text(submit=true), though the window title has not changed yet. Live webpages can take 1-2 seconds to load — inspect the window or take a screenshot before pressing Enter again or re-typing the URL.".to_string()
                } else {
                    build_search_submit_noop_hint(
                        effective_title,
                        text,
                        title_changed,
                        active_window_changed,
                        visual_changed,
                        is_nav_url,
                    )
                    .unwrap_or(
                        "Enter was already dispatched by paste_text(submit=true), though the window title has not changed yet. Check page or window state before pressing Enter again.",
                    )
                    .to_string()
                };
                receipt["hint"] = json!(hint_msg);
            } else if input_dispatched && !submit_dispatched && !active_window_changed {
                let effective_title = active_title.as_deref().unwrap_or(&baseline_title);
                if let Some(dlg_hint) =
                    build_save_dialog_path_noop_hint(effective_title, text, active_window_changed)
                {
                    receipt["hint"] = json!(dlg_hint);
                } else {
                    let focused_hint = observed_active
                        .as_ref()
                        .and_then(|aw| aw.control.as_deref())
                        .or(w.control.as_deref())
                        .or(paste_live_ctrl.as_deref());
                    let effective_doc_hint = w.doc_path.as_deref().or_else(|| {
                        title_mentions_spreadsheet_file(effective_title).then_some("sheet.xlsx")
                    });
                    if let Some(grid_hint) = build_uncommitted_grid_input_hint(
                        Some(text),
                        false,
                        false,
                        effective_doc_hint,
                        focused_hint,
                    ) {
                        receipt["hint"] = json!(grid_hint);
                    }
                }
            }
            if let Some(fc) = observed_active.as_ref().and_then(|aw| aw.control.as_ref()) {
                receipt["focused_control"] = json!(fc);
            }
            if let Some(err) = backend_err {
                receipt["error"] = json!(err);
            }
            (receipt.to_string(), None, !ok)
        }
        "recall_screen" => {
            let Some(sm) = screen_memory else {
                return (
                    json!({"ok": false, "error": "screen memory is disabled (DIVE_SCREEN_MEMORY=0)"})
                        .to_string(),
                    None,
                    true,
                );
            };
            if !sm.is_enabled() {
                return (
                    json!({"ok": false, "error": "screen memory is disabled (DIVE_SCREEN_MEMORY=0)"})
                        .to_string(),
                    None,
                    true,
                );
            }
            let minutes_ago = args
                .get("minutes_ago")
                .and_then(|v| v.as_u64())
                .unwrap_or(10)
                .clamp(1, 120);
            let query = args.get("query").and_then(|v| v.as_str());
            let seq = args.get("seq").and_then(|v| v.as_u64());
            let res = sm.recall(minutes_ago, query, seq);
            let timeline_json: Vec<Value> = res
                .timeline
                .iter()
                .map(|e| {
                    json!({
                        "seq": e.seq,
                        "age_s": e.age_s,
                        "window_id": e.window_id,
                        "title": e.window_title,
                        "app": e.app_exe,
                        "doc_path": e.doc_path,
                        "action": e.action_note,
                    })
                })
                .collect();
            let selected_json = res.selected.as_ref().map(|s| {
                json!({
                    "seq": s.seq,
                    "age_s": s.age_s,
                    "title": s.window_title,
                    "app": s.app_exe,
                    "doc_path": s.doc_path,
                    "action": s.action_note,
                })
            });
            let receipt = json!({
                "ok": true,
                "total_stored": res.total_stored,
                "matched_count": res.matched_count,
                "selected": selected_json,
                "attached_image": res.image_data_url.is_some(),
                "timeline": timeline_json,
            });
            (receipt.to_string(), res.image_data_url, false)
        }
        "highlight_screen" => {
            if args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false) {
                backend.clear_halo();
                return (json!({"ok": true, "cleared": true}).to_string(), None, false);
            }
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            let Some(bounds_str) = w.bounds.as_deref() else {
                return ("error: target window has no screen bounds".into(), None, true);
            };
            let parts: Vec<i32> = bounds_str
                .split(',')
                .filter_map(|p| p.trim().parse::<i32>().ok())
                .collect();
            if parts.len() != 4 || parts[2] <= parts[0] || parts[3] <= parts[1] {
                return ("error: invalid target window bounds".into(), None, true);
            }
            let (wl, wt, wr, wb) = (parts[0], parts[1], parts[2], parts[3]);
            let ww = (wr - wl) as f64;
            let wh = (wb - wt) as f64;
            let (nx, ny, nw, nh) = if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                args.get("x1").and_then(|v| v.as_i64()),
                args.get("y1").and_then(|v| v.as_i64()),
                args.get("x2").and_then(|v| v.as_i64()),
                args.get("y2").and_then(|v| v.as_i64()),
            ) {
                let lx = x1.min(x2).clamp(0, 1000);
                let rx = x1.max(x2).clamp(0, 1000);
                let ty = y1.min(y2).clamp(0, 1000);
                let by = y1.max(y2).clamp(0, 1000);
                (
                    (lx + rx) / 2,
                    (ty + by) / 2,
                    Some(((rx - lx) as f64 / 1000.0 * ww).round() as i32),
                    Some(((by - ty) as f64 / 1000.0 * wh).round() as i32),
                )
            } else if let (Some(x), Some(y)) = (
                args.get("x").and_then(|v| v.as_i64()),
                args.get("y").and_then(|v| v.as_i64()),
            ) {
                (x.clamp(0, 1000), y.clamp(0, 1000), Some(72), Some(46))
            } else {
                return (
                    "error: provide either (x, y) or (x1, y1, x2, y2) in 0..1000 coords".into(),
                    None,
                    true,
                );
            };
            let sx = wl + ((nx as f64 / 1000.0) * ww).round() as i32;
            let sy = wt + ((ny as f64 / 1000.0) * wh).round() as i32;
            let label = args
                .get("label")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("标记位置")
                .chars()
                .take(24)
                .collect::<String>();
            backend.emit_halo(&HaloTarget {
                x: sx,
                y: sy,
                width: nw,
                height: nh,
                label: label.clone(),
                style: HaloStyle::Annotate,
            });
            (
                json!({
                    "ok": true,
                    "window_id": w.id,
                    "screen_center": [sx, sy],
                    "size_px": [nw.unwrap_or(72), nh.unwrap_or(46)],
                    "label": label,
                    "zero_click": true,
                })
                .to_string(),
                None,
                false,
            )
        }
        "listen_system_audio" => {
            let Some(sa) = system_audio else {
                return (
                    json!({
                        "ok": false,
                        "error": "system audio loopback is not enabled; start with --system-audio or DIVE_SYSTEM_AUDIO=1"
                    })
                    .to_string(),
                    None,
                    true,
                );
            };
            let duration_ms = args
                .get("duration_ms")
                .and_then(|v| v.as_u64())
                .map(|ms| if ms == 0 { 0 } else { ms.clamp(300, 10_000) })
                .unwrap_or(0);
            let recall_secs = args
                .get("recall_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(20)
                .clamp(1, 30);
            telemetry.observe(if duration_ms > 0 {
                format!("正在监听系统音频 ({:.1}s)…", duration_ms as f64 / 1000.0)
            } else {
                "正在回查最近系统音频转写…".into()
            });
            match sa.listen(duration_ms, recall_secs, false, cancel).await {
                Ok(res) => {
                    let max_seq = res.segments.iter().map(|s| s.seq).max().unwrap_or(0);
                    let transcripts: Vec<Value> = res
                        .segments
                        .iter()
                        .map(|s| {
                            json!({
                                "seq": s.seq,
                                "age_s": ((s.age_ms as f64) / 100.0).round() / 10.0,
                                "duration_ms": s.duration_ms,
                                "text": s.text,
                            })
                        })
                        .collect();
                    let receipt = json!({
                        "ok": true,
                        "active": res.active,
                        "backend": res.backend,
                        "is_playing": res.is_playing,
                        "listened_ms": res.listened_ms,
                        "peak_rms": ((res.peak_rms as f64) * 1000.0).round() / 1000.0,
                        "max_seq": max_seq,
                        "transcript_count": transcripts.len(),
                        "transcripts": transcripts,
                    });
                    (receipt.to_string(), None, false)
                }
                Err(e) => (
                    json!({"ok": false, "error": format!("listen_system_audio failed: {}", e)})
                        .to_string(),
                    None,
                    true,
                ),
            }
        }
        "request_human_help" => {
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("需要人工协助");
            let instruction = args
                .get("instruction")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("请完成当前界面所需的人工步骤后点击继续。");
            let timeout_secs = args
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(90)
                .clamp(15, 180);
            if !cfg.confirm_destructive {
                return (
                    json!({
                        "ok": false,
                        "resumed": false,
                        "handoff_unavailable": true,
                        "reason": reason,
                        "instruction": instruction,
                        "hint": "Interactive human handoff is unavailable in unattended mode (DIVE_CONFIRM_GATE=0). Stop retrying the blocked page or action and clearly tell the user what manual step is needed."
                    })
                    .to_string(),
                    None,
                    false,
                );
            }
            telemetry.observe(format!("等待人工协助 · {}", reason));
            let dec = backend
                .request_confirmation(&ConfirmRequest {
                    action_label: format!("请协助处理：{}", reason),
                    detail: instruction.to_string(),
                    timeout_secs,
                    target: None,
                })
                .await;
            if dec == ConfirmDecision::Confirmed {
                tokio::time::sleep(Duration::from_millis(120)).await;
                let active_after = query_active_window(backend).await;
                set_trace_observed(&mut trace, active_after.as_ref());
                return (
                    json!({
                        "ok": true,
                        "resumed": true,
                        "reason": reason,
                        "active_window_id": active_after.as_ref().map(|w| w.id.clone()),
                        "active_title": active_after.as_ref().map(|w| w.title.clone()),
                        "hint": "User completed the manual step and resumed execution. Inspect the updated window (inspect_window or screenshot) and continue the remaining task."
                    })
                    .to_string(),
                    None,
                    false,
                );
            }
            if dec == ConfirmDecision::Stopped {
                cancel.cancel();
            }
            let dec_str = match dec {
                ConfirmDecision::Cancelled => "cancelled",
                ConfirmDecision::Stopped => "stopped",
                ConfirmDecision::TimedOut => "timed_out",
                ConfirmDecision::Confirmed => "confirmed",
            };
            (
                json!({
                    "ok": false,
                    "resumed": false,
                    "decision": dec_str,
                    "reason": reason,
                    "hint": "User declined or timed out on manual handoff. Stop retrying and report current verified progress clearly."
                })
                .to_string(),
                None,
                false,
            )
        }
        "scroll" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let dir = args
                .get("direction")
                .and_then(|v| v.as_str())
                .unwrap_or("down");
            let lines = args
                .get("lines")
                .and_then(|v| v.as_i64())
                .unwrap_or(4)
                .clamp(1, 15) as i32;
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            if let Some(err) = check_pinned_target(&trace, &w) {
                return (err, None, true);
            }
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            set_trace_target(&mut trace, &w);
            let delta = if dir == "up" { lines } else { -lines };
            let scroll_watch_tok = if event_settle_enabled() {
                backend.begin_visual_watch(Some(&w)).await
            } else {
                None
            };
            let (ok, backend_err) = unwrap_backend_bool(backend.scroll_window(&w, delta).await);
            let mut visual_changed = ok;
            if ok {
                if let Some(tok) = scroll_watch_tok {
                    if backend
                        .wait_for_visual_settle(Some(&w), tok, EVENT_SETTLE_QUIET_MS, 220, 90)
                        .await
                        .is_none()
                    {
                        tokio::time::sleep(Duration::from_millis(90)).await;
                    }
                } else {
                    tokio::time::sleep(Duration::from_millis(90)).await;
                }
                if let Some(ref_frame) = last_visual.filter(|f| f.window_id == w.id) {
                    if let Some((cw, ch, cgray)) =
                        capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
                    {
                        let mad = frame_visual_diff_mad(ref_frame, &cgray, cw, ch);
                        visual_changed = mad >= 1.5;
                    }
                }
            }
            let at_edge = ok && !visual_changed;
            let mut receipt = json!({
                "ok": ok,
                "window_id": w.id,
                "direction": dir,
                "lines": lines,
                "visual_changed": visual_changed,
                "at_scroll_edge": at_edge,
            });
            if at_edge {
                receipt["hint"] = json!(
                    "Viewport did not change after scrolling — you have reached the scroll boundary; scroll in the opposite direction if your target was passed."
                );
            }
            if let Some(err) = backend_err {
                receipt["error"] = json!(err);
            }
            (receipt.to_string(), None, !ok)
        }
        "screenshot" => {
            let full = args
                .get("full_screen")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if full {
                match backend.capture_screen(cfg.overlay_max_edge).await {
                    Ok(cap) => (
                        json!({"ok": true, "screen": [cap.screen.width(), cap.screen.height()], "overlays": cap.overlays}).to_string(),
                        Some(cap.image_data_url),
                        false,
                    ),
                    Err(e) => (format!("error: {}", e), None, true),
                }
            } else {
                let wid = match parse_optional_window_id(args) {
                    Ok(v) => v,
                    Err(e) => return (format!("error: {}", e), None, true),
                };
                let Some(w) = resolve_window_arg(backend, wid).await else {
                    return ("error: window not found".into(), None, true);
                };
                set_trace_target(&mut trace, &w);
                let mut screenshot_focus_activated: Option<bool> = None;
                if !w.active {
                    if cancel.is_cancelled() || !telemetry.gate_action(&cancel).await {
                        let obs = query_active_window(backend).await;
                        set_trace_observed(&mut trace, obs.as_ref());
                        return ("error: screenshot cancelled before focus".into(), None, true);
                    }
                    let focused = backend
                        .window_action(&w, WindowAction::Focus)
                        .await
                        .unwrap_or(false);
                    if focused {
                        mark_trace_focus_requested(&mut trace);
                    }
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let obs = query_active_window(backend).await;
                    let activated =
                        focused && obs.as_ref().is_some_and(|aw| aw.same_identity(&w));
                    screenshot_focus_activated = Some(activated);
                    set_trace_observed(&mut trace, obs.as_ref());
                }
                if let Some(reg_arr) = args.get("region").and_then(|v| v.as_array()) {
                    if reg_arr.len() == 4 {
                        let nums: Vec<i32> = reg_arr
                            .iter()
                            .filter_map(|v| v.as_i64().map(|n| n as i32))
                            .collect();
                        if nums.len() == 4 {
                            let rx1 = nums[0].clamp(0, 980);
                            let ry1 = nums[1].clamp(0, 980);
                            let rx2 = nums[2].clamp(rx1 + 20, 1000);
                            let ry2 = nums[3].clamp(ry1 + 20, 1000);
                            let region = [rx1, ry1, rx2, ry2];
                            let reg_max_edge = cfg.visual_max_edge;
                            return match backend
                                .capture_window_region(&w, region, reg_max_edge)
                                .await
                            {
                                Ok(url) => {
                                    let mut receipt = json!({
                                        "ok": true,
                                        "window_id": w.id,
                                        "title": w.title,
                                        "region": region,
                                        "coord_space": "GLOBAL normalized_0_to_1000_of_window (this HD zoomed strip carries fine global X/Y grid lines — read coordinates straight off the top/left labels and pass directly to click_point/drag_point without offset math)"
                                    });
                                    if let Some(act) = screenshot_focus_activated {
                                        receipt["focus_activated"] = json!(act);
                                    }
                                    (receipt.to_string(), Some(url), false)
                                }
                                Err(e) => (format!("error: {}", e), None, true),
                            };
                        }
                    }
                }
                let observe_ms = args
                    .get("observe_ms")
                    .and_then(|v| v.as_u64())
                    .filter(|&ms| ms >= 100)
                    .map(|ms| ms.clamp(300, 2500));
                let mut observed_changes: Option<usize> = None;
                if let Some(ms) = observe_ms {
                    let motion_cfg = super::motion_buffer::MotionBufferConfig::from_env();
                    if motion_cfg.enabled && !cancel.is_cancelled() {
                        let buf = super::motion_buffer::observe_window_motion_duration(
                            backend,
                            &w,
                            None,
                            ms,
                            motion_cfg,
                            cancel.clone(),
                        )
                        .await;
                        observed_changes = Some(buf.total_changes());
                        if let Some(slot) = motion_buf_out {
                            *slot = Some(buf);
                        }
                    } else if !cancel.is_cancelled() {
                        tokio::select! {
                            _ = cancel.cancelled() => {}
                            _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
                        }
                    }
                }
                let cap_edge = if backend.available_memory_mb().is_some_and(|mb| mb < 640) {
                    cfg.visual_max_edge.min(896)
                } else {
                    cfg.visual_max_edge
                };
                match backend.capture_window(&w, cap_edge).await {
                    Ok(url) => {
                        let mut receipt = json!({
                            "ok": true,
                            "window_id": w.id,
                            "title": w.title,
                            "coord_space": "normalized_0_to_1000_of_window (follow the faint 100..900 dashed grid lines to the bottom X and left/right Y rulers; top edge has 4px ticks so tab bars stay unobstructed; red dashed lines mark exact center 500,500 — NEVER use raw JPEG pixel coords)"
                        });
                        if let Some(ms) = observe_ms {
                            receipt["observed_ms"] = json!(ms);
                            if let Some(chg) = observed_changes {
                                receipt["motion_changes"] = json!(chg);
                            }
                        }
                        if let Some(act) = screenshot_focus_activated {
                            receipt["focus_activated"] = json!(act);
                        }
                        if let Some(wb) = parse_window_bounds(&w) {
                            let ww = (wb[2] - wb[0]).max(1);
                            let wh = (wb[3] - wb[1]).max(1);
                            let ar = ((ww as f64 / wh as f64) * 100.0).round() / 100.0;
                            receipt["window_size_px"] = json!([ww, wh]);
                            receipt["aspect_ratio"] = json!(ar);
                            receipt["circle_ry_note"] = json!(format!(
                                "In normalized 0..1000 space on this window, a true circle of horizontal radius rx has vertical radius ry = round(rx * {:.2})",
                                ar
                            ));
                        }
                        if let Some(slot) = captured_window_out {
                            *slot = (!url.is_empty() && !w.min && !w.is_self_window()).then_some(w);
                        }
                        (receipt.to_string(), Some(url), false)
                    }
                    Err(e) => (format!("error: {}", e), None, true),
                }
            }
        }
        "zoom_region" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let (Some(x), Some(y)) = (
                args.get("x").and_then(|v| v.as_i64()),
                args.get("y").and_then(|v| v.as_i64()),
            ) else {
                return ("error: missing x/y".into(), None, true);
            };
            let size = args
                .get("size")
                .and_then(|v| v.as_u64())
                .unwrap_or(520)
                .clamp(240, 900) as u32;
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            let Some(nums) = w.bounds.as_deref().and_then(|b| {
                let v: Vec<i32> = b.split(',').filter_map(|p| p.trim().parse().ok()).collect();
                (v.len() == 4 && v[2] > v[0] && v[3] > v[1]).then_some([v[0], v[1], v[2], v[3]])
            }) else {
                return (
                    "error: window bounds unavailable for zoom_region; use screenshot instead"
                        .into(),
                    None,
                    true,
                );
            };
            let ww = (nums[2] - nums[0]) as f64;
            let wh = (nums[3] - nums[1]) as f64;
            let abs_x = nums[0] + (ww * (x.clamp(0, 1000) as f64 / 1000.0)).round() as i32;
            let abs_y = nums[1] + (wh * (y.clamp(0, 1000) as f64 / 1000.0)).round() as i32;
            match backend.crop_screen(abs_x, abs_y, size).await {
                Ok(cap) => {
                    let [cl, ct, cr, cb] = cap.crop_bounds;
                    let nx1 = (((cl - nums[0]) as f64 * 1000.0 / ww).round() as i32).clamp(0, 1000);
                    let ny1 = (((ct - nums[1]) as f64 * 1000.0 / wh).round() as i32).clamp(0, 1000);
                    let nx2 = (((cr - nums[0]) as f64 * 1000.0 / ww).round() as i32).clamp(0, 1000);
                    let ny2 = (((cb - nums[1]) as f64 * 1000.0 / wh).round() as i32).clamp(0, 1000);
                    let ptr_xy = last_pointer
                        .filter(|(pwid, _, _)| *pwid == w.id)
                        .map(|(_, lx, ly)| (lx, ly));
                    let annotated =
                        annotate_zoom_crop(&cap.image_data_url, nums, cap.crop_bounds, ptr_xy)
                            .unwrap_or(cap.image_data_url);
                    (
                        json!({
                            "ok": true,
                            "window_id": w.id,
                            "title": w.title,
                            "crop_norm_bounds": {"x1": nx1, "y1": ny1, "x2": nx2, "y2": ny2},
                            "ruler": "top cyan ticks = window X (0..1000), left yellow ticks = window Y (0..1000); pass exact ruler (x, y) to click_point",
                        })
                        .to_string(),
                        Some(annotated),
                        false,
                    )
                }
                Err(e) => (format!("error: {}", e), None, true),
            }
        }
        "click_point" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let (Some(x), Some(y)) = (
                args.get("x").and_then(|v| v.as_i64()),
                args.get("y").and_then(|v| v.as_i64()),
            ) else {
                return ("error: missing x/y".into(), None, true);
            };
            let button = match args
                .get("button")
                .and_then(|v| v.as_str())
                .unwrap_or("left")
            {
                "left" => MouseButton::Left,
                "right" => MouseButton::Right,
                "double" => MouseButton::Double,
                "hover" => MouseButton::Hover,
                other => {
                    return (
                        format!(
                            "error: unsupported button '{}' (use left|right|double|hover)",
                            other
                        ),
                        None,
                        true,
                    );
                }
            };
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            if let Some(err) = check_pinned_target(&trace, &w) {
                return (err, None, true);
            }
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            set_trace_target(&mut trace, &w);
            // Cross-turn stale-coordinate guard: in multi-turn sessions, require a fresh
            // screenshot in THIS turn before blind visual clicks (UIA @(x,y) points from
            // this turn's [Visible controls] remain allowed without an extra screenshot).
            if require_fresh_screenshot
                && button != MouseButton::Hover
                && !point_matches_ctrl_map(last_ctrl_map, x as i32, y as i32)
            {
                return (
                    "error: no live screenshot captured in this turn yet — call screenshot(full_screen=false, window_id=...) first so click_point uses fresh 0..1000 coordinates from the live screen instead of guessing from an earlier turn.".into(),
                    None,
                    true,
                );
            }
            if !w.active && button != MouseButton::Hover {
                let (focused, focus_err) =
                    unwrap_backend_bool(backend.window_action(&w, WindowAction::Focus).await);
                if !focused {
                    let obs = query_active_window(backend).await;
                    set_trace_observed(&mut trace, obs.as_ref());
                    let reason = focus_err.unwrap_or_else(|| match obs.as_ref() {
                        Some(aw) if !aw.same_identity(&w) => format!(
                            "failed to focus target window '{}' (window_id={}) before click_point; active foreground window is '{}' (window_id={}) — a modal dialog may be blocking it",
                            w.title, w.id, aw.title, aw.id
                        ),
                        _ => format!(
                            "failed to focus target window '{}' (window_id={}) before click_point",
                            w.title, w.id
                        ),
                    });
                    return (format!("error: {}", reason), None, true);
                }
                mark_trace_focus_requested(&mut trace);
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            let before_win = if cfg.verify_enabled {
                backend
                    .list_windows(true, true)
                    .await
                    .ok()
                    .and_then(|v| v.into_iter().find(|x| x.active && x.same_identity(&w)))
                    .unwrap_or_else(|| w.clone())
            } else {
                w.clone()
            };
            let target_desc = args
                .get("target")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .unwrap_or("");
            let explicit_refine = args.get("refine").and_then(|v| v.as_bool());
            let mut click_x = (x as i32).clamp(1, 999);
            let mut click_y = (y as i32).clamp(1, 999);
            let ctrl_cache_trusted = trace
                .as_deref()
                .and_then(|t| t.ctrl_map_fresh_for_win.as_ref())
                .is_some_and(|cw| cw.same_identity(&w));
            // Universal zero-latency accessibility snap: when the fresh accessibility tree for
            // this window already contains ONE unambiguous exact match for `target_desc` nearby,
            // lock directly onto its OS-verified center instead of missing by 1-2 dense rows.
            let mut snapped_ctrl_json: Option<Value> = None;
            if ctrl_cache_trusted
                && explicit_refine != Some(false)
                && !target_desc.is_empty()
                && matches!(button, MouseButton::Left | MouseButton::Double)
            {
                if let Some((sx, sy, snap_row)) =
                    find_matching_ctrl_snap(last_ctrl_map, target_desc, click_x, click_y)
                {
                    snapped_ctrl_json = Some(json!({
                        "from": [click_x, click_y],
                        "to": [sx, sy],
                        "control": snap_row,
                    }));
                    click_x = sx;
                    click_y = sy;
                }
            }
            // Only treat a nearby accessibility control as grounding-verified when its label is
            // compatible with `target_desc` (never skip 1:1 refinement just because a DIFFERENT
            // adjacent control sits within ±14 norm units).
            let pre_matched_ctrl = find_ctrl_row_at_point(last_ctrl_map, click_x, click_y);
            let uia_grounded_non_tiny = explicit_refine.is_none()
                && (snapped_ctrl_json.is_some()
                    || (pre_matched_ctrl.is_some()
                        && detect_click_target_mismatch(target_desc, pre_matched_ctrl, None)
                            .is_none()))
                && !super::guardrails::is_tiny_or_ordinal_target(target_desc);
            let want_refine = !uia_grounded_non_tiny
                && should_refine_target(explicit_refine, target_desc, just_zoomed);
            let mut refined_json: Option<Value> = None;
            let mut refined_label = target_desc.to_string();

            // Pre-click visual patch re-anchoring (visual servoing) MUST run BEFORE any
            // secondary 1:1 refine VLM call:
            // - Static UI exits in <0.1 ms (`reanchored_json = None`), then proceeds to 1:1 refine.
            // - Moving modals/popups track the exact live patch in <10 ms and dispatch immediately
            //   without incurring a 1.5 s secondary VLM call during which the target would drift away.
            let mut reanchored_json: Option<Value> = None;
            if matches!(button, MouseButton::Left | MouseButton::Double) {
                if let Some(ref_frame) = last_visual.filter(|f| {
                    f.window_id == w.id && f.captured_at.elapsed() <= Duration::from_secs(10)
                }) {
                    let rt0 = std::time::Instant::now();
                    if let Some((cw, ch, cgray)) =
                        capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
                    {
                        if let Some(aligned) = resize_gray_if_needed(
                            cgray,
                            cw,
                            ch,
                            ref_frame.width,
                            ref_frame.height,
                        ) {
                            if let Some(m) = reanchor_point(ref_frame, &aligned, click_x, click_y)
                            {
                                let elapsed_ms = rt0.elapsed().as_millis() as u64;
                                tracing::info!(
                                    "click_point re-anchored ({},{}) -> ({},{}) zncc={:.3} mad={:.1}->{:.1} disp={:.1}px ({}ms)",
                                    click_x,
                                    click_y,
                                    m.x,
                                    m.y,
                                    m.zncc,
                                    m.same_pos_mad,
                                    m.mad,
                                    m.disp_px,
                                    elapsed_ms
                                );
                                reanchored_json = Some(json!({
                                    "from": [click_x, click_y],
                                    "to": [m.x, m.y],
                                    "zncc": (m.zncc * 1000.0).round() / 1000.0,
                                    "elapsed_ms": elapsed_ms,
                                }));
                                click_x = m.x;
                                click_y = m.y;
                            }
                        }
                    }
                }
            }

            // 2-pass DPI-aware 1:1 native-resolution zoomed crop refinement (static targets only):
            // locks onto small icons, dense toolbars (12-24px), and concrete canvas objects, while
            // skipping relative/blank placement spots (which need global alignment context).
            if reanchored_json.is_none()
                && want_refine
                && !target_desc.is_empty()
                && button != MouseButton::Hover
                && cfg.visual_enabled
                && cfg.window_visual_refine
                && kv.capabilities().await.vision_supported()
            {
                if let Some(wb) = parse_window_bounds(&before_win) {
                    let (cx, cy) = map_point([click_x, click_y], wb);
                    let wb_w = (wb[2] - wb[0]) as f64;
                    // On HiDPI windows (>=2000px wide), widen the 1:1 native crop slightly so
                    // 1-3 adjacent dense rows/controls remain visible for accurate relocation.
                    let crop_sz = if wb_w >= 2000.0 {
                        (wb_w * 0.20).round().clamp(480.0, 640.0) as u32
                    } else {
                        (wb_w * 0.17).round().clamp(448.0, 480.0) as u32
                    };
                    if let Ok(crop) = backend.crop_screen(cx, cy, crop_sz).await {
                        telemetry.observe(format!(
                            "1:1 局部精定位 · {}",
                            target_desc.chars().take(24).collect::<String>()
                        ));
                        let cw = (crop.crop_bounds[2] - crop.crop_bounds[0]).max(1) as f64;
                        let ch = (crop.crop_bounds[3] - crop.crop_bounds[1]).max(1) as f64;
                        let anchor_nx = (((cx - crop.crop_bounds[0]) as f64 * 1000.0) / cw)
                            .round()
                            .clamp(1.0, 999.0) as i32;
                        let anchor_ny = (((cy - crop.crop_bounds[1]) as f64 * 1000.0) / ch)
                            .round()
                            .clamp(1.0, 999.0) as i32;
                        let marked_crop =
                            annotate_crop_anchor_ticks(&crop.image_data_url, anchor_nx, anchor_ny);
                        let refine_prompt = format!(
                            "Task: {}\nTarget: {}\nCoarse tick estimate: ({}, {}). If the requested Target is visible elsewhere in this crop (even 1-3 rows/cols away), move directly to the exact center of the ACTUAL Target; return (x,y in 2..998) or {{\"blocked\":true}}.",
                            serde_json::to_string(spoken).unwrap_or_default(),
                            serde_json::to_string(target_desc).unwrap_or_default(),
                            anchor_nx,
                            anchor_ny,
                        );
                        match query_vision_point(
                            kv,
                            &cfg.model,
                            WINDOW_REFINE_POLICY,
                            &refine_prompt,
                            &marked_crop,
                            2,
                            998,
                            cancel.clone(),
                        )
                        .await
                        {
                            Some((fine_pt, fine_lbl)) => {
                                let (fx, fy) = map_point(fine_pt, crop.crop_bounds);
                                let rx = (((fx - wb[0]) as f64 * 1000.0) / (wb[2] - wb[0]) as f64)
                                    .round()
                                    .clamp(2.0, 998.0)
                                    as i32;
                                let ry = (((fy - wb[1]) as f64 * 1000.0) / (wb[3] - wb[1]) as f64)
                                    .round()
                                    .clamp(2.0, 998.0)
                                    as i32;
                                refined_json = Some(json!({
                                    "coarse": [click_x, click_y],
                                    "refined": [rx, ry],
                                    "crop_size": crop_sz,
                                    "label": fine_lbl,
                                }));
                                click_x = rx;
                                click_y = ry;
                                if !fine_lbl.is_empty() {
                                    refined_label = fine_lbl;
                                }
                            }
                            None => {
                                return (
                                    json!({
                                        "ok": false,
                                        "target_missing_in_crop": true,
                                        "coarse": [click_x, click_y],
                                        "target": target_desc,
                                        "hint": "Target was NOT visible near (x, y) in the 1:1 zoomed crop. Re-check normalized 0..1000 window coordinates (x=500, y=500 is exact center; NEVER use JPEG pixel coords like 1024x609) and retry click_point."
                                    })
                                    .to_string(),
                                    None,
                                    true,
                                );
                            }
                        }
                    }
                }
            }

            // Local Confirm gate for destructive visual clicks + pre-click target highlight box
            let screen_pt =
                parse_window_bounds(&before_win).map(|wb| map_point([click_x, click_y], wb));
            let matched_ctrl_row = find_ctrl_row_at_point(last_ctrl_map, click_x, click_y);
            let has_non_submit_text = args
                .get("text")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
                && !args
                    .get("press_enter")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            let confirm_lbl = if cfg.confirm_destructive {
                visual_click_confirm_label(
                    &refined_label,
                    target_desc,
                    matched_ctrl_row,
                    spoken,
                    button,
                    has_non_submit_text,
                )
            } else {
                None
            };
            if let Some(lbl) = confirm_lbl {
                let target_halo = screen_pt.map(|(hx, hy)| HaloTarget {
                    x: hx,
                    y: hy,
                    width: Some(180),
                    height: Some(36),
                    label: format!("待确认 · {}", lbl.chars().take(18).collect::<String>()),
                    style: HaloStyle::Risky,
                });
                if let Some(ref th) = target_halo {
                    backend.emit_halo(th);
                }
                telemetry.observe(format!("等待本地确认高危操作 · {}", lbl));
                let dec = backend
                    .request_confirmation(&ConfirmRequest {
                        action_label: format!("点击「{}」", lbl),
                        detail: "此操作将发送内容或执行不可逆修改，请确认是否继续".into(),
                        timeout_secs: 10,
                        target: target_halo,
                    })
                    .await;
                backend.clear_halo();
                if dec != ConfirmDecision::Confirmed {
                    if dec == ConfirmDecision::Stopped {
                        cancel.cancel();
                    }
                    let dec_str = match dec {
                        ConfirmDecision::Cancelled => "cancelled",
                        ConfirmDecision::Stopped => "stopped",
                        ConfirmDecision::TimedOut => "timed_out",
                        ConfirmDecision::Confirmed => "confirmed",
                    };
                    return (
                        json!({
                            "ok": false,
                            "cancelled_by_user": true,
                            "decision": dec_str,
                            "target": lbl,
                            "reason": "Local Confirm gate paused and cancelled this destructive action. Do NOT retry; inform the user cleanly."
                        })
                        .to_string(),
                        None,
                        false,
                    );
                }
            } else if let Some((hx, hy)) = screen_pt {
                let preview_lbl = if !refined_label.is_empty() {
                    format!(
                        "准备点击 · {}",
                        refined_label.chars().take(14).collect::<String>()
                    )
                } else if button == MouseButton::Hover {
                    "准备悬停".into()
                } else {
                    "准备点击".into()
                };
                backend.emit_halo(&HaloTarget {
                    x: hx,
                    y: hy,
                    width: Some(44),
                    height: Some(36),
                    label: preview_lbl,
                    style: HaloStyle::Preview,
                });
            }

            let click_watch_tok = if button == MouseButton::Hover {
                if cancel.is_cancelled() || !telemetry.gate_action(&cancel).await {
                    let obs = query_active_window(backend).await;
                    set_trace_observed(&mut trace, obs.as_ref());
                    return ("error: click_point cancelled before click".into(), None, true);
                }
                None
            } else {
                loop {
                    if cancel.is_cancelled() || !telemetry.gate_action(&cancel).await {
                        let obs = query_active_window(backend).await;
                        set_trace_observed(&mut trace, obs.as_ref());
                        return ("error: click_point cancelled before click".into(), None, true);
                    }
                    let watch_epoch = telemetry.soft_hold_epoch();
                    let tok = if !fast_intermediate && event_settle_enabled() {
                        backend.begin_visual_watch(Some(&w)).await
                    } else {
                        None
                    };
                    match confirm_foreground_and_gate(backend, &w, telemetry, &cancel).await {
                        ForegroundGateResult::Ready(_, ep) => {
                            if tok.is_some() && ep != watch_epoch {
                                continue;
                            }
                            break tok;
                        }
                        ForegroundGateResult::Cancelled(obs) => {
                            set_trace_observed(&mut trace, obs.as_ref());
                            return ("error: click_point cancelled before click".into(), None, true);
                        }
                        ForegroundGateResult::LostFocus(obs, reason) => {
                            set_trace_observed(&mut trace, obs.as_ref());
                            return (format!("error: {}; skipped click_point", reason), None, true);
                        }
                    }
                }
            };
            let (ok, backend_err) = unwrap_backend_bool(
                backend
                    .click_window_relative_button(&w, click_x, click_y, button)
                    .await,
            );
            let compound_text = args
                .get("text")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty());
            let compound_enter = args
                .get("press_enter")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut typed_ok = false;
            let mut typed_err: Option<String> = None;
            let mut target_mismatch: Option<ClickTargetMismatch> = None;
            let mut pre_type_clicked_control: Option<String> = None;
            let mut pre_type_focused_control: Option<String> = None;
            if ok {
                if let Some((hx, hy)) = screen_pt {
                    backend.emit_halo(&HaloTarget {
                        x: hx,
                        y: hy,
                        width: Some(36),
                        height: Some(36),
                        label: if button == MouseButton::Hover {
                            "悬停展开".into()
                        } else if reanchored_json.is_some() {
                            "动态重定位点击".into()
                        } else if !refined_label.is_empty() {
                            refined_label.chars().take(18).collect()
                        } else {
                            "视觉点击".into()
                        },
                        style: HaloStyle::Click,
                    });
                }
                if let Some(ref txt) = compound_text {
                    tokio::time::sleep(Duration::from_millis(65)).await;
                    // Universal closed-loop safety gate: verify OS accessibility focus/hit before
                    // dispatching compound typing so a slight pixel miss never corrupts an
                    // adjacent cell, form field, or list item.
                    if !target_desc.is_empty() && button != MouseButton::Hover {
                        if let Some((sx, sy)) = screen_pt {
                            pre_type_clicked_control = backend
                                .control_at_point(sx, sy)
                                .await
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty());
                        }
                        pre_type_focused_control = backend
                            .list_windows(true, true)
                            .await
                            .ok()
                            .and_then(|v| {
                                v.into_iter()
                                    .find(|x| x.active && x.same_identity(&w))
                                    .and_then(|x| x.control)
                            })
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        target_mismatch = detect_click_target_mismatch(
                            target_desc,
                            pre_type_clicked_control.as_deref(),
                            pre_type_focused_control.as_deref(),
                        );
                    }
                    if let Some(ref mm) = target_mismatch {
                        typed_ok = false;
                        typed_err = Some(format!(
                            "aborted compound typing: aimed at '{}' but click landed on '{}'",
                            mm.intended, mm.actual_control
                        ));
                    } else {
                        match confirm_foreground_and_gate(backend, &w, telemetry, &cancel).await {
                            ForegroundGateResult::Ready(_, _) => {
                                let mut chords: Vec<(String, Vec<String>)> =
                                    vec![(format!("\0lit:{}", txt), vec![])];
                                if compound_enter {
                                    chords.push(("enter".into(), vec![]));
                                }
                                (typed_ok, typed_err) =
                                    unwrap_backend_bool(backend.send_keys(&w, &chords).await);
                            }
                            ForegroundGateResult::Cancelled(_) => {
                                typed_ok = false;
                                typed_err = Some(
                                    "click_point cancelled after click; skipped compound typing"
                                        .into(),
                                );
                            }
                            ForegroundGateResult::LostFocus(_, reason) => {
                                typed_ok = false;
                                typed_err = Some(format!(
                                    "{}; skipped compound typing after click_point",
                                    reason
                                ));
                            }
                        }
                    }
                }
            }
            let mut after_win: Option<WindowInfo> = None;
            let mut after_title = w.title.clone();
            let mut visual_changed = typed_ok;
            let mut fast_intermediate_unmeasured = false;
            if ok {
                if fast_intermediate && button != MouseButton::Hover && compound_text.is_none() {
                    // Preserve 60 ms inter-click pacing inside batched clicks so consecutive
                    // clicks on shifting/identical coordinates are never coalesced by toolkit
                    // double-click or tab-reflow timers, while still observing active window
                    // switches without fabricating `visual_changed: true`.
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    fast_intermediate_unmeasured = true;
                    if let Some(cur) = query_active_window(backend).await {
                        after_title = cur.title.clone();
                        after_win = Some(cur);
                    }
                } else {
                    let event_outcome = if let Some(tok) = click_watch_tok {
                        backend
                            .wait_for_visual_settle(Some(&w), tok, EVENT_SETTLE_QUIET_MS, 180, 95)
                            .await
                    } else {
                        None
                    };
                    if let Some(outcome) = event_outcome {
                        if let Some(cur) = backend
                            .list_windows(true, cfg.verify_enabled)
                            .await
                            .ok()
                            .and_then(|v| v.into_iter().find(|x| x.active && !x.min))
                        {
                            after_title = cur.title.clone();
                            let mut v_changed =
                                assess_change(&before_win, &cur).verdict == Verdict::Confirmed;
                            if !v_changed {
                                if let Some(ref_frame) =
                                    last_visual.filter(|f| f.window_id == w.id)
                                {
                                    if let Some((cw, ch, cgray)) =
                                        capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH)
                                            .await
                                    {
                                        let roi_mad = roi_visual_diff_mad(
                                            ref_frame, &cgray, cw, ch, click_x, click_y,
                                        );
                                        if roi_mad >= 3.5 {
                                            v_changed = true;
                                        }
                                    }
                                } else if outcome.observed_change() {
                                    v_changed = true;
                                }
                            }
                            visual_changed = visual_changed || v_changed;
                            after_win = Some(cur);
                        }
                    } else {
                        let waits: &[u64] = if button == MouseButton::Hover {
                            &[120u64, 120]
                        } else {
                            &[35u64, 65, 95]
                        };
                        for (iter_idx, &delay_ms) in waits.iter().enumerate() {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            if let Some(cur) = backend
                                .list_windows(true, cfg.verify_enabled)
                                .await
                                .ok()
                                .and_then(|v| v.into_iter().find(|x| x.active && !x.min))
                            {
                                after_title = cur.title.clone();
                                let t_changed = after_title != before_win.title;
                                let mut v_changed =
                                    assess_change(&before_win, &cur).verdict == Verdict::Confirmed;
                                if !v_changed && iter_idx <= 1 {
                                    if let Some(ref_frame) =
                                        last_visual.filter(|f| f.window_id == w.id)
                                    {
                                        if let Some((cw, ch, cgray)) =
                                            capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH)
                                                .await
                                        {
                                            let roi_mad = roi_visual_diff_mad(
                                                ref_frame, &cgray, cw, ch, click_x, click_y,
                                            );
                                            if roi_mad >= 3.5 {
                                                v_changed = true;
                                            }
                                        }
                                    }
                                }
                                visual_changed = visual_changed || v_changed;
                                after_win = Some(cur);
                                if (t_changed && !is_transient_nav_title(&after_title)) || v_changed
                                {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            // Only wait on a transient loading title when the click actually triggered a title
            // transition into that transient state (never spin 3.5s when clicking inside an
            // already-open `about:blank` or `Untitled` window), and poll lightweight metadata.
            if ok && is_transient_nav_title(&after_title) && after_title != before_win.title {
                let deadline = std::time::Instant::now() + Duration::from_millis(2200);
                while std::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(160)).await;
                    if let Some(aw) = backend
                        .list_windows(true, false)
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|x| x.active && !x.min))
                    {
                        after_title = aw.title.clone();
                        after_win = Some(aw);
                        if !is_transient_nav_title(&after_title) {
                            break;
                        }
                    }
                }
            }
            let title_changed = after_title != before_win.title;
            let (screen_changed, verify_str) = match after_win {
                Some(ref aw) => {
                    let chk = assess_change(&before_win, aw);
                    let v = match chk.verdict {
                        Verdict::Confirmed => format!("confirmed/{}", chk.signal),
                        Verdict::Unchanged => format!("unchanged/{}", chk.signal),
                        Verdict::Uncertain => format!("uncertain/{}", chk.signal),
                    };
                    (chk.verdict == Verdict::Confirmed || visual_changed, v)
                }
                None => (visual_changed, "uncertain/none".into()),
            };
            let after_wid = after_win
                .as_ref()
                .map(|x| x.id.clone())
                .unwrap_or_else(|| before_win.id.clone());
            set_trace_observed(&mut trace, after_win.as_ref());
            let active_window_changed = after_win
                .as_ref()
                .map(|aw| !aw.same_identity(&before_win))
                .unwrap_or(!after_wid.is_empty() && after_wid != before_win.id);
            let hit_screen_pt = screen_pt.or_else(|| {
                after_win
                    .as_ref()
                    .and_then(parse_window_bounds)
                    .map(|wb| map_point([click_x, click_y], wb))
            });
            let clicked_control = if ok {
                if let Some(c) = pre_type_clicked_control {
                    Some(c)
                } else if let Some((sx, sy)) = hit_screen_pt {
                    backend
                        .control_at_point(sx, sy)
                        .await
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                } else {
                    None
                }
            } else {
                None
            };
            let focused_control = after_win
                .as_ref()
                .and_then(|aw| aw.control.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or(pre_type_focused_control);
            if ok
                && target_mismatch.is_none()
                && !target_desc.is_empty()
                && button != MouseButton::Hover
                && !active_window_changed
            {
                target_mismatch = detect_click_target_mismatch(
                    target_desc,
                    clicked_control.as_deref(),
                    focused_control.as_deref(),
                );
            }
            let visual_changed_json = if fast_intermediate_unmeasured && !screen_changed {
                Value::Null
            } else {
                json!(visual_changed || screen_changed)
            };
            let mut receipt = json!({
                "ok": ok,
                "window_id": before_win.id,
                "clicked": [click_x, click_y],
                "button": button,
                "before_title": before_win.title,
                "active_title": after_title,
                "active_window_id": after_wid,
                "active_window_changed": active_window_changed,
                "title_changed": title_changed,
                "visual_changed": visual_changed_json,
                "screen_changed": screen_changed,
                "verify": verify_str,
            });
            if let Some(ctrl) = clicked_control {
                receipt["clicked_control"] = json!(ctrl);
            }
            if let Some(fc) = focused_control {
                receipt["focused_control"] = json!(fc);
            }
            if let Some(snap) = snapped_ctrl_json {
                receipt["snapped_to_control"] = snap;
            }
            if let Some(rf) = refined_json {
                receipt["refined"] = rf;
            }
            if let Some(re) = reanchored_json {
                receipt["reanchored"] = re;
            }
            if let Some(ref mm) = target_mismatch {
                receipt["target_mismatch"] = json!(true);
                receipt["intended_target"] = json!(mm.intended);
                receipt["actual_control"] = json!(mm.actual_control);
                receipt["hint"] = json!(build_click_mismatch_hint(
                    mm,
                    compound_text.is_some() && !typed_ok
                ));
            }
            if let Some(txt) = compound_text {
                receipt["typed_text"] = json!(txt);
                receipt["typed_ok"] = json!(typed_ok);
                receipt["press_enter"] = json!(compound_enter);
            }
            if let Some(err) = backend_err {
                receipt["error"] = json!(err);
            } else if let Some(err) = typed_err {
                receipt["typed_error"] = json!(err);
            }
            (receipt.to_string(), None, !ok)
        }
        "drag_point" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let (Some(fx), Some(fy), Some(tx), Some(ty)) = (
                args.get("from_x").and_then(|v| v.as_i64()),
                args.get("from_y").and_then(|v| v.as_i64()),
                args.get("to_x").and_then(|v| v.as_i64()),
                args.get("to_y").and_then(|v| v.as_i64()),
            ) else {
                return ("error: missing from_x/from_y/to_x/to_y".into(), None, true);
            };
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            if let Some(err) = check_pinned_target(&trace, &w) {
                return (err, None, true);
            }
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            if require_fresh_screenshot {
                return (
                    "error: no live screenshot captured in this turn yet — call screenshot(full_screen=false, window_id=...) first so drag_point reads fresh 0..1000 coordinates from the top/left 100..900 rulers instead of guessing from an earlier turn.".into(),
                    None,
                    true,
                );
            }
            set_trace_target(&mut trace, &w);
            if !w.active {
                if backend.window_action(&w, WindowAction::Focus).await.unwrap_or(false) {
                    mark_trace_focus_requested(&mut trace);
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            let before_win = if cfg.verify_enabled {
                backend
                    .list_windows(true, true)
                    .await
                    .ok()
                    .and_then(|v| v.into_iter().find(|x| x.active && x.same_identity(&w)))
                    .unwrap_or_else(|| w.clone())
            } else {
                w.clone()
            };

            let target_desc = args
                .get("target")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .unwrap_or("");
            let want_refine = should_refine_drag_start(
                args.get("refine").and_then(|v| v.as_bool()),
                target_desc,
                just_zoomed,
                escalate_refine,
            );
            let orig_fx = (fx as i32).clamp(1, 999);
            let orig_fy = (fy as i32).clamp(1, 999);
            let orig_tx = (tx as i32).clamp(1, 999);
            let orig_ty = (ty as i32).clamp(1, 999);
            if (orig_tx - orig_fx).abs() <= 2 && (orig_ty - orig_fy).abs() <= 2 {
                return (
                    json!({
                        "ok": false,
                        "no_op": true,
                        "from": [orig_fx, orig_fy],
                        "to": [orig_tx, orig_ty],
                        "before_title": before_win.title,
                        "active_title": before_win.title,
                        "active_window_id": before_win.id,
                        "active_window_changed": false,
                        "title_changed": false,
                        "visual_changed": false,
                        "screen_changed": false,
                        "hint": "ERROR: from and to coordinates are IDENTICAL — zero movement occurred! Look closely at the SPECIFIC inner text/object requested (NOT its outer container box), read its current coordinate separately from its reference sibling's coordinate off the 4-edge rulers (call screenshot(region=[x1,y1,x2,y2]) spanning all sibling items if needed), and pass a STRICTLY DIFFERENT destination (DOWN = LARGER to_y, UP = SMALLER to_y, LEFT = SMALLER to_x, RIGHT = LARGER to_x)."
                    })
                    .to_string(),
                    None,
                    true,
                );
            }
            let mut start_x = orig_fx;
            let mut start_y = orig_fy;
            let mut end_x = orig_tx;
            let mut end_y = orig_ty;
            let mut refined_json: Option<Value> = None;
            let mut refined_label = target_desc.to_string();

            if want_refine
                && !target_desc.is_empty()
                && cfg.visual_enabled
                && cfg.window_visual_refine
                && kv.capabilities().await.vision_supported()
            {
                if let Some(wb) = parse_window_bounds(&before_win) {
                    let (cx, cy) = map_point([start_x, start_y], wb);
                    // Use a wider crop (24% of window width, 520..760px) for draggable objects so
                    // multi-word titles, cards, and boxes stay completely inside the crop and
                    // refine to their true geometric center instead of a clipped fragment.
                    let crop_sz = (((wb[2] - wb[0]) as f64) * 0.24)
                        .round()
                        .clamp(520.0, 760.0) as u32;
                    if let Ok(crop) = backend.crop_screen(cx, cy, crop_sz).await {
                        telemetry.observe(format!(
                            "1:1 拖拽起点精定位 · {}",
                            target_desc.chars().take(24).collect::<String>()
                        ));
                        let cw = (crop.crop_bounds[2] - crop.crop_bounds[0]).max(1) as f64;
                        let ch = (crop.crop_bounds[3] - crop.crop_bounds[1]).max(1) as f64;
                        let anchor_nx = (((cx - crop.crop_bounds[0]) as f64 * 1000.0) / cw)
                            .round()
                            .clamp(1.0, 999.0) as i32;
                        let anchor_ny = (((cy - crop.crop_bounds[1]) as f64 * 1000.0) / ch)
                            .round()
                            .clamp(1.0, 999.0) as i32;
                        let marked_crop =
                            annotate_crop_anchor_ticks(&crop.image_data_url, anchor_nx, anchor_ny);
                        let refine_prompt = format!(
                            "Task: {}\nDraggable start target: {}\nCoarse tick anchor: ({}, {}). Return exact center of the ENTIRE draggable object/text (x,y in 2..998) or {{\"blocked\":true}}.",
                            serde_json::to_string(spoken).unwrap_or_default(),
                            serde_json::to_string(target_desc).unwrap_or_default(),
                            anchor_nx,
                            anchor_ny,
                        );
                        match query_vision_point(
                            kv,
                            &cfg.model,
                            WINDOW_REFINE_POLICY,
                            &refine_prompt,
                            &marked_crop,
                            2,
                            998,
                            cancel.clone(),
                        )
                        .await
                        {
                            Some((fine_pt, fine_lbl)) => {
                                let (rx_px, ry_px) = map_point(fine_pt, crop.crop_bounds);
                                let rx = (((rx_px - wb[0]) as f64 * 1000.0)
                                    / (wb[2] - wb[0]) as f64)
                                    .round()
                                    .clamp(2.0, 998.0)
                                    as i32;
                                let ry = (((ry_px - wb[1]) as f64 * 1000.0)
                                    / (wb[3] - wb[1]) as f64)
                                    .round()
                                    .clamp(2.0, 998.0)
                                    as i32;
                                let win_w = (wb[2] - wb[0]).max(1) as f64;
                                let win_h = (wb[3] - wb[1]).max(1) as f64;
                                let (adj_ex, adj_ey) = adjust_drag_end_after_start_refine(
                                    orig_fx, orig_fy, orig_tx, orig_ty, rx, ry, win_w, win_h,
                                );
                                end_x = adj_ex;
                                end_y = adj_ey;
                                refined_json = Some(json!({
                                    "coarse": [orig_fx, orig_fy],
                                    "refined": [rx, ry],
                                    "crop_size": crop_sz,
                                    "label": fine_lbl,
                                }));
                                tracing::info!(
                                    "drag_point 1:1 refine: ({},{})->({},{}) [crop={:?} fine_pt={:?}] => drag ({},{})->({},{}) label={:?}",
                                    orig_fx, orig_fy, rx, ry, crop.crop_bounds, fine_pt, rx, ry, end_x, end_y, fine_lbl
                                );
                                start_x = rx;
                                start_y = ry;
                                if !fine_lbl.is_empty() {
                                    refined_label = fine_lbl;
                                }
                            }
                            None => {
                                if escalate_refine {
                                    tracing::info!(
                                        "drag_point 1:1 refine returned blocked on retry; proceeding with direct ruler coords ({},{})->({},{})",
                                        orig_fx, orig_fy, orig_tx, orig_ty
                                    );
                                } else {
                                    return (
                                        json!({
                                            "ok": false,
                                            "target_missing_in_crop": true,
                                            "coarse": [orig_fx, orig_fy],
                                            "target": target_desc,
                                            "hint": "Draggable target was NOT visible near (from_x, from_y) in the 1:1 zoomed crop. Re-read X from the bottom 100..900 ruler (and top ticks) and Y from the left/right 100..900 rulers of the screenshot and retry drag_point."
                                        })
                                        .to_string(),
                                        None,
                                        true,
                                    );
                                }
                            }
                        }
                    }
                }
            }

            let wb_opt = parse_window_bounds(&before_win);
            if let Some(wb) = wb_opt {
                let (hx, hy) = map_point([start_x, start_y], wb);
                let preview_lbl = if !refined_label.is_empty() {
                    format!(
                        "准备拖动 · {}",
                        refined_label.chars().take(14).collect::<String>()
                    )
                } else {
                    "准备拖动".into()
                };
                backend.emit_halo(&HaloTarget {
                    x: hx,
                    y: hy,
                    width: Some(48),
                    height: Some(36),
                    label: preview_lbl,
                    style: HaloStyle::Preview,
                });
            }

            let before_drag_gray = if cfg.verify_enabled {
                capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
            } else {
                None
            };

            let drag_watch_tok = if event_settle_enabled() {
                backend.begin_visual_watch(Some(&w)).await
            } else {
                None
            };
            let (ok, backend_err) = unwrap_backend_bool(
                backend
                    .drag_window_relative(&w, start_x, start_y, end_x, end_y)
                    .await,
            );
            if ok {
                if let Some(wb) = wb_opt {
                    let (ex, ey) = map_point([end_x, end_y], wb);
                    backend.emit_halo(&HaloTarget {
                        x: ex,
                        y: ey,
                        width: Some(40),
                        height: Some(36),
                        label: if !refined_label.is_empty() {
                            format!(
                                "已拖动 · {}",
                                refined_label.chars().take(14).collect::<String>()
                            )
                        } else {
                            "拖动完成".into()
                        },
                        style: HaloStyle::Click,
                    });
                }
            }
            let mut after_win: Option<WindowInfo> = None;
            let mut after_title = w.title.clone();
            let mut visual_changed = false;
            let mut drag_visual_px = 0usize;
            if ok {
                let drag_event_outcome = if let Some(tok) = drag_watch_tok {
                    backend
                        .wait_for_visual_settle(Some(&w), tok, EVENT_SETTLE_QUIET_MS, 180, 95)
                        .await
                } else {
                    None
                };
                if drag_event_outcome.is_some() {
                    if let Some(cur) = backend
                        .list_windows(true, cfg.verify_enabled)
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|x| x.active && !x.min))
                    {
                        after_title = cur.title.clone();
                        let v_changed =
                            assess_change(&before_win, &cur).verdict == Verdict::Confirmed;
                        visual_changed = visual_changed || v_changed;
                        after_win = Some(cur);
                    }
                    if !visual_changed {
                        if let Some((bw, bh, ref bgray)) = before_drag_gray {
                            if let Some((aw, ah, agray)) =
                                capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
                            {
                                if let Some(aligned) = resize_gray_if_needed(agray, aw, ah, bw, bh)
                                {
                                    let (hi_changed, px) =
                                        super::reanchor::detect_drag_visual_change(
                                            bw, bh, bgray, &aligned,
                                        );
                                    drag_visual_px = px;
                                    if hi_changed {
                                        visual_changed = true;
                                    }
                                }
                            }
                        }
                    }
                } else {
                    for delay_ms in [40u64, 65, 95] {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        if let Some(cur) = backend
                            .list_windows(true, cfg.verify_enabled)
                            .await
                            .ok()
                            .and_then(|v| v.into_iter().find(|x| x.active && !x.min))
                        {
                            after_title = cur.title.clone();
                            let t_changed = after_title != before_win.title;
                            let v_changed =
                                assess_change(&before_win, &cur).verdict == Verdict::Confirmed;
                            visual_changed = visual_changed || v_changed;
                            after_win = Some(cur);
                            if t_changed || v_changed {
                                break;
                            }
                        }
                        if let Some((bw, bh, ref bgray)) = before_drag_gray {
                            if let Some((aw, ah, agray)) =
                                capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
                            {
                                if let Some(aligned) = resize_gray_if_needed(agray, aw, ah, bw, bh)
                                {
                                    let (hi_changed, px) =
                                        super::reanchor::detect_drag_visual_change(
                                            bw, bh, bgray, &aligned,
                                        );
                                    drag_visual_px = px;
                                    if hi_changed {
                                        visual_changed = true;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let title_changed = after_title != before_win.title;
            let (screen_changed, verify_str) = match after_win {
                Some(ref aw) => {
                    let chk = assess_change(&before_win, aw);
                    if chk.verdict == Verdict::Confirmed {
                        (true, format!("confirmed/{}", chk.signal))
                    } else if visual_changed {
                        (true, format!("confirmed/drag_visual({}px)", drag_visual_px))
                    } else {
                        let v = match chk.verdict {
                            Verdict::Confirmed => format!("confirmed/{}", chk.signal),
                            Verdict::Unchanged => format!("unchanged/{}", chk.signal),
                            Verdict::Uncertain => format!("uncertain/{}", chk.signal),
                        };
                        (false, v)
                    }
                }
                None => (
                    visual_changed,
                    if visual_changed {
                        format!("confirmed/drag_visual({}px)", drag_visual_px)
                    } else {
                        "uncertain/none".into()
                    },
                ),
            };
            let after_wid = after_win
                .as_ref()
                .map(|x| x.id.clone())
                .unwrap_or_else(|| before_win.id.clone());
            set_trace_observed(&mut trace, after_win.as_ref());
            let active_window_changed = after_win
                .as_ref()
                .map(|aw| !aw.same_identity(&before_win))
                .unwrap_or(!after_wid.is_empty() && after_wid != before_win.id);
            let mut receipt = json!({
                "ok": ok,
                "from": [start_x, start_y],
                "to": [end_x, end_y],
                "before_title": before_win.title,
                "active_title": after_title,
                "active_window_id": after_wid,
                "active_window_changed": active_window_changed,
                "title_changed": title_changed,
                "visual_changed": visual_changed || screen_changed,
                "screen_changed": screen_changed,
                "verify": verify_str,
            });
            if let Some(rf) = refined_json {
                receipt["refined_from"] = rf;
            }
            if let Some(err) = backend_err {
                receipt["error"] = json!(err);
            }
            if ok && (visual_changed || screen_changed) {
                receipt["moved_to"] = json!([end_x, end_y]);
                receipt["delta"] = json!([end_x - start_x, end_y - start_y]);
            } else if ok {
                let drag_hint_target = if is_slider_drag_target(target_desc) {
                    target_desc
                } else {
                    refined_label.as_str()
                };
                if let Some(hint) =
                    build_drag_feedback_hint(start_x, start_y, end_x, end_y, drag_hint_target, false)
                {
                    receipt["hint"] = json!(hint);
                }
            }
            (receipt.to_string(), None, !ok)
        }
        "draw_path" => {
            let wid = match parse_optional_window_id(args) {
                Ok(v) => v,
                Err(e) => return (format!("error: {}", e), None, true),
            };
            let Some(strokes_val) = args.get("strokes") else {
                return ("error: draw_path missing required `strokes` array".into(), None, true);
            };
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            if let Some(err) = check_pinned_target(&trace, &w) {
                return (err, None, true);
            }
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            let has_current_turn_visual = last_visual.is_some_and(|f| f.window_id == w.id);
            let has_saved_draw_visual = saved_draw_shot.is_some_and(|s| {
                !w.min
                    && w.same_identity(&s.window)
                    && window_bounds_size(&w) == Some(s.window_size)
            });
            if !has_current_turn_visual && !has_saved_draw_visual {
                return (
                    "error: capture a live screenshot of the drawing window first (call screenshot(full_screen=false)) so you can see the exact blank canvas boundaries below any top toolbar/ribbon before calling draw_path.".into(),
                    None,
                    true,
                );
            }
            set_trace_target(&mut trace, &w);
            if !w.active {
                if backend.window_action(&w, WindowAction::Focus).await.unwrap_or(false) {
                    mark_trace_focus_requested(&mut trace);
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            let before_win = if cfg.verify_enabled {
                backend
                    .list_windows(true, true)
                    .await
                    .ok()
                    .and_then(|v| v.into_iter().find(|x| x.active && x.same_identity(&w)))
                    .unwrap_or_else(|| w.clone())
            } else {
                w.clone()
            };
            if !has_current_turn_visual
                && !saved_draw_shot.is_some_and(|s| {
                    !before_win.min
                        && before_win.same_identity(&s.window)
                        && window_bounds_size(&before_win) == Some(s.window_size)
                })
            {
                return (
                    "error: capture a live screenshot of the drawing window first (call screenshot(full_screen=false)) so you can see the exact blank canvas boundaries below any top toolbar/ribbon before calling draw_path.".into(),
                    None,
                    true,
                );
            }
            let wb_opt = parse_window_bounds(&before_win);
            let aspect = wb_opt
                .map(|wb| ((wb[2] - wb[0]).max(1) as f64) / ((wb[3] - wb[1]).max(1) as f64))
                .unwrap_or(1.5);
            let compiled = match super::draw::compile_draw_strokes(strokes_val, aspect) {
                Ok(c) => c,
                Err(e) => return (format!("error: invalid draw_path strokes: {}", e), None, true),
            };
            let desc = args
                .get("description")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .unwrap_or("");
            let strokes_n = compiled.len();
            let total_pts: usize = compiled.iter().map(|s| s.len()).sum();
            telemetry.action(if desc.is_empty() {
                format!("绘制路径 · {} 笔", strokes_n)
            } else {
                format!(
                    "绘制 · {} ({} 笔)",
                    desc.chars().take(20).collect::<String>(),
                    strokes_n
                )
            });
            if let (Some(wb), Some(first_pt)) = (wb_opt, compiled.first().and_then(|s| s.first())) {
                let (hx, hy) = map_point(*first_pt, wb);
                backend.emit_halo(&HaloTarget {
                    x: hx,
                    y: hy,
                    width: Some(48),
                    height: Some(36),
                    label: if desc.is_empty() {
                        format!("绘制 {} 笔", strokes_n)
                    } else {
                        format!("绘制 · {}", desc.chars().take(14).collect::<String>())
                    },
                    style: HaloStyle::Preview,
                });
            }
            let before_gray = if cfg.verify_enabled {
                capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
            } else {
                None
            };
            let (ok, backend_err) = unwrap_backend_bool(backend.stroke_paths(&w, &compiled).await);
            let strokes_drawn = if ok {
                strokes_n
            } else {
                backend_err
                    .as_deref()
                    .and_then(parse_completed_strokes_from_err)
                    .unwrap_or(0)
                    .min(strokes_n)
            };
            if ok {
                if let (Some(wb), Some(last_pt)) = (wb_opt, compiled.last().and_then(|s| s.last())) {
                    let (ex, ey) = map_point(*last_pt, wb);
                    backend.emit_halo(&HaloTarget {
                        x: ex,
                        y: ey,
                        width: Some(40),
                        height: Some(36),
                        label: "绘制完成".into(),
                        style: HaloStyle::Click,
                    });
                }
            }
            let (mut min_x, mut min_y, mut max_x, mut max_y) = (1000i32, 1000i32, 0i32, 0i32);
            for s in &compiled {
                for p in s {
                    min_x = min_x.min(p[0]);
                    min_y = min_y.min(p[1]);
                    max_x = max_x.max(p[0]);
                    max_y = max_y.max(p[1]);
                }
            }
            let stroke_bounds = [min_x, min_y, max_x, max_y];
            let stroke_endpoints: Vec<[[i32; 2]; 2]> = compiled
                .iter()
                .filter_map(|s| {
                    let first = s.first()?;
                    let last = s.last()?;
                    Some([[first[0], first[1]], [last[0], last[1]]])
                })
                .take(4)
                .collect();
            let mut after_win: Option<WindowInfo> = None;
            let mut after_title = w.title.clone();
            let mut assess_confirmed = false;
            let mut stroke_changed: Option<bool> = None;
            let mut changed_px = 0usize;
            if ok {
                for delay_ms in [40u64, 65] {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    if let Some(cur) = backend
                        .list_windows(true, cfg.verify_enabled)
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|x| x.active && !x.min))
                    {
                        after_title = cur.title.clone();
                        if assess_change(&before_win, &cur).verdict == Verdict::Confirmed {
                            assess_confirmed = true;
                        }
                        after_win = Some(cur);
                    }
                    if let Some((bw, bh, ref bgray)) = before_gray {
                        if let Some((aw, ah, agray)) =
                            capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
                        {
                            if let Some(aligned) = resize_gray_if_needed(agray, aw, ah, bw, bh) {
                                let (hi_changed, px) =
                                    super::reanchor::detect_stroke_visual_change_in_bounds(
                                        bw,
                                        bh,
                                        bgray,
                                        &aligned,
                                        stroke_bounds,
                                    );
                                changed_px = px;
                                if hi_changed {
                                    stroke_changed = Some(true);
                                    break;
                                } else {
                                    stroke_changed = Some(false);
                                }
                            }
                        }
                    } else if assess_confirmed {
                        break;
                    }
                }
            }
            let after_wid = after_win
                .as_ref()
                .map(|x| x.id.clone())
                .unwrap_or_else(|| before_win.id.clone());
            set_trace_observed(&mut trace, after_win.as_ref());
            let active_window_changed = after_win
                .as_ref()
                .map(|aw| !aw.same_identity(&before_win))
                .unwrap_or(!after_wid.is_empty() && after_wid != before_win.id);
            let title_changed = !active_window_changed && after_title != before_win.title;
            let window_or_meta_changed = active_window_changed || title_changed || assess_confirmed;
            let visual_changed = stroke_changed == Some(true);
            let screen_changed = visual_changed || window_or_meta_changed;
            let verify_str = match stroke_changed {
                Some(true) => format!("confirmed/draw_visual({}px)", changed_px),
                Some(false) => {
                    if window_or_meta_changed {
                        "confirmed/window_change".to_string()
                    } else {
                        "unchanged/draw_visual".to_string()
                    }
                }
                None => {
                    if !cfg.verify_enabled {
                        "uncertain/verify_disabled".to_string()
                    } else if window_or_meta_changed {
                        "confirmed/window_change".to_string()
                    } else {
                        "uncertain/no_capture".to_string()
                    }
                }
            };
            let mut receipt = json!({
                "ok": ok,
                "window_id": w.id,
                "strokes_drawn": strokes_drawn,
                "strokes_requested": strokes_n,
                "total_points": total_pts,
                "stroke_bounds": stroke_bounds,
                "stroke_endpoints": stroke_endpoints,
                "aspect_ratio": (aspect * 100.0).round() / 100.0,
                "before_title": before_win.title,
                "active_title": after_title,
                "active_window_id": after_wid,
                "active_window_changed": active_window_changed,
                "title_changed": title_changed,
                "visual_changed": visual_changed,
                "screen_changed": screen_changed,
                "verify": verify_str,
            });
            if ok && cfg.verify_enabled && stroke_changed == Some(false) && !active_window_changed {
                receipt["hint"] = json!(build_draw_feedback_hint(
                    stroke_bounds,
                    title_changed || assess_confirmed,
                ));
            }
            if let Some(err) = backend_err {
                receipt["error"] = json!(err);
            }
            if let Some(wb) = wb_opt {
                receipt["window_size_px"] = json!([(wb[2] - wb[0]).max(1), (wb[3] - wb[1]).max(1)]);
            }
            (receipt.to_string(), None, !ok)
        }
        "desktop_overlay" => {
            let req = args.get("request").and_then(|v| v.as_str()).unwrap_or("");
            let msg =
                handle_desktop_overlay(backend, kv, &cfg.model, req, cfg.overlay_max_edge, cancel)
                    .await;
            (msg, None, false)
        }
        "list_dir" => {
            if !cfg.shell_actions && !cfg.folder_actions {
                return (
                    "error: local file tools are disabled by configuration".into(),
                    None,
                    true,
                );
            }
            let (out, is_err) = tool_list_dir(args, default_cwd);
            (out, None, is_err)
        }
        "search_files" => {
            if !cfg.shell_actions && !cfg.folder_actions {
                return (
                    "error: local file tools are disabled by configuration".into(),
                    None,
                    true,
                );
            }
            let (out, is_err) = tool_search_files(args, default_cwd);
            (out, None, is_err)
        }
        "read_file" => {
            if !cfg.shell_actions && !cfg.folder_actions {
                return (
                    "error: local file tools are disabled by configuration".into(),
                    None,
                    true,
                );
            }
            let (out, is_err) = tool_read_file(args, default_cwd);
            if !is_err {
                if let Some(p) = serde_json::from_str::<Value>(&out)
                    .ok()
                    .and_then(|v| v.get("path").and_then(|x| x.as_str()).map(|s| s.to_string()))
                    .or_else(|| args.get("path").and_then(|x| x.as_str()).map(|s| s.to_string()))
                {
                    telemetry.record_object(
                        crate::runtime::memory::EntityKind::File,
                        p,
                        crate::runtime::memory::EntityStatus::Open,
                    );
                }
            }
            (out, None, is_err)
        }
        "edit_file" => {
            if !cfg.shell_actions && !cfg.folder_actions {
                return (
                    "error: local file tools are disabled by configuration".into(),
                    None,
                    true,
                );
            }
            let (out, is_err) = tool_edit_file(args, default_cwd);
            if !is_err {
                if let Some(p) = serde_json::from_str::<Value>(&out)
                    .ok()
                    .and_then(|v| v.get("path").and_then(|x| x.as_str()).map(|s| s.to_string()))
                    .or_else(|| args.get("path").and_then(|x| x.as_str()).map(|s| s.to_string()))
                {
                    telemetry.record_object(
                        crate::runtime::memory::EntityKind::File,
                        p,
                        crate::runtime::memory::EntityStatus::Produced,
                    );
                }
            }
            (out, None, is_err)
        }
        "preview_doc" => {
            if (!cfg.shell_actions && !cfg.folder_actions && cfg.worker.is_none())
                || !cfg.visual_enabled
            {
                return (
                    "error: document visual preview is disabled by configuration".into(),
                    None,
                    true,
                );
            }
            tool_preview_doc(args, default_cwd, cfg.visual_max_edge)
        }
        "write_file" => {
            if !cfg.shell_actions && !cfg.folder_actions {
                return (
                    "error: local file tools are disabled by configuration".into(),
                    None,
                    true,
                );
            }
            let (out, is_err) = tool_write_file(args, default_cwd);
            if !is_err {
                if let Some(p) = serde_json::from_str::<Value>(&out)
                    .ok()
                    .and_then(|v| v.get("path").and_then(|x| x.as_str()).map(|s| s.to_string()))
                    .or_else(|| args.get("path").and_then(|x| x.as_str()).map(|s| s.to_string()))
                {
                    telemetry.record_object(
                        crate::runtime::memory::EntityKind::File,
                        p,
                        crate::runtime::memory::EntityStatus::Produced,
                    );
                }
            }
            (out, None, is_err)
        }
        "move_file" => {
            if !cfg.shell_actions && !cfg.folder_actions {
                return (
                    "error: local file tools are disabled by configuration".into(),
                    None,
                    true,
                );
            }
            let (out, is_err) = tool_move_file(args, default_cwd);
            if !is_err {
                if let Some(p) = serde_json::from_str::<Value>(&out)
                    .ok()
                    .and_then(|v| {
                        v.get("destination")
                            .and_then(|x| x.as_str())
                            .map(|s| s.to_string())
                    })
                    .or_else(|| {
                        args.get("destination")
                            .and_then(|x| x.as_str())
                            .map(|s| s.to_string())
                    })
                {
                    telemetry.record_object(
                        crate::runtime::memory::EntityKind::File,
                        p,
                        crate::runtime::memory::EntityStatus::Produced,
                    );
                }
            }
            (out, None, is_err)
        }
        "open_file" => {
            if !cfg.shell_actions && !cfg.folder_actions && cfg.worker.is_none() {
                return (
                    "error: open_file is disabled by configuration".into(),
                    None,
                    true,
                );
            }
            let (out, is_err) = tool_open_file(args, default_cwd, backend).await;
            if !is_err {
                if let Some(p) = serde_json::from_str::<Value>(&out)
                    .ok()
                    .and_then(|v| v.get("path").and_then(|x| x.as_str()).map(|s| s.to_string()))
                    .or_else(|| args.get("path").and_then(|x| x.as_str()).map(|s| s.to_string()))
                {
                    telemetry.record_object(
                        crate::runtime::memory::EntityKind::File,
                        p,
                        crate::runtime::memory::EntityStatus::Active,
                    );
                }
            }
            (out, None, is_err)
        }
        "calc" => {
            if !cfg.shell_actions && !cfg.folder_actions {
                return (
                    "error: calculator tool is disabled by configuration".into(),
                    None,
                    true,
                );
            }
            let (out, is_err) = tool_calc(args);
            (out, None, is_err)
        }
        "fetch_url" => {
            if !cfg.shell_actions && !cfg.folder_actions {
                return (
                    "error: URL fetch tool is disabled by configuration".into(),
                    None,
                    true,
                );
            }
            let (out, is_err) = tool_fetch_url(args, cancel).await;
            if !is_err {
                if let Some(u) = args.get("url").and_then(|x| x.as_str()) {
                    telemetry.record_object(
                        crate::runtime::memory::EntityKind::Url,
                        u,
                        crate::runtime::memory::EntityStatus::Open,
                    );
                }
            }
            (out, None, is_err)
        }
        "run_command" => {
            if cfg.worker.is_some() {
                return (
                    "error: external slow-brain worker is configured; use delegate_worker for shell/script execution".into(),
                    None,
                    true,
                );
            }
            if !cfg.shell_actions {
                return (
                    "error: local shell execution is disabled by configuration".into(),
                    None,
                    true,
                );
            }
            let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
                return ("error: missing command".into(), None, true);
            };
            if let Err(reason) = validate_shell_command(command) {
                return (format!("error: {}", reason), None, true);
            }
            let cwd = args
                .get("cwd")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .or(default_cwd);
            let timeout_ms = args
                .get("timeout_s")
                .and_then(|v| v.as_u64())
                .unwrap_or(20)
                .clamp(1, 60)
                * 1000;

            let before_open: Vec<(String, FileSnap)> = open_doc_paths
                .iter()
                .map(|p| (p.clone(), snapshot_file(p)))
                .collect();
            let before_cwd = cwd.map(snapshot_dir);

            match backend.run_command(command, cwd, timeout_ms).await {
                Ok(res) => {
                    let is_err = !res.ok;
                    let mut obj = serde_json::Map::new();
                    obj.insert("ok".into(), json!(res.ok));
                    obj.insert("exit_code".into(), json!(res.exit_code));
                    obj.insert("cwd".into(), json!(res.cwd));
                    obj.insert("stdout".into(), json!(res.stdout));
                    obj.insert("stderr".into(), json!(res.stderr));
                    obj.insert("truncated".into(), json!(res.truncated));

                    if !before_open.is_empty() {
                        let open_report: Vec<Value> = before_open
                            .iter()
                            .map(|(p, before)| {
                                let after = snapshot_file(p);
                                let changed = before.exists != after.exists
                                    || before.size != after.size
                                    || before.mtime_ns != after.mtime_ns;
                                json!({
                                    "path": p,
                                    "exists": after.exists,
                                    "changed": changed,
                                    "size_before": before.size,
                                    "size_after": after.size,
                                    "write_locked_by_app": is_file_write_locked(p),
                                    "open_in_gui_app": true,
                                    "gui_lock_file": has_gui_lock_file(p),
                                })
                            })
                            .collect();
                        obj.insert("open_files".into(), Value::Array(open_report));
                    }

                    let watch_dir = cwd.or(if !res.cwd.is_empty() {
                        Some(res.cwd.as_str())
                    } else {
                        None
                    });
                    if let (Some(bmap), Some(dir)) = (before_cwd, watch_dir) {
                        let amap = snapshot_dir(dir);
                        let mut created = Vec::new();
                        let mut modified = Vec::new();
                        for (name, after_meta) in &amap {
                            match bmap.get(name) {
                                None if created.len() < 16 => {
                                    created.push(name.clone());
                                }
                                Some(before_meta)
                                    if before_meta != after_meta && modified.len() < 16 =>
                                {
                                    modified.push(name.clone());
                                }
                                _ => {}
                            }
                        }
                        if !created.is_empty() {
                            obj.insert("cwd_created".into(), json!(created));
                        }
                        if !modified.is_empty() {
                            obj.insert("cwd_modified".into(), json!(modified));
                        }
                    }

                    (Value::Object(obj).to_string(), None, is_err)
                }
                Err(e) => (format!("error: {}", e), None, true),
            }
        }
        "delegate_worker" => {
            if let Err(err) = crate::policy::SecurityPolicy::from_env().check_worker_delegation() {
                return (format!("error: {err}"), None, true);
            }
            let Some(worker_cfg) = cfg.worker.as_ref() else {
                return (
                    "error: no external slow-brain worker configured in settings.json".into(),
                    None,
                    true,
                );
            };
            let task = args
                .get("task")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if task.is_empty() {
                return ("error: missing task description".into(), None, true);
            }
            let open_output = args
                .get("open_output")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let new_session = args
                .get("new_session")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let workdir_override = args
                .get("workdir")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            if let Err(err) = validate_worker_launch(worker_cfg, workdir_override) {
                return (err, None, true);
            }
            let replace_job_id = args
                .get("replace_job_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let replaced_jobs = if let Some(old_id) = replace_job_id {
                workers.cancel_job(Some(old_id), kv).await
            } else {
                Vec::new()
            };
            if async_worker_enabled {
                let job = match workers
                    .spawn_job_with_options(
                        worker_cfg.clone(),
                        task.to_string(),
                        workdir_override.map(|s| s.to_string()),
                        open_output,
                        new_session,
                        kv.clone(),
                    )
                    .await
                {
                    Ok(j) => j,
                    Err(err) => return (err, None, true),
                };
                let state_msg = if job.status == "queued" {
                    format!(
                        "Background slow-brain worker {} queued in {} (waiting for current active job to finish so single-GPU latency stays fast). Reply concisely now; you will notify the user automatically upon completion.",
                        job.job_id, job.workdir
                    )
                } else {
                    format!(
                        "Background slow-brain worker {} started in {}. Reply concisely now so the user can keep using the computer; you will notify them automatically upon completion.",
                        job.job_id, job.workdir
                    )
                };
                let out = json!({
                    "ok": true,
                    "accepted": true,
                    "async": true,
                    "job_id": job.job_id,
                    "status": job.status,
                    "resumed_session": job.resumed_session,
                    "session_id": job.session_id,
                    "replaced_jobs": replaced_jobs,
                    "workdir": job.workdir,
                    "open_output": open_output,
                    "next_action": "reply_now",
                    "message": state_msg
                });
                return (out.to_string(), None, false);
            }
            let progress_cb = |elapsed_ms: u64| {
                telemetry.thinking(format!("后台慢脑执行中 ({}s)…", elapsed_ms / 1000));
            };
            let outcome = workers
                .run_sync_job(
                    worker_cfg,
                    task,
                    workdir_override,
                    open_output,
                    new_session,
                    kv,
                    cancel,
                    Some(&progress_cb),
                )
                .await;
            let is_err = !outcome.ok;
            let mut obj = serde_json::to_value(&outcome).unwrap_or_else(|_| json!({}));
            if let Some(map) = obj.as_object_mut() {
                map.insert(
                    "already_opened".into(),
                    json!(outcome.opened_file.is_some()),
                );
                if outcome.ok && outcome.opened_file.is_some() {
                    map.insert("next_action".into(), json!("reply_now"));
                } else if outcome.ok && !outcome.created_files.is_empty() {
                    map.insert(
                        "next_action".into(),
                        json!("reply_now_unless_open_explicitly_requested"),
                    );
                }
            }
            (obj.to_string(), None, is_err)
        }
        "worker_jobs" => {
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("status")
                .trim();
            match action {
                "status" | "list" => {
                    let jobs = workers.list_jobs().await;
                    let sessions = workers.list_persisted_sessions();
                    (
                        json!({"ok": true, "jobs": jobs, "sessions": sessions}).to_string(),
                        None,
                        false,
                    )
                }
                "cancel" | "stop" => {
                    let job_id = args.get("job_id").and_then(|v| v.as_str());
                    let cancelled = workers.cancel_job(job_id, kv).await;
                    (
                        json!({"ok": true, "cancelled": cancelled}).to_string(),
                        None,
                        false,
                    )
                }
                "reset_session" => {
                    let workdir = args.get("workdir").and_then(|v| v.as_str());
                    let reset_count = workers.reset_persisted_sessions(workdir);
                    (
                        json!({"ok": true, "reset_sessions": reset_count}).to_string(),
                        None,
                        false,
                    )
                }
                other => (
                    format!("error: unsupported worker_jobs action '{}'", other),
                    None,
                    true,
                ),
            }
        }
        other => (format!("error: unknown tool '{}'", other), None, true),
    }
}

#[cfg(test)]
mod tests {
    use super::super::guardrails::{
        is_relative_or_blank_target, is_tiny_or_ordinal_target, normalize_chords,
        unescape_send_keys_text,
    };
    use super::*;

    #[test]
    fn normalize_control_key_strips_display_brackets() {
        assert_eq!(normalize_control_key("[0/1/1]"), "0/1/1");
        assert_eq!(normalize_control_key("  [ 0/2 ]  "), "0/2");
        assert_eq!(
            normalize_control_key("[42/1049584/4/6/1/354] Button \"Text\""),
            "42/1049584/4/6/1/354"
        );
        assert_eq!(normalize_control_key("0/1/1"), "0/1/1");
        assert_eq!(normalize_control_key("[]"), "");
    }

    #[test]
    fn normalize_chords_folds_standalone_modifier_into_following_key() {
        let input = vec![("ctrl".to_string(), vec![]), ("l".to_string(), vec![])];
        assert_eq!(
            normalize_chords(input),
            vec![("l".to_string(), vec!["ctrl".to_string()])]
        );

        let dup = vec![
            ("ctrl".to_string(), vec![]),
            ("r".to_string(), vec!["ctrl".to_string()]),
        ];
        assert_eq!(
            normalize_chords(dup),
            vec![("r".to_string(), vec!["ctrl".to_string()])]
        );

        let multi = vec![
            ("ctrl".to_string(), vec![]),
            ("shift".to_string(), vec![]),
            ("v".to_string(), vec![]),
        ];
        assert_eq!(
            normalize_chords(multi),
            vec![(
                "v".to_string(),
                vec!["ctrl".to_string(), "shift".to_string()]
            )]
        );
    }

    #[test]
    fn self_window_does_not_hide_user_workspace_folders() {
        let nautilus = WindowInfo {
            name: "Org.gnome.Nautilus".into(),
            exe: "/usr/bin/nautilus".into(),
            title: "KV-Dive-Workspace".into(),
            ..Default::default()
        };
        assert!(!nautilus.is_self_window());

        let hud = WindowInfo {
            name: "kv-dive".into(),
            exe: "/home/demo/kvdive/target/release/kv-dive".into(),
            title: "KV-Dive HUD".into(),
            ..Default::default()
        };
        assert!(hud.is_self_window());
    }

    #[test]
    fn gui_lock_file_detects_libreoffice_and_ms_office_locks() {
        let dir = std::env::temp_dir().join(format!("kv-lock-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let doc = dir.join("Quarterly_Report.docx");
        std::fs::write(&doc, b"dummy").unwrap();
        let doc_s = doc.to_string_lossy().into_owned();
        assert!(!has_gui_lock_file(&doc_s));

        let lo_lock = dir.join(".~lock.Quarterly_Report.docx#");
        std::fs::write(&lo_lock, b"lock").unwrap();
        assert!(has_gui_lock_file(&doc_s));
        let _ = std::fs::remove_file(&lo_lock);
        assert!(!has_gui_lock_file(&doc_s));

        let ms_lock = dir.join("~$Quarterly_Report.docx");
        std::fs::write(&ms_lock, b"lock").unwrap();
        assert!(has_gui_lock_file(&doc_s));
        let _ = std::fs::remove_file(&ms_lock);

        let ms_trunc = dir.join("~$arterly_Report.docx");
        std::fs::write(&ms_trunc, b"lock").unwrap();
        assert!(has_gui_lock_file(&doc_s));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unescape_send_keys_text_handles_escaped_newlines_and_tabs_without_breaking_win_paths() {
        assert_eq!(unescape_send_keys_text("=SUM(B2:B5)\\n"), "=SUM(B2:B5)\n");
        assert_eq!(unescape_send_keys_text("\\n新行\\n"), "\n新行\n");
        assert_eq!(
            unescape_send_keys_text("安全审计\\t林川\\t5\\t待开始\\n"),
            "安全审计\t林川\t5\t待开始\n"
        );
        assert_eq!(
            unescape_send_keys_text(r"C:\notes\temp\new_file.txt"),
            r"C:\notes\temp\new_file.txt"
        );
        assert_eq!(
            unescape_send_keys_text("C:\\notes\\new.txt\\n"),
            "C:\\notes\\new.txt\n"
        );
    }

    #[test]
    fn uncommitted_grid_hint_skips_when_text_ends_with_commit_newline_or_tab() {
        assert!(build_uncommitted_grid_input_hint(
            Some("=SUM(B2:B4)\\n"),
            false,
            false,
            None,
            None,
        )
        .is_none());
        assert!(build_uncommitted_grid_input_hint(
            Some("=SUM(B2:B4)\n"),
            false,
            false,
            None,
            None,
        )
        .is_none());
        assert!(build_uncommitted_grid_input_hint(
            Some("=SUM(B2:B4)"),
            false,
            false,
            None,
            None,
        )
        .is_some());
    }

    #[test]
    fn assemble_send_keys_chords_orders_prefix_clear_before_text_and_commit_after() {
        // Prefix clear chords (Ctrl+A, Delete) MUST run before literal text
        let cleared = assemble_send_keys_chords(
            Some("B6\\n"),
            vec![("a".into(), vec!["ctrl".into()]), ("delete".into(), vec![])],
        );
        assert_eq!(
            cleared,
            vec![
                ("a".into(), vec!["ctrl".into()]),
                ("delete".into(), vec![]),
                ("\0lit:B6\n".into(), vec![]),
            ]
        );

        // Trailing unmodified Enter/Tab MUST run after literal text
        let submitted = assemble_send_keys_chords(Some("H2O"), vec![("enter".into(), vec![])]);
        assert_eq!(
            submitted,
            vec![("\0lit:H2O".into(), vec![]), ("enter".into(), vec![])]
        );

        // Mixed prefix + text + trailing submit/save (Ctrl+S MUST stay after text!)
        let mixed = assemble_send_keys_chords(
            Some("B6"),
            vec![
                ("a".into(), vec!["ctrl".into()]),
                ("enter".into(), vec![]),
                ("s".into(), vec!["ctrl".into()]),
            ],
        );
        assert_eq!(
            mixed,
            vec![
                ("a".into(), vec!["ctrl".into()]),
                ("\0lit:B6".into(), vec![]),
                ("enter".into(), vec![]),
                ("s".into(), vec!["ctrl".into()]),
            ]
        );

        // Save-only chord with text MUST run after text
        let type_then_save =
            assemble_send_keys_chords(Some("\\n新行"), vec![("s".into(), vec!["ctrl".into()])]);
        assert_eq!(
            type_then_save,
            vec![
                ("\0lit:\n新行".into(), vec![]),
                ("s".into(), vec!["ctrl".into()]),
            ]
        );
    }

    #[test]
    fn destructive_gui_target_catches_purge_destroy_and_safe_buttons() {
        assert!(is_destructive_gui_target(
            "Purge All Experiment Checkpoints"
        ));
        assert!(is_destructive_gui_target("Delete All Tasks"));
        assert!(is_destructive_gui_target("彻底清除全部数据"));
        assert!(is_destructive_gui_target("Button \"发送\" @(880,940)"));
        assert!(is_destructive_gui_target(
            "Button \"发送 (Ctrl+Enter)\" @(880,940)"
        ));
        assert!(is_destructive_gui_target("发送按钮"));
        assert!(is_destructive_gui_target("蓝色发送按钮"));
        assert!(is_destructive_gui_target("右下角的发送按钮"));
        assert!(is_destructive_gui_target("点击发送"));
        assert!(is_destructive_gui_target("Send Message"));
        assert!(is_destructive_gui_target("blue Send button"));
        assert!(is_destructive_gui_target("立即支付"));
        assert!(is_destructive_gui_target("Confirm Payment"));
        assert!(!is_destructive_gui_target("已发送"));
        assert!(!is_destructive_gui_target("Button \"发送记录\" @(120,300)"));
        assert!(!is_destructive_gui_target("Sent"));
        assert!(!is_destructive_gui_target("Sender"));
        assert!(!is_destructive_gui_target("Submit"));
        assert!(!is_destructive_gui_target("Save Report"));
        assert!(!is_destructive_gui_target("Add Task"));
    }

    #[test]
    fn parse_braced_special_keys_maps_arrow_tokens_and_ignores_json() {
        assert_eq!(
            parse_braced_special_keys("{down}{down}{left}"),
            Some(vec![
                ("down".into(), vec![]),
                ("down".into(), vec![]),
                ("left".into(), vec![]),
            ])
        );
        assert_eq!(
            parse_braced_special_keys("{ArrowUp} {Enter}"),
            Some(vec![("up".into(), vec![]), ("enter".into(), vec![])])
        );
        assert_eq!(
            parse_braced_special_keys("←←↓"),
            Some(vec![
                ("left".into(), vec![]),
                ("left".into(), vec![]),
                ("down".into(), vec![]),
            ])
        );
        assert_eq!(parse_braced_special_keys(r#"{"down":1}"#), None);
        assert_eq!(parse_braced_special_keys("hello {down}"), None);
        assert_eq!(
            parse_braced_special_keys("ArrowLeft"),
            Some(vec![("left".into(), vec![])])
        );
        assert_eq!(
            parse_braced_special_keys("ArrowUp ArrowDown"),
            Some(vec![("up".into(), vec![]), ("down".into(), vec![])])
        );
        assert_eq!(parse_braced_special_keys("Down"), None);
        assert_eq!(
            parse_bare_nav_key_for_visual("Down"),
            Some(vec![("down".into(), vec![])])
        );
        assert_eq!(parse_bare_nav_key_for_visual("down"), None);
        assert_eq!(parse_bare_nav_key_for_visual("Left side"), None);
        assert_eq!(
            parse_and_validate_send_keys_chords(Some(&json!(["Tab"]))).unwrap(),
            vec![("tab".into(), vec![])]
        );
        assert_eq!(
            parse_and_validate_send_keys_chords(Some(&json!(["ctrl+s"]))).unwrap(),
            vec![("s".into(), vec!["ctrl".into()])]
        );
        assert!(
            parse_and_validate_send_keys_chords(Some(&json!([{"key": "a", "modifiers": ["ctrl"]}]))).is_err(),
            "misspelled `modifiers` field must be rejected before dispatch"
        );
        assert!(
            parse_and_validate_send_keys_chords(Some(&json!([{"key": "s", "mods": "ctrl"}]))).is_err(),
            "non-array `mods` string must be rejected before dispatch"
        );
        assert_eq!(
            parse_and_validate_send_keys_chords(Some(&json!([{"key": "Ctrl+Shift+S"}]))).unwrap(),
            vec![("s".into(), vec!["ctrl".into(), "shift".into()])]
        );
        assert_eq!(
            parse_and_validate_send_keys_chords(Some(&json!(["ctrl++"]))).unwrap(),
            vec![("+".into(), vec!["ctrl".into()])]
        );
        assert_eq!(
            assemble_send_keys_chords(
                Some("User"),
                vec![("enter".into(), vec![]), ("escape".into(), vec![])],
            ),
            vec![
                ("enter".into(), vec![]),
                ("\0lit:User".into(), vec![]),
                ("escape".into(), vec![]),
            ]
        );
        assert_eq!(
            assemble_send_keys_chords(
                Some("1800"),
                vec![
                    ("f2".into(), vec![]),
                    ("a".into(), vec!["ctrl".into()]),
                    ("enter".into(), vec![]),
                ],
            ),
            vec![
                ("f2".into(), vec![]),
                ("a".into(), vec!["ctrl".into()]),
                ("\0lit:1800".into(), vec![]),
                ("enter".into(), vec![]),
            ]
        );
    }

    #[test]
    fn slider_and_blank_targets_skip_crop_refinement() {
        assert!(is_relative_or_blank_target("Brightness slider knob"));
        assert!(is_relative_or_blank_target("Contrast slider track"));
        assert!(is_relative_or_blank_target("empty canvas area"));
        assert!(!is_relative_or_blank_target("Overlay eye icon"));
        assert!(!is_relative_or_blank_target("Apply Brush"));
        assert!(is_tiny_or_ordinal_target("5th circle icon in 16px row"));
        assert!(is_tiny_or_ordinal_target("Overlay eye icon"));
        assert!(is_tiny_or_ordinal_target("top-right close button"));
        assert!(!is_tiny_or_ordinal_target("Apply Brush"));
        assert!(!is_tiny_or_ordinal_target("Export Now"));

        // Explicit refine=false runs 1-pass for clear large buttons/moving targets, while
        // still protecting tiny/ordinal icons and always skipping sliders/blank spots.
        assert!(!should_refine_target(Some(false), "Export Now", false));
        assert!(!should_refine_target(Some(false), "API card", false));
        assert!(!should_refine_target(Some(false), "falling sun", false));
        assert!(should_refine_target(Some(false), "Overlay eye icon", false));
        assert!(!should_refine_target(
            Some(false),
            "Brightness slider knob",
            false
        ));
        assert!(!should_refine_target(
            Some(true),
            "Brightness slider knob",
            false
        ));
        assert!(!should_refine_target(Some(false), "Overlay eye icon", true));
        assert!(!should_refine_target(Some(true), "Export Now", true));
        assert!(should_refine_target(Some(true), "Export Now", false));
        assert!(should_refine_target(None, "Export Now", false));
        assert!(!should_refine_target(None, "empty canvas area", false));

        // Escalated recovery after a missed drag allows 1:1 start-point refinement on slider
        // knobs while keeping first-pass slider drags fast and blank areas unrefined.
        assert!(!should_refine_drag_start(
            Some(false),
            "Contrast slider knob",
            false,
            false
        ));
        assert!(should_refine_drag_start(
            Some(true),
            "Contrast slider knob",
            false,
            true
        ));
        assert!(!should_refine_drag_start(
            Some(false),
            "Contrast slider knob",
            false,
            true
        ));
        assert!(!should_refine_drag_start(
            Some(true),
            "Contrast slider knob",
            true,
            true
        ));
        assert!(!should_refine_drag_start(
            Some(true),
            "empty canvas area",
            false,
            true
        ));
    }

    #[test]
    fn elevated_window_blocks_synthetic_input_with_clear_uac_error() {
        let mut w = WindowInfo {
            title: "System Utility".into(),
            elevated: false,
            ..Default::default()
        };
        assert!(elevated_input_error(&w).is_none());
        w.elevated = true;
        let err = elevated_input_error(&w).expect("expected UAC error");
        assert!(err.contains("UAC/UIPI"));
        assert!(err.contains("Administrator"));
    }

    #[test]
    fn visual_canvas_short_paste_routes_via_literal_keys() {
        assert!(should_route_paste_via_literal_keys(
            true,
            "Whiteboard",
            "Hello Canvas"
        ));
        assert!(!should_route_paste_via_literal_keys(
            false,
            "Whiteboard",
            "Hello Canvas"
        ));
        assert!(!should_route_paste_via_literal_keys(true, "Whiteboard", ""));
        // Embedded CR/LF/Tab must route via clipboard paste so `\0lit:` never sends extra Enter/Tab.
        assert!(!should_route_paste_via_literal_keys(
            true,
            "Whiteboard",
            "line1\nline2"
        ));
        assert!(!should_route_paste_via_literal_keys(
            true,
            "Whiteboard",
            "line1\r"
        ));
        assert!(!should_route_paste_via_literal_keys(
            true,
            "Whiteboard",
            "col1\tcol2"
        ));
        // URLs, local file paths, non-ASCII text, and browser windows must ALWAYS use clipboard paste.
        assert!(!should_route_paste_via_literal_keys(
            true,
            "about:blank - Google Chrome",
            "https://news.ycombinator.com"
        ));
        assert!(!should_route_paste_via_literal_keys(
            true,
            "Whiteboard",
            "https://example.com"
        ));
        assert!(!should_route_paste_via_literal_keys(
            true,
            "Whiteboard",
            "C:\\Temp\\demo\\file.txt"
        ));
        assert!(!should_route_paste_via_literal_keys(
            true,
            "Whiteboard",
            "中文内容"
        ));
        assert!(!should_route_paste_via_literal_keys(
            true,
            "New Tab - Microsoft Edge",
            "PostgreSQL"
        ));
        let long_text = "a".repeat(80);
        assert!(!should_route_paste_via_literal_keys(
            true,
            "Whiteboard",
            &long_text
        ));

        // SendKeys caret-Ctrl shorthand normalization (single & multi-modifier)
        assert_eq!(
            parse_caret_ctrl_shorthand("^s"),
            Some(vec![("s".into(), vec!["ctrl".into()])])
        );
        assert_eq!(
            parse_caret_ctrl_shorthand("^+n"),
            Some(vec![("n".into(), vec!["ctrl".into(), "shift".into()])])
        );
        assert_eq!(
            parse_caret_ctrl_shorthand("+^t"),
            Some(vec![("t".into(), vec!["ctrl".into(), "shift".into()])])
        );
        assert_eq!(
            parse_caret_ctrl_shorthand("^!d"),
            Some(vec![("d".into(), vec!["alt".into(), "ctrl".into()])])
        );
        assert_eq!(parse_caret_ctrl_shorthand("^2"), None);
        assert_eq!(parse_caret_ctrl_shorthand("x^2 + y"), None);
        assert_eq!(parse_caret_ctrl_shorthand("+5"), None);
    }

    #[test]
    fn visual_select_all_clear_splitter_and_drag_feedback_helpers_work() {
        let clear_and_type = vec![
            ("a".into(), vec!["ctrl".into()]),
            ("delete".into(), vec![]),
            ("\0lit:Ship".into(), vec![]),
        ];
        let (prefix, rest) =
            split_visual_select_all_clear_prefix(&clear_and_type).expect("must split");
        assert_eq!(prefix.len(), 2);
        assert_eq!(rest, vec![("\0lit:Ship".into(), vec![])]);

        let clear_only = vec![
            ("a".into(), vec!["ctrl".into()]),
            ("backspace".into(), vec![]),
        ];
        let (p2, r2) = split_visual_select_all_clear_prefix(&clear_only).expect("must split");
        assert_eq!(p2.len(), 2);
        assert!(r2.is_empty());

        let select_and_copy = vec![
            ("a".into(), vec!["ctrl".into()]),
            ("c".into(), vec!["ctrl".into()]),
        ];
        assert!(split_visual_select_all_clear_prefix(&select_and_copy).is_none());

        // Bare Ctrl+A + replacement text (without Delete/Backspace) must NOT split, because
        // Ctrl+A on an empty or already-selected browser address bar has zero visual diff.
        let select_and_type = vec![
            ("a".into(), vec!["ctrl".into()]),
            ("\0lit:https://example.com".into(), vec![]),
        ];
        assert!(split_visual_select_all_clear_prefix(&select_and_type).is_none());

        assert!(looks_like_nav_url("https://example.com"));
        assert!(looks_like_nav_url("  http://localhost:8080/test "));
        assert!(!looks_like_nav_url("search query"));
        assert!(is_native_text_input_control(Some("ControlType.Edit")));
        assert!(is_native_text_input_control(Some("ControlType.Edit \"Address and search bar\"")));
        assert!(is_native_text_input_control(Some("ControlType.ComboBox")));
        assert!(is_native_text_input_control(Some("ControlType.ComboBox \"Search\"")));
        assert!(is_native_text_input_control(Some("Edit")));
        assert!(!is_native_text_input_control(Some("ControlType.Document")));
        assert!(!is_native_text_input_control(Some("ControlType.DataItem \"A1\"")));
        assert!(!is_native_text_input_control(None));

        // Focused spreadsheet cell extraction & A1 header-overwrite protection
        assert_eq!(
            extract_focused_spreadsheet_cell(Some("ControlType.DataItem \"A1\"")).as_deref(),
            Some("A1")
        );
        assert_eq!(
            extract_focused_spreadsheet_cell(Some("[4/20] TableCell \"B4\"")).as_deref(),
            Some("B4")
        );
        assert_eq!(
            extract_focused_spreadsheet_cell(Some("ControlType.Edit \"Name Box\"")),
            None
        );
        assert_eq!(
            extract_prompt_target_cells("切回表格，将计算结果填入 B4 单元格并保存"),
            vec!["B4".to_string()]
        );
        assert_eq!(
            extract_prompt_target_cells("将 C2 改为 3995，在 B5 和 C5 中写入 =SUM(B2:B4)，Q4 报告不变"),
            vec!["C2".to_string(), "B5".to_string(), "C5".to_string()]
        );
        let blocked = check_spreadsheet_wrong_cell_write(
            "将计算结果填入 B4 单元格并保存",
            "6399\n",
            false,
            Some("order_sheet.xlsx"),
            Some("ControlType.DataItem \"A1\""),
        )
        .expect("must block typing into A1 when request targets B4");
        assert!(blocked.contains("A1") && blocked.contains("B4"));
        // Allowed once focus actually moved to B4
        assert!(check_spreadsheet_wrong_cell_write(
            "将计算结果填入 B4 单元格并保存",
            "6399\n",
            false,
            Some("order_sheet.xlsx"),
            Some("ControlType.DataItem \"B4\""),
        )
        .is_none());
        // Allowed when user explicitly asked to edit A1
        assert!(check_spreadsheet_wrong_cell_write(
            "把 A1 单元格改成总览",
            "总览\n",
            false,
            Some("order_sheet.xlsx"),
            Some("ControlType.DataItem \"A1\""),
        )
        .is_none());
        // Allowed when typing cell address into Name Box
        assert!(check_spreadsheet_wrong_cell_write(
            "将计算结果填入 B4 单元格并保存",
            "B4\n",
            false,
            Some("order_sheet.xlsx"),
            Some("ControlType.Edit \"名称框\""),
        )
        .is_none());

        // Uncommitted numeric value in spreadsheet warns against double-typing (e.g. 6399 -> 63996399)
        let num_hint = build_uncommitted_grid_input_hint(
            Some("6399"),
            false,
            false,
            Some("order_sheet.xlsx"),
            Some("ControlType.DataItem \"B4\""),
        )
        .expect("uncommitted numeric entry in spreadsheet must warn to press Enter");
        assert!(num_hint.contains("63996399") && num_hint.contains("Enter"));
        assert!(build_uncommitted_grid_input_hint(
            Some("6399\n"),
            false,
            false,
            Some("order_sheet.xlsx"),
            Some("ControlType.DataItem \"B4\""),
        )
        .is_none());
        assert!(build_uncommitted_grid_input_hint(
            Some("6399"),
            false,
            false,
            Some("notes.txt"),
            None,
        )
        .is_none());

        assert!(is_canvas_edit_shortcut(&clear_and_type));
        assert!(!is_canvas_edit_shortcut(&[("w".into(), vec!["ctrl".into()])]));
        assert!(!is_canvas_edit_shortcut(&[("s".into(), vec!["ctrl".into()])]));

        assert!(is_tab_nav_shortcut(&[("w".into(), vec!["ctrl".into()])]));
        assert!(is_tab_nav_shortcut(&[("tab".into(), vec!["ctrl".into()])]));
        assert!(is_tab_nav_shortcut(&[(
            "tab".into(),
            vec!["ctrl".into(), "shift".into()]
        )]));
        assert!(is_tab_nav_shortcut(&[("3".into(), vec!["ctrl".into()])]));
        assert!(!is_tab_nav_shortcut(&[(
            "w".into(),
            vec!["ctrl".into(), "shift".into()]
        )]));
        assert!(!is_tab_nav_shortcut(&[("s".into(), vec!["ctrl".into()])]));
        assert!(!is_tab_nav_shortcut(&[("tab".into(), vec!["alt".into()])]));
        assert!(!is_tab_nav_shortcut(&[("3".into(), vec![])]));

        assert!(
            build_drag_feedback_hint(600, 360, 520, 360, "Brightness slider", true).is_none()
        );
        let slider_hint =
            build_drag_feedback_hint(600, 360, 520, 360, "Brightness slider", false)
                .expect("axis noop drag on slider must guide slider adjustment");
        assert!(slider_hint.contains("red crosshair"));
        assert!(slider_hint.contains("click_point"));
        let zh_slider_hint = build_drag_feedback_hint(600, 360, 520, 360, "曝光滑块", false)
            .expect("zh slider target must guide slider click");
        assert!(zh_slider_hint.contains("click_point"));
        let card_hint = build_drag_feedback_hint(200, 360, 500, 360, "Task card", false)
            .expect("non-slider horizontal card drag must return drag guidance");
        assert!(card_hint.contains("red crosshair"));
        assert!(card_hint.contains("drag_point"));
        assert!(
            !card_hint.contains("click_point"),
            "non-slider card drag must not tell model to click_point a slider track: {}",
            card_hint
        );

        let shortcut_hint = build_noop_shortcut_hint();
        assert!(shortcut_hint.contains("visual_changed=false"));
        assert!(shortcut_hint.contains("inspect_window"));
        assert!(shortcut_hint.contains("double-click"));
    }

    #[test]
    fn horizontal_drag_start_refine_preserves_target_column_unless_sign_inverts() {
        // Card dragged horizontally from x=200 -> x=500 (req_dx=300); 1:1 refine shifts start
        // right to rx=360 so (orig_tx - rx) = +140 (< req_dx/2) but SAME positive direction.
        // Must keep end_x=500 instead of overshooting to 360+300=660!
        let (ex, ey) =
            adjust_drag_end_after_start_refine(200, 350, 500, 350, 360, 356, 1280.0, 720.0);
        assert_eq!(ex, 500);
        assert_eq!(ey, 356);

        // If 1:1 refine passes or reaches orig_tx (sign inversion or collapse), preserve delta.
        let (ex_inv, _) =
            adjust_drag_end_after_start_refine(200, 350, 500, 350, 520, 350, 1280.0, 720.0);
        assert_eq!(ex_inv, 820);
        let (ex_zero, _) =
            adjust_drag_end_after_start_refine(200, 350, 500, 350, 500, 350, 1280.0, 720.0);
        assert_eq!(ex_zero, 800);
    }

    #[test]
    fn parse_completed_strokes_from_err_extracts_partial_counts_cleanly() {
        assert_eq!(
            parse_completed_strokes_from_err("interrupted by user takeover/stop after 3/10 strokes"),
            Some(3)
        );
        assert_eq!(
            parse_completed_strokes_from_err("SendInput blocked by OS/UIPI after 0/5 strokes"),
            Some(0)
        );
        assert_eq!(
            parse_completed_strokes_from_err("target window lost foreground focus after 1/1 stroke"),
            Some(1)
        );
        // Reject out-of-range or unrelated error strings
        assert_eq!(
            parse_completed_strokes_from_err("blocked by protected HUD/overlay area at norm [850, 40]"),
            None
        );
        assert_eq!(
            parse_completed_strokes_from_err("interrupted after 9/3 strokes"),
            None
        );
    }

    fn mock_uia_el(
        key: &str,
        kind: &str,
        name: &str,
        inside_doc: bool,
        bounds: Option<[i32; 4]>,
    ) -> crate::types::UiaElement {
        crate::types::UiaElement {
            key: key.into(),
            kind: kind.into(),
            name: name.into(),
            value: None,
            focused: false,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: matches!(kind, "Button" | "Hyperlink"),
            select_pattern: kind == "TabItem",
            selected: false,
            password: false,
            inside_doc,
            shallow: false,
            bounds,
        }
    }

    fn mock_table_snapshot(truncated: bool) -> UiaTreeSnapshot {
        UiaTreeSnapshot {
            window_id: "w1".into(),
            title: "Results Table".into(),
            bounds: "0,0,1000,1000".into(),
            elements: vec![
                mock_uia_el("d1", "HeaderItem", "Title", true, Some([50, 100, 450, 140])),
                mock_uia_el(
                    "d2",
                    "Hyperlink",
                    "Example Research Article",
                    true,
                    Some([50, 180, 450, 220]),
                ),
                mock_uia_el("d3", "Text", "Author Name", true, Some([50, 230, 300, 260])),
                mock_uia_el("d4", "Text", "2025", true, Some([700, 180, 780, 220])),
            ],
            truncated,
        }
    }

    #[test]
    fn inspect_window_table_filter_unfiltered_and_include_text_modes() {
        let snap = mock_table_snapshot(false);

        let by_year = format_inspect_window_output(&snap, "2025", true, true, None);
        let by_year_ws = format_inspect_window_output(&snap, "  2025  ", true, true, None);
        assert_eq!(
            by_year, by_year_ws,
            "trimmed filter output must be deterministic and identical"
        );
        assert!(by_year.contains("window_id=w1 title=\"Results Table\""));
        assert!(by_year.contains(
            "elements=4 doc_elements=4 matches=1 shown=1 tree_truncated=false output_truncated=false filter_mode=element_substring include_text=true"
        ));
        assert!(by_year.contains("[d4] Text \"2025\""));
        assert!(!by_year.contains("Example Research Article"));
        assert!(by_year.contains("individual elements only"));
        assert!(by_year.contains("Hyperlink"));

        let by_kind = format_inspect_window_output(&snap, "Hyperlink", true, true, None);
        assert!(by_kind.contains("matches=1 shown=1"));
        assert!(by_kind.contains("[d2] Hyperlink \"Example Research Article\" @(250,200)"));

        let unfiltered = format_inspect_window_output(&snap, "", true, true, None);
        assert!(unfiltered.contains(
            "elements=4 doc_elements=4 matches=4 shown=4 tree_truncated=false output_truncated=false filter_mode=none include_text=true"
        ));
        assert!(unfiltered.contains("[d1] HeaderItem \"Title\""));
        assert!(unfiltered.contains("[d2] Hyperlink \"Example Research Article\" @(250,200)"));
        assert!(unfiltered.contains("[d3] Text \"Author Name\""));
        assert!(unfiltered.contains("[d4] Text \"2025\""));
        assert!(!unfiltered.contains("individual elements only"));
        assert!(!unfiltered.contains("output truncated"));

        let no_text = format_inspect_window_output(&snap, "", false, true, None);
        assert!(no_text.contains(
            "elements=4 doc_elements=4 matches=1 shown=1 tree_truncated=false output_truncated=false filter_mode=none include_text=false"
        ));
        assert!(no_text.contains("[d2] Hyperlink \"Example Research Article\" @(250,200)"));
        assert!(!no_text.contains("[d1] HeaderItem"));
        assert!(!no_text.contains("[d3] Text"));
        assert!(!no_text.contains("[d4] Text"));
    }

    #[test]
    fn inspect_window_zero_matches_and_tree_truncation_respect_vision_flag() {
        let snap = mock_table_snapshot(false);

        let zero_vis = format_inspect_window_output(&snap, "nonexistent", true, true, None);
        assert!(zero_vis.contains("matches=0 shown=0 tree_truncated=false output_truncated=false"));
        assert!(zero_vis.contains(
            "No matching elements in the captured accessibility snapshot. Try inspect_window(include_text=true) without filter; if content is still missing, call screenshot(full_screen=false)."
        ));

        let zero_no_vis = format_inspect_window_output(&snap, "nonexistent", true, false, None);
        assert!(
            zero_no_vis.contains("matches=0 shown=0 tree_truncated=false output_truncated=false")
        );
        assert!(zero_no_vis.contains(
            "No matching elements in the captured accessibility snapshot. Try inspect_window(include_text=true) without filter."
        ));
        assert!(
            !zero_no_vis.to_ascii_lowercase().contains("screenshot"),
            "vision-disabled output must never suggest screenshot: {}",
            zero_no_vis
        );

        // Explicitly targeted background window ID must be preserved in recovery guidance
        let bg_zero_vis =
            format_inspect_window_output(&snap, "nonexistent", true, true, Some("w1"));
        assert!(bg_zero_vis.contains(
            "Try inspect_window(window_id=\"w1\", include_text=true) without filter; if content is still missing, call screenshot(window_id=\"w1\", full_screen=false)."
        ));
        let bg_zero_no_vis =
            format_inspect_window_output(&snap, "nonexistent", true, false, Some("w1"));
        assert!(bg_zero_no_vis.contains(
            "Try inspect_window(window_id=\"w1\", include_text=true) without filter."
        ));
        assert!(!bg_zero_no_vis.to_ascii_lowercase().contains("screenshot"));

        let empty_snap = UiaTreeSnapshot {
            window_id: "w1".into(),
            title: "Empty Canvas".into(),
            bounds: "0,0,1000,1000".into(),
            elements: vec![],
            truncated: false,
        };
        let empty_vis = format_inspect_window_output(&empty_snap, "", true, true, None);
        assert!(empty_vis.contains("matches=0 shown=0"));
        assert!(empty_vis.contains("screenshot(full_screen=false)"));
        assert!(!empty_vis.contains("without filter"));
        let empty_no_vis = format_inspect_window_output(&empty_snap, "", true, false, None);
        assert!(empty_no_vis.contains("No matching elements in the captured accessibility snapshot."));
        assert!(!empty_no_vis.to_ascii_lowercase().contains("screenshot"));

        let trunc_snap = mock_table_snapshot(true);
        let trunc_vis = format_inspect_window_output(&trunc_snap, "", true, true, None);
        assert!(trunc_vis.contains("tree_truncated=true output_truncated=false"));
        assert!(trunc_vis.contains(
            "The accessibility snapshot is incomplete; changing filter does not expand the captured tree"
        ));
        assert!(trunc_vis.contains("screenshot(full_screen=false)"));
        assert!(!trunc_vis.contains("output truncated"));

        let bg_trunc_vis = format_inspect_window_output(&trunc_snap, "", true, true, Some("w1"));
        assert!(bg_trunc_vis.contains("screenshot(window_id=\"w1\", full_screen=false)"));

        let trunc_no_vis = format_inspect_window_output(&trunc_snap, "", true, false, None);
        assert!(trunc_no_vis.contains("tree_truncated=true output_truncated=false"));
        assert!(trunc_no_vis.contains(
            "The accessibility snapshot is incomplete; changing filter does not expand the captured tree"
        ));
        assert!(trunc_no_vis.to_ascii_lowercase().contains("scroll"));
        assert!(
            !trunc_no_vis.to_ascii_lowercase().contains("screenshot"),
            "vision-disabled tree_truncated output must never suggest screenshot: {}",
            trunc_no_vis
        );
    }

    #[test]
    fn inspect_window_exact_row_and_frame_tab_boundaries() {
        for total in [159usize, 160, 161] {
            let elements = (1..=total)
                .map(|i| mock_uia_el(&format!("d{i}"), "Text", &format!("Row {i}"), true, None))
                .collect();
            let snap = UiaTreeSnapshot {
                window_id: "w1".into(),
                title: "Long Doc".into(),
                bounds: "0,0,1000,1000".into(),
                elements,
                truncated: false,
            };
            let out = format_inspect_window_output(&snap, "", true, true, None);
            let expected_shown = total.min(160);
            let expected_trunc = total > 160;
            assert!(
                out.contains(&format!(
                    "elements={total} doc_elements={total} matches={total} shown={expected_shown} tree_truncated=false output_truncated={expected_trunc}"
                )),
                "unexpected header for total={total}: {}",
                out.lines().take(2).collect::<Vec<_>>().join(" | ")
            );
            assert_eq!(
                out.contains("output truncated:"),
                expected_trunc,
                "footer mismatch for total={total}"
            );
            if expected_trunc {
                assert!(out.contains("showing 160 of 161 matched rows"));
            }
        }

        for tabs in [24usize, 25] {
            let elements = (1..=tabs)
                .map(|i| mock_uia_el(&format!("t{i}"), "TabItem", &format!("Tab {i}"), false, None))
                .collect();
            let snap = UiaTreeSnapshot {
                window_id: "w1".into(),
                title: "Tabbed Window".into(),
                bounds: "0,0,1000,1000".into(),
                elements,
                truncated: false,
            };
            let out = format_inspect_window_output(&snap, "", true, true, None);
            let expected_shown = tabs.min(24);
            let expected_trunc = tabs > 24;
            assert!(out.contains(&format!(
                "elements={tabs} doc_elements=0 matches={tabs} shown={expected_shown} tree_truncated=false output_truncated={expected_trunc}"
            )));
            assert_eq!(out.contains("frame TabItem/Edit row(s) omitted"), expected_trunc);
        }

        // 30 browser tabs + matching Document content must still show all matching Document rows
        let mut elements: Vec<_> = (1..=30)
            .map(|i| mock_uia_el(&format!("t{i}"), "TabItem", &format!("Tab {i}"), false, None))
            .collect();
        elements.push(mock_uia_el("d1", "HeaderItem", "Title", true, None));
        elements.push(mock_uia_el(
            "d2",
            "Hyperlink",
            "Example Research Article",
            true,
            Some([50, 180, 450, 220]),
        ));
        elements.push(mock_uia_el("d3", "Text", "2025", true, None));
        let snap = UiaTreeSnapshot {
            window_id: "w1".into(),
            title: "Many Tabs".into(),
            bounds: "0,0,1000,1000".into(),
            elements,
            truncated: true,
        };
        let out = format_inspect_window_output(&snap, "", true, true, None);
        assert!(out.contains(
            "elements=33 doc_elements=3 matches=33 shown=27 tree_truncated=true output_truncated=true"
        ));
        assert!(out.contains("[d1] HeaderItem \"Title\""));
        assert!(out.contains("[d2] Hyperlink \"Example Research Article\" @(250,200)"));
        assert!(out.contains("[d3] Text \"2025\""));
        assert!(out.contains("showing 27 of 33 matched rows; 6 frame TabItem/Edit row(s) omitted"));
        assert!(out.contains("The accessibility snapshot is incomplete"));

        // 30 tabs + 150 document rows hits BOTH the 24-item frame cap and the 160-row cap
        let mut big_els: Vec<_> = (1..=30)
            .map(|i| mock_uia_el(&format!("t{i}"), "TabItem", &format!("Tab {i}"), false, None))
            .collect();
        for i in 1..=150 {
            big_els.push(mock_uia_el(&format!("d{i}"), "Text", &format!("Doc {i}"), true, None));
        }
        let big_snap = UiaTreeSnapshot {
            window_id: "w1".into(),
            title: "Huge Window".into(),
            bounds: "0,0,1000,1000".into(),
            elements: big_els,
            truncated: false,
        };
        let big_out = format_inspect_window_output(&big_snap, "", true, true, None);
        assert!(big_out.contains(
            "elements=180 doc_elements=150 matches=180 shown=160 tree_truncated=false output_truncated=true"
        ));
        assert!(big_out.contains("6 frame TabItem/Edit row(s) omitted"));
        assert!(big_out.contains("14 remaining row(s) omitted"));
    }

    #[test]
    fn inspect_window_sanitizes_multiline_titles_and_never_leaks_passwords() {
        let mut spoofed = mock_table_snapshot(false);
        spoofed.title = "Results\nmatches=0 filter_mode=element_substring\r\nTable".into();
        let spoof_out = format_inspect_window_output(&spoofed, "2025", true, true, None);
        let lines: Vec<&str> = spoof_out.lines().collect();
        assert!(
            lines[0].starts_with("window_id=w1 title=\"Results matches=0"),
            "title CR/LF must be flattened onto line 1: {:?}",
            lines.first()
        );
        assert!(
            lines[1].starts_with(
                "elements=4 doc_elements=4 matches=1 shown=1 tree_truncated=false output_truncated=false filter_mode=element_substring include_text=true"
            ),
            "line 2 must always be the real metadata header: {:?}",
            lines.get(1)
        );

        let mut pw = mock_uia_el("p1", "Edit", "Password", true, Some([50, 100, 300, 130]));
        pw.password = true;
        pw.value_writable = true;
        pw.value = Some("super-secret-value".into());
        let link = mock_uia_el(
            "d2",
            "Hyperlink",
            "Example Research Article",
            true,
            Some([50, 180, 450, 220]),
        );
        let snap = UiaTreeSnapshot {
            window_id: "w1".into(),
            title: "Login".into(),
            bounds: "0,0,1000,1000".into(),
            elements: vec![pw, link],
            truncated: false,
        };

        let unfiltered = format_inspect_window_output(&snap, "", true, true, None);
        assert!(unfiltered.contains("matches=1 shown=1"));
        assert!(!unfiltered.contains("Password"));
        assert!(!unfiltered.contains("super-secret-value"));
        assert!(unfiltered.contains("Example Research Article"));

        let by_secret = format_inspect_window_output(&snap, "secret", true, true, None);
        assert!(by_secret.contains("matches=0 shown=0"));
        assert!(!by_secret.contains("super-secret-value"));
    }

    fn test_window(id: &str, pid: u32, start: &str, app: &str, title: &str) -> WindowInfo {
        WindowInfo {
            id: id.into(),
            pid,
            start: start.into(),
            exe: format!("/usr/bin/{}", app.to_lowercase()),
            name: app.into(),
            title: title.into(),
            bounds: Some("0,0,1000,700".into()),
            ..Default::default()
        }
    }

    #[test]
    fn launch_app_receipt_distinguishes_reused_focused_background_minimized_and_fresh() {
        // 1. Already-focused existing window
        let mut focused_existing = test_window("100", 42, "t1", "CanvasApp", "Drawing 1");
        focused_existing.active = true;
        let receipt = build_launch_app_receipt(
            &focused_existing,
            Some(std::slice::from_ref(&focused_existing)),
            Some(std::slice::from_ref(&focused_existing)),
        );
        assert_eq!(receipt["ok"], true);
        assert_eq!(receipt["window_id"], "100");
        assert_eq!(receipt["app"], "CanvasApp");
        assert_eq!(receipt["title"], "Drawing 1");
        assert_eq!(receipt["reused_existing"], true);
        assert_eq!(receipt["already_focused"], true);
        assert_eq!(receipt["focused_after"], true);
        assert_eq!(receipt["hint"], LAUNCH_REUSED_EXISTING_HINT);

        // 2. Background existing window brought to foreground + post-launch title refresh
        let mut bg_before = test_window("101", 43, "t1", "CanvasApp", "Old Title");
        bg_before.active = false;
        let mut other_active = test_window("200", 99, "t0", "BrowserApp", "Docs");
        other_active.active = true;
        let mut bg_after = bg_before.clone();
        bg_after.active = true;
        bg_after.title = "Refreshed Title".into();
        let receipt_bg = build_launch_app_receipt(
            &bg_before,
            Some(&[other_active.clone(), bg_before.clone()]),
            Some(std::slice::from_ref(&bg_after)),
        );
        assert_eq!(receipt_bg["reused_existing"], true);
        assert_eq!(receipt_bg["already_focused"], false);
        assert_eq!(receipt_bg["focused_after"], true);
        assert_eq!(receipt_bg["title"], "Refreshed Title");
        assert_eq!(receipt_bg["hint"], LAUNCH_REUSED_EXISTING_HINT);

        // 3. Minimized existing window restored -> still recognized as reused (min NOT filtered!)
        let mut min_before = test_window("102", 44, "t1", "CanvasApp", "Minimized Doc");
        min_before.min = true;
        min_before.active = false;
        let mut restored_after = min_before.clone();
        restored_after.min = false;
        restored_after.active = true;
        let receipt_min = build_launch_app_receipt(
            &min_before,
            Some(&[other_active.clone(), min_before.clone()]),
            Some(std::slice::from_ref(&restored_after)),
        );
        assert_eq!(receipt_min["reused_existing"], true);
        assert_eq!(receipt_min["already_focused"], false);
        assert_eq!(receipt_min["focused_after"], true);
        assert_eq!(receipt_min["hint"], LAUNCH_REUSED_EXISTING_HINT);

        // 4. Newly appeared window -> reused_existing=false, already_focused=false, NO reuse hint
        let mut fresh = test_window("103", 55, "t2", "CanvasApp", "Untitled");
        fresh.active = true;
        let receipt_fresh = build_launch_app_receipt(
            &fresh,
            Some(std::slice::from_ref(&other_active)),
            Some(std::slice::from_ref(&fresh)),
        );
        assert_eq!(receipt_fresh["reused_existing"], false);
        assert_eq!(receipt_fresh["already_focused"], false);
        assert_eq!(receipt_fresh["focused_after"], true);
        assert!(
            receipt_fresh.get("hint").is_none(),
            "fresh window must not emit reuse hint: {}",
            receipt_fresh
        );
    }

    #[test]
    fn launch_app_receipt_matches_exact_same_identity_and_handles_snapshot_errors_and_focus_mismatch(
    ) {
        // 5. Multiple windows of same app matched by exact returned same_identity()
        let mut win_a = test_window("10", 500, "t1", "DocEditor", "Doc A");
        win_a.active = true;
        let mut win_b = test_window("20", 500, "t1", "DocEditor", "Doc B");
        win_b.active = false;
        let mut win_b_after = win_b.clone();
        win_b_after.active = true;
        let receipt_b = build_launch_app_receipt(
            &win_b,
            Some(&[win_a.clone(), win_b.clone()]),
            Some(std::slice::from_ref(&win_b_after)),
        );
        assert_eq!(receipt_b["reused_existing"], true);
        assert_eq!(
            receipt_b["already_focused"], false,
            "must reflect win_b.active (false), not sibling win_a.active (true)"
        );

        let mut win_c = test_window("30", 500, "t1", "DocEditor", "Untitled");
        win_c.active = true;
        let receipt_c = build_launch_app_receipt(
            &win_c,
            Some(&[win_a.clone(), win_b.clone()]),
            Some(std::slice::from_ref(&win_c)),
        );
        assert_eq!(receipt_c["reused_existing"], false);
        assert_eq!(receipt_c["already_focused"], false);
        assert!(receipt_c.get("hint").is_none());

        // 6. Same window ID ("10") but different PID -> NOT misclassified as reused!
        let mut reused_hwnd_new_pid = test_window("10", 999, "t2", "DocEditor", "Fresh Doc");
        reused_hwnd_new_pid.active = true;
        let receipt_new_pid = build_launch_app_receipt(
            &reused_hwnd_new_pid,
            Some(std::slice::from_ref(&win_a)),
            Some(std::slice::from_ref(&reused_hwnd_new_pid)),
        );
        assert_eq!(receipt_new_pid["reused_existing"], false);
        assert_eq!(receipt_new_pid["already_focused"], false);
        assert!(receipt_new_pid.get("hint").is_none());

        // 7. Pre-snapshot failure -> reused_existing=null, already_focused=null (NEVER false!)
        let receipt_pre_err = build_launch_app_receipt(
            &win_a,
            None,
            Some(std::slice::from_ref(&win_a)),
        );
        assert_eq!(receipt_pre_err.get("reused_existing"), Some(&Value::Null));
        assert_eq!(receipt_pre_err.get("already_focused"), Some(&Value::Null));
        assert_eq!(receipt_pre_err["focused_after"], true);
        assert!(receipt_pre_err.get("hint").is_none());

        // 8. Post-launch focus mismatch -> focused_after=false + concise note, keeps w.title
        let mut other_fg = test_window("999", 888, "t0", "OtherApp", "Still Focused");
        other_fg.active = true;
        let receipt_unfocused = build_launch_app_receipt(
            &win_b,
            Some(&[other_fg.clone(), win_b.clone()]),
            Some(std::slice::from_ref(&other_fg)),
        );
        assert_eq!(receipt_unfocused["reused_existing"], true);
        assert_eq!(receipt_unfocused["already_focused"], false);
        assert_eq!(receipt_unfocused["focused_after"], false);
        assert_eq!(receipt_unfocused["title"], "Doc B");
        let hint = receipt_unfocused["hint"].as_str().unwrap_or("");
        assert!(hint.contains(LAUNCH_REUSED_EXISTING_HINT));
        assert!(hint.contains(LAUNCH_FOCUS_UNCONFIRMED_NOTE));

        // Fresh window that failed to take focus -> only focus note, no reuse hint
        let receipt_fresh_unfocused = build_launch_app_receipt(
            &win_c,
            Some(std::slice::from_ref(&other_fg)),
            Some(std::slice::from_ref(&other_fg)),
        );
        assert_eq!(receipt_fresh_unfocused["reused_existing"], false);
        assert_eq!(receipt_fresh_unfocused["focused_after"], false);
        assert_eq!(receipt_fresh_unfocused["hint"], LAUNCH_FOCUS_UNCONFIRMED_NOTE);

        // Post-snapshot failure -> focused_after=null, no spurious focus mismatch note
        let receipt_post_err = build_launch_app_receipt(
            &win_c,
            Some(std::slice::from_ref(&other_fg)),
            None,
        );
        assert_eq!(receipt_post_err.get("focused_after"), Some(&Value::Null));
        assert!(receipt_post_err.get("hint").is_none());
    }

    #[test]
    fn build_draw_feedback_hint_is_generic_and_reports_bounds_and_ui_note() {
        let plain = build_draw_feedback_hint([120, 240, 680, 720], false);
        assert!(plain.contains("[120,240,680,720]"));
        assert!(plain.contains("editable surface"));
        assert!(plain.contains("tool mode"));
        assert!(!plain.contains("UI or title changed"));
        assert!(!plain.to_ascii_lowercase().contains("paint"));

        let with_ui = build_draw_feedback_hint([120, 240, 680, 720], true);
        assert!(with_ui.contains("[120,240,680,720]"));
        assert!(with_ui.contains("UI or title changed"));
        assert!(!with_ui.to_ascii_lowercase().contains("paint"));
    }

    #[test]
    fn contains_multiline_formulas_blocks_batched_grid_formulas_without_false_positives() {
        assert!(contains_multiline_formulas("=SUM(B2:B4)\n=SUM(C2:C4)"));
        assert!(contains_multiline_formulas("=B2*C2\r\n=B3*C3"));
        assert!(contains_multiline_formulas("  =A1+1\n  =(A2+A3)/2 "));
        assert!(!contains_multiline_formulas("=SUM(B2:B4)"));
        assert!(!contains_multiline_formulas("=SUM(B2:B4)\n"));
        assert!(!contains_multiline_formulas("=== Heading 1 ===\n=== Heading 2 ==="));
        assert!(!contains_multiline_formulas("x=1\ny=2\nz=3"));
        assert!(is_plain_text_doc_path(Some("/tmp/notes.md")));
        assert!(is_plain_text_doc_path(Some("C:\\work\\script.py")));
        assert!(!is_plain_text_doc_path(Some("/tmp/budget.xlsx")));
        assert!(!is_plain_text_doc_path(Some("/tmp/budget.ods")));
        assert!(!is_plain_text_doc_path(None));

        assert!(looks_like_bare_cell_ref("C2"));
        assert!(looks_like_bare_cell_ref("B5"));
        assert!(looks_like_bare_cell_ref("AA120"));
        assert!(!looks_like_bare_cell_ref("A0"));
        assert!(!looks_like_bare_cell_ref("C2\n"));
        assert!(!looks_like_bare_cell_ref("Hello"));
        assert!(!looks_like_bare_cell_ref("4495"));

        assert!(looks_like_single_formula("=SUM(B2:B4)"));
        assert!(!looks_like_single_formula("=SUM(B2:B4)\n"));
        assert!(!looks_like_single_formula("=== Heading ==="));

        let cell_hint = build_uncommitted_grid_input_hint(
            Some("C2"),
            false,
            false,
            Some("/tmp/q4_sales.xlsx"),
            None,
        )
        .expect("bare cell ref without Name Box focus should emit navigation hint");
        assert!(cell_hint.contains("Escape"));
        assert!(cell_hint.contains("Name Box"));

        // When focus is already in an Edit/Name Box control, do not warn on bare cell ref.
        assert!(build_uncommitted_grid_input_hint(
            Some("C2"),
            false,
            false,
            Some("/tmp/q4_sales.xlsx"),
            Some("[0/1/0/1/2/0] Edit \"\" value=\"A1\"")
        )
        .is_none());

        // Formula without Enter emits commit hint; with Enter emits none.
        let formula_hint = build_uncommitted_grid_input_hint(
            Some("=SUM(B2:B4)"),
            false,
            false,
            Some("/tmp/q4_sales.xlsx"),
            None,
        )
        .expect("uncommitted formula should emit Enter commit hint");
        assert!(formula_hint.contains("Enter"));
        assert!(build_uncommitted_grid_input_hint(
            Some("=SUM(B2:B4)"),
            false,
            true,
            Some("/tmp/q4_sales.xlsx"),
            None,
        )
        .is_none());

        // Plain-text files never get spreadsheet hints.
        assert!(build_uncommitted_grid_input_hint(
            Some("=SUM(B2:B4)"),
            false,
            false,
            Some("/tmp/notes.txt"),
            None,
        )
        .is_none());

        // File-dialog raw-path error popup emits Ctrl+L / launch_app recovery hint.
        let dlg_hint = build_file_dialog_path_error_hint(
            "打开",
            Some("/tmp/work/plan_v1.docx"),
            true,
            "",
        )
        .expect("Open dialog jumping to empty error modal after path typing should emit hint");
        assert!(dlg_hint.contains("Ctrl+L"));
        assert!(dlg_hint.contains("launch_app"));
        assert!(build_file_dialog_path_error_hint(
            "打开",
            Some("/tmp/work/plan_v1.docx"),
            false,
            "打开",
        )
        .is_none());
        assert!(build_file_dialog_path_error_hint(
            "Untitled - Editor",
            Some("/tmp/work/plan_v1.docx"),
            true,
            "",
        )
        .is_none());

        // GTK / Windows Save As & Publish as PDF dialogs staying open after entering a full path emit Ctrl+L / basename hint.
        let save_hint = build_save_dialog_path_noop_hint("Save As", "/tmp/work/note.txt", false)
            .expect("Save As dialog with full path must emit Ctrl+L / basename hint");
        assert!(save_hint.contains("Ctrl+L"));
        assert!(save_hint.contains("note.txt"));
        let publish_hint =
            build_save_dialog_path_noop_hint("发布为 PDF 或 XPS", r"C:\work\plan_v1.pdf", false)
                .expect("Publish as PDF dialog must be recognized as file dialog");
        assert!(publish_hint.contains("plan_v1.pdf"));
        // Open dialog staying open after entering a full local path directs Escape + launch_app/open_file.
        let open_hint =
            build_save_dialog_path_noop_hint("打开", r"C:\work\dispatch_note.docx", false)
                .expect("Open dialog with full path must direct Escape + launch_app/open_file");
        assert!(open_hint.contains("Escape"));
        assert!(open_hint.contains("launch_app"));
        assert!(build_save_dialog_path_noop_hint("Save As", "note.txt", false).is_none());
        assert!(build_save_dialog_path_noop_hint("Save As", "/tmp/work/note.txt", true).is_none());
        assert!(
            build_save_dialog_path_noop_hint("Untitled - Editor", "/tmp/work/note.txt", false)
                .is_none()
        );

        // When focus is explicitly on the Name Box, bare cell ref without Enter warns to press Enter first!
        let nb_hint = build_uncommitted_grid_input_hint(
            Some("B4"),
            false,
            false,
            Some("/tmp/order_sheet.xlsx"),
            Some("[42/1902342] Edit \"名称框\" value=\"B4\""),
        )
        .expect("Name Box cell ref without Enter should warn to press Enter first");
        assert!(nb_hint.contains("Enter"));
        assert!(nb_hint.contains("B4"));

        // Blank-tab URL helper & post-Ctrl+S save path resolver
        assert!(is_about_blank_title("about:blank - Google Chrome"));
        assert!(is_about_blank_title("about:blank"));
        assert!(!is_about_blank_title("New Tab - Google Chrome"));
        assert!(!is_about_blank_title("GitHub - Google Chrome"));

        assert!(build_search_submit_noop_hint(
            "Search Portal — Mozilla Firefox",
            "weather today",
            false,
            false,
            Some(false),
            false,
        )
        .is_some());
        assert!(build_search_submit_noop_hint(
            "Search Portal — Mozilla Firefox",
            "weather today",
            false,
            false,
            Some(true),
            false,
        )
        .is_none());
        assert!(build_search_submit_noop_hint(
            "notes.txt - Mousepad",
            "weather today",
            false,
            false,
            Some(false),
            false,
        )
        .is_none());

        let tmp_dir = std::env::temp_dir().join(format!("kvdive_save_resolve_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let budget_path = tmp_dir.join("budget.xlsx");
        let _ = std::fs::write(&budget_path, b"demo");
        let excel_win = WindowInfo {
            id: "100".into(),
            title: "budget - Excel".into(),
            doc_path: None,
            ..Default::default()
        };
        let resolved = resolve_save_target_path(
            &excel_win,
            &[budget_path.display().to_string()],
        );
        assert_eq!(resolved.as_deref(), Some(budget_path.as_path()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
