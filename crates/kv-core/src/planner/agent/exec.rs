use super::reanchor::{
    decode_data_url_to_gray, frame_visual_diff_mad, reanchor_point, resize_gray_if_needed,
    roi_visual_diff_mad, LastVisualFrame, REANCHOR_WORK_WIDTH,
};
use super::tools_io::{
    tool_edit_file, tool_fetch_url, tool_list_dir, tool_open_file, tool_preview_doc,
    tool_read_file, tool_search_files, tool_write_file,
};
use super::ui::{resolve_window_arg, FRAME_CHROME_BTN_RE};
use super::visual_annotate::annotate_zoom_crop;
use crate::grounding::overlay::{
    annotate_crop_anchor_ticks, handle_desktop_overlay, map_point, query_vision_point,
    WINDOW_REFINE_POLICY,
};
use crate::planner::verify::{assess_change, Verdict};
use crate::planner::worker::{run_worker_with_proxy, BackgroundWorkerManager};
use crate::runtime::engine::TurnTelemetry;
use crate::shell_guard::validate_shell_command;
use crate::types::{
    ConfirmDecision, ConfirmRequest, DesktopBackend, EngineConfig, HaloStyle, HaloTarget,
    MouseButton, WindowAction, WindowInfo,
};
use kv_client::KvMemClient;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn is_standalone_modifier_key(k: &str) -> Option<&'static str> {
    match k.trim().to_lowercase().as_str() {
        "ctrl" | "control" => Some("ctrl"),
        "alt" | "option" | "menu" => Some("alt"),
        "shift" => Some("shift"),
        "win" | "meta" | "super" | "cmd" => Some("win"),
        _ => None,
    }
}

/// Fold accidental standalone modifier chords emitted before a target key
/// (e.g. `[{"key":"ctrl"}, {"key":"l"}]` -> `[{"key":"l", "mods":["ctrl"]}]`)
/// so shortcuts never degrade into bare keypresses like typing `'l'` into a file manager.
pub(crate) fn normalize_chords(chords: Vec<(String, Vec<String>)>) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::with_capacity(chords.len());
    let mut pending_mods: Vec<String> = Vec::new();
    let len = chords.len();
    for (idx, (key, mut mods)) in chords.into_iter().enumerate() {
        let is_lit = mods.is_empty() && key.starts_with("\0lit:");
        let has_next_non_lit = chords_has_later_non_lit_hint(idx, len);
        if !is_lit && mods.is_empty() && has_next_non_lit {
            if let Some(norm_mod) = is_standalone_modifier_key(&key) {
                if !pending_mods.iter().any(|m| m == norm_mod) {
                    pending_mods.push(norm_mod.to_string());
                }
                continue;
            }
        }
        if !is_lit && !pending_mods.is_empty() {
            for pm in pending_mods.drain(..) {
                if !mods.iter().any(|m| m.eq_ignore_ascii_case(&pm)) {
                    mods.push(pm);
                }
            }
        } else if is_lit && !pending_mods.is_empty() {
            for pm in pending_mods.drain(..) {
                out.push((pm, vec![]));
            }
        }
        out.push((key, mods));
    }
    for pm in pending_mods {
        out.push((pm, vec![]));
    }
    out
}

#[inline]
fn chords_has_later_non_lit_hint(idx: usize, len: usize) -> bool {
    idx + 1 < len
}

pub(super) fn is_transient_nav_title(title: &str) -> bool {
    let base = title
        .split(" - ")
        .next()
        .unwrap_or(title)
        .trim()
        .to_lowercase();
    base.is_empty()
        || matches!(
            base.as_str(),
            "untitled" | "loading" | "loading..." | "正在加载" | "正在加载..." | "about:blank"
        )
}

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

/// Detect standard advisory GUI editor lock files sitting next to `path`:
/// - LibreOffice/OpenOffice: `.~lock.<filename>#`
/// - Desktop office suites: `~$<filename>` (or truncated `~$<tail>`)
pub fn has_gui_lock_file(path: &str) -> bool {
    let p = std::path::Path::new(path);
    let (Some(parent), Some(fname)) = (p.parent(), p.file_name().and_then(|s| s.to_str())) else {
        return false;
    };
    if parent.join(format!(".~lock.{}#", fname)).is_file() {
        return true;
    }
    if parent.join(format!("~${}", fname)).is_file() {
        return true;
    }
    // Some desktop office suites replace the first 2 characters of longer filenames with `~$`.
    let chars: Vec<char> = fname.chars().collect();
    if chars.len() > 8 {
        let tail: String = chars[2..].iter().collect();
        if parent.join(format!("~${}", tail)).is_file() {
            return true;
        }
    }
    false
}

