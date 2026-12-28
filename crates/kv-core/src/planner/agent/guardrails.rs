//! Pure, stateless input-chord assembly, target classification, file-lock detection,
//! and destructive-GUI confirmation guardrails for the desktop agent loop.

use crate::types::WindowInfo;
use serde_json::Value;

fn is_standalone_modifier_key(k: &str) -> Option<&'static str> {
    match k.trim().to_lowercase().as_str() {
        "ctrl" | "control" => Some("ctrl"),
        "alt" | "option" | "menu" => Some("alt"),
        "shift" => Some("shift"),
        "win" | "meta" | "super" | "cmd" => Some("win"),
        _ => None,
    }
}

#[inline]
fn chords_has_later_non_lit_hint(idx: usize, len: usize) -> bool {
    idx + 1 < len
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
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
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
        let Some(&last) = parts.last() else {
            return Vec::new();
        };
        let key = last.to_string();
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
/// leading focus/clear/cursor chords run BEFORE literal `text`, while subsequent chords run AFTER.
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

/// Convert short printable ASCII text into direct keyboard chords for fallback typing into
/// pure `<canvas>` or custom inputs that ignore clipboard `Ctrl+V`.
pub(super) fn assemble_literal_char_chords(text: &str) -> Option<Vec<(String, Vec<String>)>> {
    if text.is_empty() || text.len() > 64 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len());
    for ch in text.chars() {
        if ch == ' ' {
            out.push(("space".into(), vec![]));
        } else if ch.is_ascii_uppercase() {
            out.push((ch.to_ascii_lowercase().to_string(), vec!["shift".into()]));
        } else if ch.is_ascii_lowercase()
            || ch.is_ascii_digit()
            || matches!(ch, '-' | '_' | '.' | '/' | ':' | ',' | '=' | '+' | '@' | '#')
        {
            out.push((ch.to_string(), vec![]));
        } else {
            return None;
        }
    }
    Some(out)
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
    let cap_base = cap.split(['(', '（']).next().unwrap_or(&cap).trim();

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

/// Detect click targets that specify empty space or a relative placement offset.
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

/// Detect explicitly tiny, dense, or ordinal-indexed UI targets that always benefit from 1:1 crop refinement.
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

/// Decide whether a `click_point` / `drag_point` call should perform a secondary 1:1 crop refinement pass.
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

pub(crate) fn parse_window_bounds(w: &WindowInfo) -> Option<[i32; 4]> {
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

pub(super) fn extract_at_coords(row: &str) -> Option<(i32, i32)> {
    let idx = row.rfind("@(")?;
    let rest = &row[idx + 2..];
    let end = rest.find(')')?;
    let (xs, ys) = rest[..end].split_once(',')?;
    Some((xs.trim().parse().ok()?, ys.trim().parse().ok()?))
}

pub(super) fn point_matches_ctrl_map(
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

pub(super) fn extract_quoted_control_label(row: &str) -> String {
    if let Some(start) = row.find('"') {
        if let Some(end) = row[start + 1..].find('"') {
            return row[start + 1..start + 1 + end].trim().to_string();
        }
    }
    row.trim().chars().take(48).collect()
}

/// Strip optional `[...]` display brackets copied from `inspect_window` output.
pub(super) fn normalize_control_key(raw: &str) -> &str {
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
    use serde_json::json;

    #[test]
    fn literal_char_chords_handles_ascii_and_rejects_non_ascii() {
        let chords = assemble_literal_char_chords("Ship 2x").unwrap();
        assert_eq!(chords[0], ("s".into(), vec!["shift".into()]));
        assert_eq!(chords[1], ("h".into(), vec![]));
        assert_eq!(chords[4], ("space".into(), vec![]));
        assert_eq!(chords[5], ("2".into(), vec![]));
        assert!(assemble_literal_char_chords("中文").is_none());
        assert!(assemble_literal_char_chords("").is_none());
    }

    #[test]
    fn parse_send_keys_chord_handles_edge_inputs_without_panicking() {
        assert!(parse_send_keys_chord_value(&json!("+++")).is_empty());
        assert_eq!(
            parse_send_keys_chord_value(&json!("Ctrl+Shift+S")),
            vec![("S".into(), vec!["ctrl".into(), "shift".into()])]
        );
    }
}