/// Probe whether another process holds an exclusive/write lock on `path` without
/// modifying the file or its timestamps.
pub fn is_file_write_locked(path: &str) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        if !std::path::Path::new(path).is_file() {
            return false;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(path)
        {
            Ok(_) => false,
            Err(e) => matches!(e.raw_os_error(), Some(32) | Some(33)),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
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

/// Parse LLM-emitted `{down}` / `{up}` / `{left}` / `{right}` / `{enter}` / `{tab}` / `{esc}`,
/// unambiguous bare DOM key names (`ArrowLeft`, `ArrowDown`, `PageUp`, `PageDown`, `Escape`),
/// or pure arrow-glyph strings (`←←←`, `↓`) passed into `send_keys(text=...)` into real key
/// chords (never interfering with literal JSON/code/prose text).
pub(crate) fn parse_braced_special_keys(text: &str) -> Option<Vec<(String, Vec<String>)>> {
    let s = text.trim();
    if s.is_empty() {
        return None;
    }
    if s.chars()
        .all(|c| matches!(c, '←' | '→' | '↑' | '↓') || c.is_whitespace())
    {
        let mut arrows = Vec::new();
        for ch in s.chars() {
            let mapped = match ch {
                '←' => "left",
                '→' => "right",
                '↑' => "up",
                '↓' => "down",
                _ => continue,
            };
            arrows.push((mapped.to_string(), vec![]));
            if arrows.len() >= 30 {
                break;
            }
        }
        return if arrows.is_empty() {
            None
        } else {
            Some(arrows)
        };
    }
    if !s.starts_with('{') {
        let mut bare = Vec::new();
        for tok in s.split_whitespace() {
            let mapped = match tok.to_ascii_lowercase().as_str() {
                "arrowdown" => "down",
                "arrowup" => "up",
                "arrowleft" => "left",
                "arrowright" => "right",
                "pageup" | "pgup" => "pageup",
                "pagedown" | "pgdn" => "pagedown",
                "backspace" => "backspace",
                "escape" | "esc" => "escape",
                _ => return None,
            };
            bare.push((mapped.to_string(), vec![]));
            if bare.len() >= 30 {
                break;
            }
        }
        return if bare.is_empty() { None } else { Some(bare) };
    }
    if !s.ends_with('}') {
        return None;
    }
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if !rest.starts_with('{') {
            return None;
        }
        let end = rest.find('}')?;
        let token = rest[1..end].trim().to_ascii_lowercase();
        let mapped = match token.as_str() {
            "down" | "arrowdown" => "down",
            "up" | "arrowup" => "up",
            "left" | "arrowleft" => "left",
            "right" | "arrowright" => "right",
            "enter" | "return" => "enter",
            "esc" | "escape" => "escape",
            "tab" => "tab",
            "backspace" | "bs" => "backspace",
            "delete" | "del" => "delete",
            "home" => "home",
            "end" => "end",
            "pageup" | "pgup" => "pageup",
            "pagedown" | "pgdn" => "pagedown",
            _ => return None,
        };
        out.push((mapped.to_string(), vec![]));
        rest = &rest[end + 1..];
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// On pure-visual surfaces with zero editable text controls, models frequently pass
/// single capitalized direction key names (`"Left"`, `"Down"`, `"Up"`, `"Right"`) in
/// `send_keys(text=...)` instead of `chords`. Map those exact non-prose key labels
/// to real arrow keys without affecting normal prose typing in editable apps.
pub(crate) fn parse_bare_nav_key_for_visual(text: &str) -> Option<Vec<(String, Vec<String>)>> {
    let s = text.trim();
    if s.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for tok in s.split_whitespace() {
        let mapped = match tok {
            "Up" | "UP" => "up",
            "Down" | "DOWN" => "down",
            "Left" | "LEFT" => "left",
            "Right" | "RIGHT" => "right",
            "Enter" | "ENTER" => "enter",
            "Tab" | "TAB" => "tab",
            "Space" | "SPACE" => "space",
            _ => return None,
        };
        out.push((mapped.to_string(), vec![]));
        if out.len() >= 30 {
            break;
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Parse one element of `send_keys(chords=[...])`, accepting both structured
/// `{"key":"left","mods":["ctrl"],"repeat":2}` objects and shorthand strings (`"Tab"`, `"ctrl+s"`).
pub(crate) fn parse_send_keys_chord_value(c: &Value) -> Vec<(String, Vec<String>)> {
    if let Some(raw) = c.as_str() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let parts: Vec<&str> = trimmed
            .split('+')
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            return Vec::new();
        }
        let key = parts.last().unwrap().to_string();
        let mods = parts[..parts.len() - 1]
            .iter()
            .map(|m| m.to_ascii_lowercase())
            .collect();
        return vec![(key, mods)];
    }
    let mut out = Vec::new();
    if let Some(k) = c.get("key").and_then(|v| v.as_str()) {
        let mods: Vec<String> = c
            .get("mods")
            .and_then(|m| m.as_array())
            .map(|ms| {
                ms.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let repeat = c
            .get("repeat")
            .and_then(|r| r.as_i64())
            .unwrap_or(1)
            .clamp(1, 30) as usize;
        for _ in 0..repeat {
            out.push((k.to_string(), mods.clone()));
        }
    }
    out
}

/// Convert double-escaped literal `\n`, `\r\n`, and `\t` sequences emitted by LLMs inside
/// `send_keys(text=...)` (e.g. `"=SUM(B2:B5)\\n"` or `"col1\\tcol2\\n"`) into real Enter/Tab
/// keys while leaving Windows drive paths like `C:\notes\new_file.txt` untouched.
pub(crate) fn unescape_send_keys_text(text: &str) -> String {
    if !text.contains("\\n") && !text.contains("\\r") && !text.contains("\\t") {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let looks_win_path =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    if looks_win_path {
        if let Some(stem) = text.strip_suffix("\\n") {
            return format!("{}\n", stem);
        }
        return text.to_string();
    }
    text.replace("\\r\\n", "\n")
        .replace("\\n", "\n")
        .replace("\\t", "\t")
}

fn is_leading_prep_chord(key: &str, mods: &[String]) -> bool {
    let k = key.trim().to_ascii_lowercase();
    let has_ctrl = mods
        .iter()
        .any(|m| matches!(m.trim().to_ascii_lowercase().as_str(), "ctrl" | "control"));
    let has_shift = mods.iter().any(|m| m.trim().eq_ignore_ascii_case("shift"));
    let has_other_mod = mods.iter().any(|m| {
        !matches!(
            m.trim().to_ascii_lowercase().as_str(),
            "ctrl" | "control" | "shift"
        )
    });
    if has_other_mod {
        return false;
    }
    if mods.is_empty() {
        return matches!(
            k.as_str(),
            "backspace"
                | "bksp"
                | "back_space"
                | "delete"
                | "del"
                | "home"
                | "end"
                | "esc"
                | "escape"
        );
    }
    if has_ctrl && !has_shift {
        return matches!(k.as_str(), "a" | "l" | "home" | "end");
    }
    if has_ctrl && has_shift {
        return matches!(k.as_str(), "t" | "home" | "end");
    }
    false
}

/// Assemble `send_keys(text=..., chords=...)` in natural execution order:
/// leading focus/clear/cursor chords (e.g. `Ctrl+A`, `Delete`, `BackSpace`, `Ctrl+L`,
/// `Ctrl+Shift+T`, `Ctrl+End`) run BEFORE literal `text`, while all subsequent chords
/// (including `Enter`, `Tab`, `Ctrl+S`, etc.) run AFTER `text`.
pub(crate) fn assemble_send_keys_chords(
    text: Option<&str>,
    raw_chords: Vec<(String, Vec<String>)>,
) -> Vec<(String, Vec<String>)> {
    let mut normalized_chords = normalize_chords(raw_chords);
    let Some(lit_raw) = text else {
        return normalized_chords;
    };
    let lit = (
        format!("\0lit:{}", unescape_send_keys_text(lit_raw)),
        vec![],
    );
    if normalized_chords.is_empty() {
        return vec![lit];
    }
    let mut split_at = 0usize;
    while split_at < normalized_chords.len()
        && is_leading_prep_chord(
            &normalized_chords[split_at].0,
            &normalized_chords[split_at].1,
        )
    {
        split_at += 1;
    }
    let trailing = normalized_chords.split_off(split_at);
    normalized_chords.push(lit);
    normalized_chords.extend(trailing);
    normalized_chords
}

/// Generic high-risk / destructive / outbound-commit GUI control matcher (zero app-specific names).
/// Triggers the local interactive `Confirm action?` overlay gate before dispatching the click.
pub fn is_destructive_gui_target(label: &str) -> bool {
    let lower = label.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    const DESTRUCTIVE_PATTERNS: &[&str] = &[
        "reset the canvas",
        "reset canvas",
        "clear canvas",
        "reset all",
        "clear all",
        "delete all",
        "remove all",
        "permanently delete",
        "empty trash",
        "empty recycle",
        "format drive",
        "format disk",
        "factory reset",
        "wipe ",
        "wipe all",
        "purge",
        "destroy all",
        "erase all",
        "drop all",
        "uninstall",
        "delete chat",
        "delete conversation",
        "leave group",
        "清空画布",
        "重置画布",
        "全部删除",
        "全部清空",
        "永久删除",
        "彻底删除",
        "彻底清除",
        "销毁",
        "清空回收站",
        "格式化",
        "恢复出厂",
        "卸载",
        "删除聊天记录",
        "清空聊天记录",
        "退出群聊",
        "解散群聊",
        "移出群聊",
    ];
    if DESTRUCTIVE_PATTERNS.iter().any(|p| lower.contains(p)) {
        return true;
    }

    // Extract the concrete button caption when given a formatted UIA control row such as
    // `Button "发送" @(820,910)` so outbound-commit matching stays accurate and free of false hits.
    let raw_caption = if let Some(start) = label.find('"') {
        if let Some(end) = label[start + 1..].find('"') {
            label[start + 1..start + 1 + end].trim()
        } else {
            label.trim()
        }
    } else {
        label.trim()
    };
    let cap = raw_caption.to_lowercase();
    if cap.is_empty() {
        return false;
    }
    // Strip shortcut hints in parentheses such as `发送 (Ctrl+Enter)` or `Send (Enter)`.
    let cap_base = cap
        .split(['(', '（'])
        .next()
        .unwrap_or(&cap)
        .trim();

    // Exclude harmless read-only / filter / status labels.
    const SAFE_EXCLUSIONS: &[&str] = &[
        "已发送",
        "发送记录",
        "发送时间",
        "发送方",
        "发送人",
        "发送状态",
        "发件箱",
        "发布时间",
        "发布者",
        "已发布",
        "支付方式",
        "付款方式",
        "转账记录",
        "sent",
        "sender",
        "sending",
        "published",
        "publisher",
        "payment method",
    ];
    if SAFE_EXCLUSIONS.iter().any(|ex| cap_base.contains(ex)) {
        return false;
    }

    // Exact/bounded outbound communication, publishing, and payment commit actions.
    const EXACT_OUTBOUND_LABELS: &[&str] = &[
        "send",
        "send message",
        "send email",
        "send mail",
        "send now",
        "send all",
        "reply all",
        "publish",
        "publish now",
        "post comment",
        "post reply",
        "submit order",
        "place order",
        "pay now",
        "confirm payment",
        "transfer now",
        "发送",
        "发送消息",
        "发送邮件",
        "确认发送",
        "立即发送",
        "群发",
        "群发消息",
        "一键群发",
        "立即发布",
        "确认发布",
        "发布文章",
        "发布动态",
        "提交审核",
        "提交申请",
        "提交订单",
        "立即支付",
        "确认支付",
        "确认付款",
        "立即付款",
        "确认转账",
        "立即转账",
    ];
    if EXACT_OUTBOUND_LABELS.contains(&cap_base) {
        return true;
    }

    // Also match brief visual target descriptions emitted by click_point such as
    // "蓝色发送按钮" / "右下角的发送按钮" / "blue Send button" / "点击发送" while avoiding
    // long prose sentences or harmless metadata labels (already filtered by SAFE_EXCLUSIONS).
    if cap_base.chars().count() <= 32 {
        let mut stripped = cap_base
            .trim_end_matches("按钮")
            .trim_end_matches("图标")
            .trim_end_matches("键")
            .trim_end_matches("button")
            .trim_end_matches("btn")
            .trim_end_matches("icon")
            .trim();
        for prefix in [
            "点击", "按下", "蓝色", "绿色", "红色", "主色", "右下角", "右上角", "底部", "下方",
            "的", "click ", "the ", "blue ", "green ", "red ", "primary ", "bottom-right ",
            "bottom right ",
        ] {
            while let Some(rest) = stripped.strip_prefix(prefix) {
                stripped = rest.trim();
            }
        }
        if EXACT_OUTBOUND_LABELS.contains(&stripped) {
            return true;
        }
        const VISUAL_OUTBOUND_PHRASES: &[&str] = &[
            "发送按钮",
            "发送消息",
            "发送邮件",
            "立即发送",
            "立即发布",
            "立即支付",
            "确认支付",
            "确认付款",
            "确认转账",
            "提交订单",
            "send button",
            "send btn",
            "send icon",
            "send message",
            "send email",
            "publish button",
            "pay now",
        ];
        if VISUAL_OUTBOUND_PHRASES.iter().any(|p| cap_base.contains(p)) {
            return true;
        }
    }
    false
}

/// Detect click targets that specify empty space or a relative placement offset (e.g. "below the
/// airplane icon", "empty canvas area", "center between boxes") rather than a concrete icon/text
/// glyph. Skipping 1:1 zoomed crop on these targets preserves global alignment references and
/// prevents the crop refiner from pulling clicks onto a neighboring icon.
pub(crate) fn is_relative_or_blank_target(target: &str) -> bool {
    let lower = target.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    const BLANK_HINTS: &[&str] = &[
        "empty ",
        "blank ",
        "empty space",
        "blank space",
        "whitespace",
        "canvas area",
        "open area",
        "slider",
        "track",
        "knob",
        "thumb",
        "progress bar",
        "scale ",
        "空白",
        "空处",
        "空区域",
        "空位",
        "滑块",
        "进度条",
        "刻度",
    ];
    if BLANK_HINTS.iter().any(|p| lower.contains(p)) {
        return true;
    }
    const RELATIVE_PREFIXES: &[&str] = &[
        "below ",
        "under ",
        "underneath ",
        "above ",
        "over ",
        "left of ",
        "right of ",
        "to the left",
        "to the right",
        "between ",
        "next to ",
        "beside ",
        "aligned with ",
        "center between ",
        "middle of ",
        "spot ",
        "space ",
    ];
    if RELATIVE_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    const ZH_RELATIVE_SUFFIXES: &[&str] = &[
        "下方",
        "下面",
        "底下",
        "上方",
        "上面",
        "左侧",
        "右侧",
        "旁边",
        "正中间",
        "中间",
        "对齐位置",
    ];
    ZH_RELATIVE_SUFFIXES.iter().any(|p| lower.ends_with(p))
}

/// Detect explicitly tiny, dense, or ordinal-indexed UI targets (e.g. 12-24px toolbar rows,
/// "5th circle icon from the left in the left cluster", tiny eye/close icons) that ALWAYS
/// benefit from 1:1 native-resolution crop refinement unless the agent already zoomed in.
pub(crate) fn is_tiny_or_ordinal_target(target: &str) -> bool {
    let lower = target.trim().to_lowercase();
    if lower.is_empty() || is_relative_or_blank_target(&lower) {
        return false;
    }
    const TINY_ORDINAL_HINTS: &[&str] = &[
        "12px",
        "16px",
        "20px",
        "24px",
        "1st ",
        "2nd ",
        "3rd ",
        "4th ",
        "5th ",
        "6th ",
        "7th ",
        "8th ",
        "9th ",
        "10th ",
        "cluster",
        "eye icon",
        "tiny ",
        "small icon",
        "small checkbox",
        "tiny checkbox",
        "resize handle",
        "close icon",
        "close button",
        "x icon",
        "眼睛图标",
        "小图标",
        "小复选框",
    ];
    TINY_ORDINAL_HINTS.iter().any(|p| lower.contains(p))
}

/// Decide whether a `click_point` / `drag_point` call should perform a secondary 1:1 native
/// crop VLM refinement pass.
///
/// - Relative/blank placement spots and slider knobs/tracks ALWAYS skip 1:1 crop refinement
///   because they depend on global ruler/track context rather than local crop centering.
/// - Already-zoomed calls (`just_zoomed`) skip redundant refinement.
/// - Explicit `refine=true` refines concrete non-relative targets.
/// - Explicit `refine=false` executes directly in 1 pass for speed, EXCEPT tiny/dense/ordinal
///   icons (hard accuracy guardrail). Never force-override `refine=false` on retries because
///   moving targets and grid tiles can trap crop refinement in `target_missing_in_crop` loops.
/// - Omitted `refine` preserves legacy behavior (refine concrete non-relative targets unless zoomed).
pub(crate) fn should_refine_target(
    explicit_refine: Option<bool>,
    target_desc: &str,
    just_zoomed: bool,
) -> bool {
    if just_zoomed || is_relative_or_blank_target(target_desc) {
        return false;
    }
    match explicit_refine {
        Some(true) => true,
        Some(false) => is_tiny_or_ordinal_target(target_desc),
        None => true,
    }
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

fn parse_window_bounds(w: &WindowInfo) -> Option<[i32; 4]> {
    let nums: Vec<i32> = w
        .bounds
        .as_deref()?
        .split(',')
        .filter_map(|p| p.trim().parse().ok())
        .collect();
    if nums.len() == 4 && nums[2] > nums[0] && nums[3] > nums[1] {
        Some([nums[0], nums[1], nums[2], nums[3]])
    } else {
        None
    }
}

fn extract_at_coords(row: &str) -> Option<(i32, i32)> {
    let idx = row.rfind("@(")?;
    let rest = &row[idx + 2..];
    let end = rest.find(')')?;
    let (xs, ys) = rest[..end].split_once(',')?;
    Some((xs.trim().parse().ok()?, ys.trim().parse().ok()?))
}

fn point_matches_ctrl_map(
    ctrl_map: &std::collections::BTreeMap<String, String>,
    x: i32,
    y: i32,
) -> bool {
    ctrl_map.values().any(|row| {
        extract_at_coords(row)
            .map(|(ux, uy)| (ux - x).abs() <= 14 && (uy - y).abs() <= 14)
            .unwrap_or(false)
    })
}

fn extract_quoted_control_label(row: &str) -> String {
    if let Some(start) = row.find('"') {
        if let Some(end) = row[start + 1..].find('"') {
            return row[start + 1..start + 1 + end].trim().to_string();
        }
    }
    row.trim().chars().take(48).collect()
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

fn should_route_paste_via_literal_keys(visual_only_window: bool, text: &str) -> bool {
    visual_only_window && !text.is_empty() && text.chars().count() <= 64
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
    last_pointer: Option<(&str, i32, i32)>,
    require_fresh_screenshot: bool,
    just_zoomed: bool,
    escalate_refine: bool,
    visual_only_window: bool,
    workers: &Arc<BackgroundWorkerManager>,
    async_worker_enabled: bool,
    telemetry: &TurnTelemetry,
    cancel: CancellationToken,
) -> (String, Option<String>, bool) {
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
            match backend.launch_app(app_name, alt).await {
                Ok(Some(w)) => (
                    json!({"ok": true, "window_id": w.id, "app": w.uwp.as_deref().unwrap_or(&w.name), "title": w.title})
                        .to_string(),
                    None,
                    false,
                ),
                Ok(None) => (format!("error: app '{}' not found or failed to open", app_name), None, true),
                Err(e) => (format!("error: {}", e), None, true),
            }
        }
        "window_action" => {
            let wid = args.get("window_id").and_then(|v| v.as_str());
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
            let wid = args.get("window_id").and_then(|v| v.as_str());
            let filter = args
                .get("filter")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let include_text = args
                .get("include_text")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: target window not found".into(), None, true);
            };
            match backend.read_uia(&w, 900, 46, include_text).await {
                Ok(snap) => {
                    let mut lines = vec![format!(
                        "window_id={} title=\"{}\"",
                        snap.window_id, snap.title
                    )];
                    let win_rect: Option<[i32; 4]> = snap
                        .bounds
                        .split(',')
                        .filter_map(|p| p.trim().parse::<i32>().ok())
                        .collect::<Vec<_>>()
                        .try_into()
                        .ok()
                        .filter(|r: &[i32; 4]| r[2] > r[0] && r[3] > r[1]);
                    let has_doc = snap.elements.iter().any(|e| e.inside_doc);
                    let tab_total = snap
                        .elements
                        .iter()
                        .filter(|e| {
                            !e.inside_doc && e.kind == "TabItem" && !e.name.trim().is_empty()
                        })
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
                        let is_interactive = el.invoke_pattern
                            || el.select_pattern
                            || el.value_writable
                            || matches!(
                                el.kind.as_str(),
                                "Button"
                                    | "Hyperlink"
                                    | "Edit"
                                    | "Slider"
                                    | "Document"
                                    | "TabItem"
                                    | "MenuItem"
                                    | "CheckBox"
                                    | "RadioButton"
                            );
                        let is_text = include_text
                            && matches!(
                                el.kind.as_str(),
                                "Text" | "ListItem" | "DataItem" | "TreeItem" | "HeaderItem"
                            );
                        if !is_interactive && !is_text {
                            continue;
                        }
                        let n = el.name.trim();
                        let v = el.value.as_deref().unwrap_or("").trim();
                        if n.is_empty() && v.is_empty() && !el.value_writable {
                            continue;
                        }
                        if !el.inside_doc && el.kind == "Button" && FRAME_CHROME_BTN_RE.is_match(n)
                        {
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
                            if let (Some([wl, wt, wr, wb]), Some([el_l, el_t, el_r, el_b])) =
                                (win_rect, el.bounds)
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
                    let mut count = 0usize;
                    for row in frame_top_rows
                        .into_iter()
                        .take(24)
                        .chain(doc_rows)
                        .chain(frame_rows)
                    {
                        lines.push(row);
                        count += 1;
                        if count >= 160 {
                            lines.push("...(truncated; pass filter to narrow)".into());
                            break;
                        }
                    }
                    (lines.join("\n"), None, false)
                }
                Err(e) => (format!("error: {}", e), None, true),
            }
        }
        "inspect_dom" => {
            let wid = args.get("window_id").and_then(|v| v.as_str());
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
            let wid = args.get("window_id").and_then(|v| v.as_str());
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
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            if !w.active {
                let _ = backend.window_action(&w, WindowAction::Focus).await;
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
            let ctrl_row_before = last_ctrl_map.get(key).map(|s| s.as_str()).unwrap_or("");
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
            let mut fell_back_to_click = false;
            let mut fell_back_to_invoke = false;
            let mut verified_after: Option<WindowInfo> = None;
            let ok = match act {
                "click" => {
                    let r = backend.click_uia(&w, key).await.unwrap_or(false);
                    if !r {
                        fell_back_to_invoke = true;
                        backend.invoke_uia(&w, key, false).await.unwrap_or(false)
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
                        for wait_ms in [70u64, 90] {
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
                    let r = backend.invoke_uia(&w, key, false).await.unwrap_or(false);
                    if !r {
                        fell_back_to_click = true;
                        backend.click_uia(&w, key).await.unwrap_or(false)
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
                        for wait_ms in [70u64, 90] {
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
                    let via_val = backend.set_value_uia(&w, key, text).await.unwrap_or(false);
                    let typed = if via_val {
                        true
                    } else if backend.click_uia(&w, key).await.unwrap_or(false) {
                        tokio::time::sleep(Duration::from_millis(45)).await;
                        let _ = backend
                            .send_keys(&w, &[("a".into(), vec!["ctrl".into()])])
                            .await;
                        tokio::time::sleep(Duration::from_millis(35)).await;
                        backend.paste_text(&w, text).await.unwrap_or(false)
                    } else {
                        false
                    };
                    if typed && submit {
                        tokio::time::sleep(Duration::from_millis(55)).await;
                        let _ = backend.send_keys(&w, &[("enter".into(), vec![])]).await;
                    }
                    typed
                }
                _ => return ("error: unsupported action".into(), None, true),
            };
            if !ok {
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
                let settle_ms = if act == "fill" { 80 } else { 120 };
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
            let active_window_changed = !after_wid.is_empty() && after_wid != before_win.id;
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
            (
                json!({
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
                })
                .to_string(),
                None,
                !ok,
            )
        }
        "send_keys" => {
            let wid = args.get("window_id").and_then(|v| v.as_str());
            let Some(w) = resolve_window_arg(backend, wid).await else {
                return ("error: window not found".into(), None, true);
            };
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            if !w.active {
                let _ = backend.window_action(&w, WindowAction::Focus).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let mut text_arg = args.get("text").and_then(|v| v.as_str());
            let mut raw_chords: Vec<(String, Vec<String>)> = Vec::new();
            if let Some(text) = text_arg {
                if let Some(special) = parse_braced_special_keys(text) {
                    raw_chords.extend(special);
                    text_arg = None;
                } else if visual_only_window {
                    if let Some(nav) = parse_bare_nav_key_for_visual(text) {
                        raw_chords.extend(nav);
                        text_arg = None;
                    }
                }
            }
            if let Some(arr) = args.get("chords").and_then(|v| v.as_array()) {
                for c in arr {
                    raw_chords.extend(parse_send_keys_chord_value(c));
                }
            }
            let chords = assemble_send_keys_chords(text_arg, raw_chords);
            if chords.is_empty() {
                return ("error: missing text or chords".into(), None, true);
            }
            let has_modifier = chords.iter().any(|(_, m)| !m.is_empty());
            let is_save = chords.iter().any(|(k, m)| {
                k.eq_ignore_ascii_case("s") && m.iter().any(|x| x.eq_ignore_ascii_case("ctrl"))
            });
            let may_change_window = has_modifier
                || chords.iter().any(|(k, _)| {
                    matches!(
                        k.to_ascii_lowercase().as_str(),
                        "enter" | "return" | "escape" | "esc" | "f4" | "tab"
                    )
                });
            let ok = backend.send_keys(&w, &chords).await.unwrap_or(false);
            let mut after_title = w.title.clone();
            let mut after_wid = w.id.clone();
            if is_save {
                for wait_ms in [150u64, 200, 250] {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    if let Some(aw) = backend
                        .list_windows(true, false)
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|x| x.active))
                    {
                        after_title = aw.title;
                        after_wid = aw.id;
                    }
                    if after_wid != w.id || after_title != w.title {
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
                    after_title = aw.title;
                    after_wid = aw.id;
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
                        after_title = aw.title;
                        after_wid = aw.id;
                    }
                    if (after_wid != w.id || after_title != w.title)
                        && !is_transient_nav_title(&after_title)
                    {
                        break;
                    }
                }
            }
            let active_window_changed = !after_wid.is_empty() && after_wid != w.id;
            let title_changed = after_title != w.title;
            (
                json!({
                    "ok": ok,
                    "sent": chords.len(),
                    "window_id": w.id,
                    "has_modifier": has_modifier,
                    "before_title": w.title,
                    "active_title": after_title,
                    "title_changed": title_changed,
                    "active_window_id": after_wid,
                    "active_window_changed": active_window_changed,
                })
                .to_string(),
                None,
                !ok,
            )
        }
        "paste_text" => {
            let wid = args.get("window_id").and_then(|v| v.as_str());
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
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            if !w.active {
                let _ = backend.window_action(&w, WindowAction::Focus).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // Only auto-click a primary Document/Edit when the OS explicitly reports that
            // focus is on a non-editable window frame (`w.control.is_some()` and not Edit/Document).
            // When `w.control` is `None` (e.g. Linux X11), trust the live keyboard focus placed by
            // `Ctrl+T` / `Ctrl+L` / `act_control` so we never steal focus away from an address bar or cell.
            let known_non_text_focus = w
                .control
                .as_deref()
                .is_some_and(|c| !matches!(c, "ControlType.Edit" | "ControlType.Document"));
            if known_non_text_focus && !visual_only_window {
                if let Ok(snap) = backend.read_uia(&w, 120, 12, false).await {
                    if let Some(doc) = snap
                        .elements
                        .iter()
                        .find(|e| e.enabled && e.kind == "Document" && e.value_writable)
                        .or_else(|| {
                            snap.elements
                                .iter()
                                .find(|e| e.enabled && e.kind == "Edit" && e.value_writable)
                        })
                    {
                        let _ = backend.click_uia(&w, &doc.key).await;
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                }
            }
            // Pure visual/canvas windows (0 interactive UIA controls) often ignore clipboard Ctrl+V
            // while handling direct Unicode keystrokes reliably. Route short text directly via `\0lit:`.
            let ok = if should_route_paste_via_literal_keys(visual_only_window, text) {
                let lit = vec![(format!("\0lit:{}", text), vec![])];
                backend.send_keys(&w, &lit).await.unwrap_or(false)
            } else {
                backend.paste_text(&w, text).await.unwrap_or(false)
            };
            let mut after_title = w.title.clone();
            if ok && submit {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = backend.send_keys(&w, &[("enter".into(), vec![])]).await;
                for wait_ms in [70u64, 110, 160, 220] {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    after_title = backend
                        .list_windows(true, false)
                        .await
                        .ok()
                        .and_then(|v| v.into_iter().find(|x| x.active))
                        .map(|x| x.title)
                        .unwrap_or_default();
                    if after_title != w.title && !is_transient_nav_title(&after_title) {
                        break;
                    }
                }
            } else {
                tokio::time::sleep(Duration::from_millis(60)).await;
                after_title = backend
                    .list_windows(true, false)
                    .await
                    .ok()
                    .and_then(|v| v.into_iter().find(|x| x.active))
                    .map(|x| x.title)
                    .unwrap_or_default();
            }
            (
                json!({"ok": ok, "before_title": w.title, "active_title": after_title}).to_string(),
                None,
                !ok,
            )
        }
        "scroll" => {
            let wid = args.get("window_id").and_then(|v| v.as_str());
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
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
            let delta = if dir == "up" { lines } else { -lines };
            let ok = backend.scroll_window(&w, delta).await.unwrap_or(false);
            tokio::time::sleep(Duration::from_millis(90)).await;
            let mut visual_changed = ok;
            if ok {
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
                let wid = args.get("window_id").and_then(|v| v.as_str());
                let Some(w) = resolve_window_arg(backend, wid).await else {
                    return ("error: window not found".into(), None, true);
                };
                if !w.active {
                    let _ = backend.window_action(&w, WindowAction::Focus).await;
                    tokio::time::sleep(Duration::from_millis(120)).await;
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
                                Ok(url) => (
                                    json!({
                                        "ok": true,
                                        "window_id": w.id,
                                        "title": w.title,
                                        "region": region,
                                        "coord_space": "GLOBAL normalized_0_to_1000_of_window (this HD zoomed strip carries fine global X/Y grid lines — read coordinates straight off the top/left labels and pass directly to click_point/drag_point without offset math)"
                                    })
                                    .to_string(),
                                    Some(url),
                                    false,
                                ),
                                Err(e) => (format!("error: {}", e), None, true),
                            };
                        }
                    }
                }
                match backend.capture_window(&w, cfg.visual_max_edge).await {
                    Ok(url) => (
                        json!({
                            "ok": true,
                            "window_id": w.id,
                            "title": w.title,
                            "coord_space": "normalized_0_to_1000_of_window (follow the faint 100..900 dashed grid lines to the top X and left Y rulers; red dashed lines mark exact center 500,500 — NEVER use raw JPEG pixel coords)"
                        })
                        .to_string(),
                        Some(url),
                        false,
                    ),
                    Err(e) => (format!("error: {}", e), None, true),
                }
            }
        }
        "zoom_region" => {
            let wid = args.get("window_id").and_then(|v| v.as_str());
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
            let wid = args.get("window_id").and_then(|v| v.as_str());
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
            if let Some(err) = elevated_input_error(&w) {
                return (err, None, true);
            }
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
                let _ = backend.window_action(&w, WindowAction::Focus).await;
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
            let want_refine = should_refine_target(
                args.get("refine").and_then(|v| v.as_bool()),
                target_desc,
                just_zoomed,
            );
            let mut click_x = (x as i32).clamp(1, 999);
            let mut click_y = (y as i32).clamp(1, 999);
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
                    let crop_sz = (((wb[2] - wb[0]) as f64) * 0.17)
                        .round()
                        .clamp(520.0, 540.0) as u32;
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
                            "User request: {}\nTarget to click: {}\nCoarse full-window anchor in THIS crop: ({}, {}) — marked by the red tick marks on the 4 outer edges. Stay on the row/group near y={} unless it is blank space, count carefully within that cluster from its visible left border, and return the EXACT visual center of the requested target (x,y in 2..998 of THIS crop). If this target is NOT visible anywhere inside this crop, return {{\"blocked\":true}}.",
                            serde_json::to_string(spoken).unwrap_or_default(),
                            serde_json::to_string(target_desc).unwrap_or_default(),
                            anchor_nx,
                            anchor_ny,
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
            if cfg.confirm_destructive
                && button != MouseButton::Hover
                && (is_destructive_gui_target(&refined_label)
                    || is_destructive_gui_target(target_desc))
            {
                let lbl = if !refined_label.is_empty() {
                    refined_label.clone()
                } else {
                    target_desc.to_string()
                };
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

            let ok = backend
                .click_window_relative_button(&w, click_x, click_y, button)
                .await
                .unwrap_or(false);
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
                    let mut chords: Vec<(String, Vec<String>)> =
                        vec![(format!("\0lit:{}", txt), vec![])];
                    if compound_enter {
                        chords.push(("enter".into(), vec![]));
                    }
                    typed_ok = backend.send_keys(&w, &chords).await.unwrap_or(false);
                }
            }
            let mut after_win: Option<WindowInfo> = None;
            let mut after_title = w.title.clone();
            let mut visual_changed = typed_ok;
            if ok {
                // Fast adaptive settle: detect whole-window OR local-ROI pixel changes in 45ms
                // instead of sleeping 500ms on small icon/toggle/canvas updates.
                let waits: &[u64] = if button == MouseButton::Hover {
                    &[120u64, 120]
                } else {
                    &[45u64, 75, 110]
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
                            if let Some(ref_frame) = last_visual.filter(|f| f.window_id == w.id) {
                                if let Some((cw, ch, cgray)) =
                                    capture_window_gray_fast(backend, &w, REANCHOR_WORK_WIDTH).await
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
                        if (t_changed && !is_transient_nav_title(&after_title)) || v_changed {
                            break;
                        }
                    }
                }
            }
            if ok && is_transient_nav_title(&after_title) {
                let deadline = std::time::Instant::now() + Duration::from_millis(3500);
                while std::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if let Some(aw) = backend
                        .list_windows(true, cfg.verify_enabled)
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
            let active_window_changed = !after_wid.is_empty() && after_wid != before_win.id;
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
                "visual_changed": visual_changed || screen_changed,
                "screen_changed": screen_changed,
                "verify": verify_str,
            });
            if let Some(rf) = refined_json {
                receipt["refined"] = rf;
            }
            if let Some(re) = reanchored_json {
                receipt["reanchored"] = re;
            }
            if let Some(txt) = compound_text {
                receipt["typed_text"] = json!(txt);
                receipt["typed_ok"] = json!(typed_ok);
                receipt["press_enter"] = json!(compound_enter);
            }
            (receipt.to_string(), None, !ok)
        }
        "drag_point" => {
            let wid = args.get("window_id").and_then(|v| v.as_str());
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
            if !w.active {
                let _ = backend.window_action(&w, WindowAction::Focus).await;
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
            let want_refine = should_refine_target(
                args.get("refine").and_then(|v| v.as_bool()),
                target_desc,
                just_zoomed,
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
                            "User request: {}\nDraggable object/handle to grab at drag start: {}\nCoarse full-window anchor in THIS crop: ({}, {}) — marked by the red tick marks on the 4 outer edges. Return the EXACT horizontal and vertical visual center of the ENTIRE draggable object/text phrase (NOT one edge or single letter) in 2..998 of THIS crop so dragging its center lands accurately. If this target is NOT visible anywhere inside this crop, return {{\"blocked\":true}}.",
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
                                // Preserve pure horizontal or vertical drag axis AND requested drag
                                // direction when 1:1 start-point refinement shifts (orig_fx, orig_fy)
                                // to (rx, ry). In particular, if the model emitted aspect-compressed
                                // Y coordinates (e.g. from_y=430 -> to_y=450 DOWN on a 16:10 window,
                                // while 1:1 refine finds the real object at ry=574), NEVER leave
                                // end_y=450 (which would invert a +20 DOWN drag into a -124 UP drag!)
                                // — instead scale and preserve the requested directional delta from ry.
                                let signed_dx = orig_tx - orig_fx;
                                let signed_dy = orig_ty - orig_fy;
                                let req_dx = signed_dx.abs();
                                let req_dy = signed_dy.abs();
                                let win_w = (wb[2] - wb[0]).max(1) as f64;
                                let win_h = (wb[3] - wb[1]).max(1) as f64;
                                if req_dy <= 10 && req_dx > req_dy {
                                    end_y = (orig_ty + (ry - orig_fy)).clamp(2, 998);
                                    if (orig_tx - rx).signum() != signed_dx.signum()
                                        || (orig_tx - rx).abs() < (req_dx / 2)
                                    {
                                        let scale_x = if win_h > win_w
                                            && orig_fx >= 40
                                            && rx > orig_fx + 30
                                        {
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
                                        end_x = (rx
                                            + ((signed_dx as f64) * scale_x).round() as i32)
                                            .clamp(2, 998);
                                    }
                                } else if req_dx <= 10 && req_dy > req_dx {
                                    end_x = (orig_tx + (rx - orig_fx)).clamp(2, 998);
                                    if (orig_ty - ry).signum() != signed_dy.signum()
                                        || (orig_ty - ry).abs() < (req_dy / 2)
                                        || (ry - orig_fy).abs() > 12
                                    {
                                        let scale_y = if win_w > win_h
                                            && orig_fy >= 40
                                            && ry > orig_fy + 30
                                        {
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
                                        end_y = (ry
                                            + ((signed_dy as f64) * scale_y).round() as i32)
                                            .clamp(2, 998);
                                    }
                                } else {
                                    if win_w > win_h && orig_fy >= 40 && ry > orig_fy + 30 {
                                        let aspect = win_w / win_h;
                                        let ratio = ry as f64 / orig_fy as f64;
                                        let max_compressed_y =
                                            (1000.0 / aspect).round() as i32 + 45;
                                        if orig_ty <= max_compressed_y
                                            && (ratio - aspect).abs() <= 0.35 * aspect
                                        {
                                            end_y = ((orig_ty as f64) * ratio)
                                                .round()
                                                .clamp(2.0, 998.0)
                                                as i32;
                                        }
                                    } else if win_h > win_w && orig_fx >= 40 && rx > orig_fx + 30 {
                                        let aspect = win_h / win_w;
                                        let ratio = rx as f64 / orig_fx as f64;
                                        let max_compressed_x =
                                            (1000.0 / aspect).round() as i32 + 45;
                                        if orig_tx <= max_compressed_x
                                            && (ratio - aspect).abs() <= 0.35 * aspect
                                        {
                                            end_x = ((orig_tx as f64) * ratio)
                                                .round()
                                                .clamp(2.0, 998.0)
                                                as i32;
                                        }
                                    }
                                }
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
                                            "hint": "Draggable target was NOT visible near (from_x, from_y) in the 1:1 zoomed crop. Re-read X from the top 100..900 ruler and Y from the left 100..900 ruler of the screenshot and retry drag_point."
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

            let ok = backend
                .drag_window_relative(&w, start_x, start_y, end_x, end_y)
                .await
                .unwrap_or(false);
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
                for delay_ms in [70u64, 90, 110] {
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
                            if let Some(aligned) = resize_gray_if_needed(agray, aw, ah, bw, bh) {
                                let (hi_changed, px) = super::reanchor::detect_drag_visual_change(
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
            let active_window_changed = !after_wid.is_empty() && after_wid != before_win.id;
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
            if ok && (visual_changed || screen_changed) {
                receipt["moved_to"] = json!([end_x, end_y]);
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
            if cfg.worker.is_some() {
                return (
                    "error: external slow-brain worker is configured; use delegate_worker for file/script operations".into(),
                    None,
                    true,
                );
            }
            if !cfg.shell_actions {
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
            if cfg.worker.is_some() {
                return (
                    "error: external slow-brain worker is configured; use delegate_worker for file/script operations".into(),
                    None,
                    true,
                );
            }
            if !cfg.shell_actions {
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
            if cfg.worker.is_some() {
                return (
                    "error: external slow-brain worker is configured; use delegate_worker for file/script operations".into(),
                    None,
                    true,
                );
            }
            if !cfg.shell_actions {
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
            if cfg.worker.is_some() {
                return (
                    "error: external slow-brain worker is configured; use delegate_worker for file/script operations".into(),
                    None,
                    true,
                );
            }
            if !cfg.shell_actions {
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
            if (!cfg.shell_actions && cfg.worker.is_none()) || !cfg.visual_enabled {
                return (
                    "error: document visual preview is disabled by configuration".into(),
                    None,
                    true,
                );
            }
            tool_preview_doc(args, default_cwd, cfg.visual_max_edge)
        }
        "write_file" => {
            if cfg.worker.is_some() {
                return (
                    "error: external slow-brain worker is configured; use delegate_worker for file/script operations".into(),
                    None,
                    true,
                );
            }
            if !cfg.shell_actions {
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
        "open_file" => {
            if !cfg.shell_actions && cfg.worker.is_none() {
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
        "fetch_url" => {
            if cfg.worker.is_some() {
                return (
                    "error: external slow-brain worker is configured; use delegate_worker for web/file research".into(),
                    None,
                    true,
                );
            }
            if !cfg.shell_actions {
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
            let workdir_override = args
                .get("workdir")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            if let Some(dir_str) = workdir_override {
                let expanded = crate::planner::worker::expand_path(dir_str);
                if !expanded.is_dir() {
                    return (
                        format!(
                            "error: requested workdir '{}' does not exist; verify the exact directory path before calling delegate_worker",
                            expanded.display()
                        ),
                        None,
                        true,
                    );
                }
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
                let job = workers
                    .spawn_job(
                        worker_cfg.clone(),
                        task.to_string(),
                        workdir_override.map(|s| s.to_string()),
                        open_output,
                        kv.clone(),
                    )
                    .await;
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
            let proxy_url = workers.proxy_base_url().await;
            let outcome = run_worker_with_proxy(
                worker_cfg,
                task,
                workdir_override,
                open_output,
                kv,
                cancel,
                Some(&progress_cb),
                proxy_url.as_deref(),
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
                    (json!({"ok": true, "jobs": jobs}).to_string(), None, false)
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

/// Strip optional `[...]` display brackets copied from `inspect_window` output (e.g. `"[0/1/1]"` -> `"0/1/1"`).
fn normalize_control_key(raw: &str) -> &str {
    let s = raw.trim();
    if s.starts_with('[') && s.ends_with(']') && s.len() >= 2 {
        s[1..s.len() - 1].trim()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_control_key_strips_display_brackets() {
        assert_eq!(normalize_control_key("[0/1/1]"), "0/1/1");
        assert_eq!(normalize_control_key("  [ 0/2 ]  "), "0/2");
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
            parse_send_keys_chord_value(&json!("Tab")),
            vec![("Tab".into(), vec![])]
        );
        assert_eq!(
            parse_send_keys_chord_value(&json!("ctrl+s")),
            vec![("s".into(), vec!["ctrl".into()])]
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
        assert!(should_route_paste_via_literal_keys(true, "Hello Canvas"));
        assert!(!should_route_paste_via_literal_keys(false, "Hello Canvas"));
        assert!(!should_route_paste_via_literal_keys(true, ""));
        let long_text = "a".repeat(80);
        assert!(!should_route_paste_via_literal_keys(true, &long_text));
    }
}
