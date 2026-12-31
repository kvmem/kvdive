use super::guardrails::is_file_write_locked;
use crate::types::{DesktopBackend, UiaTreeSnapshot, WindowInfo};
use regex::Regex;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::sync::LazyLock;

pub(super) static FRAME_CHROME_BTN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:system|close(?:\s+\d+\s+tabs?|\s+tab)?|minimize|maximize|restore|关闭(?:\s*\d+\s*个?标签页?|\s*标签页?)?|最小化|最大化|还原)$",
    )
    .unwrap()
});

static BROWSER_EXT_PERM_NOISE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)[\s,，\-–—·:：\(（]*(?:(?:有权|有權|需要|请求|請求|无法|無法|无需|無需)(?:访问此网站|存取這個網站|存取此網站)|可以读取和(?:更改|修改)网站数据|(?:has|wants)\s+access\s+to\s+this\s+site|can\s+read\s+and\s+change\s+site\s+data|no\s+access\s+needed)[\)）\s.。]*",
    )
    .unwrap()
});

/// Strip noisy browser-extension permission tooltip suffixes (e.g. `有权访问此网站` /
/// `has access to this site`) from non-document window toolbar/frame controls so they do not add
/// zero-value clutter or prime false privacy refusals, while leaving webpage document text intact.
pub(super) fn clean_control_name(raw: &str, inside_doc: bool) -> Cow<'_, str> {
    let trimmed = raw.trim();
    if inside_doc || trimmed.is_empty() || !BROWSER_EXT_PERM_NOISE_RE.is_match(trimmed) {
        return Cow::Borrowed(trimmed);
    }
    let cleaned = BROWSER_EXT_PERM_NOISE_RE
        .replace_all(trimmed, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned = cleaned
        .trim_matches(|c: char| matches!(c, '-' | '–' | '—' | ',' | '，' | ':' | '：' | '·'))
        .trim()
        .to_string();
    Cow::Owned(cleaned)
}

pub fn format_context_hint(focused: Option<&WindowInfo>, others: &[WindowInfo]) -> String {
    let mut parts = Vec::new();
    if let Some(f) = focused {
        let mut s = format!(
            "[Focused window: id={} pid={} app={} title=\"{}\"",
            f.id,
            f.pid,
            f.uwp.as_deref().unwrap_or(&f.name),
            f.title.chars().take(90).collect::<String>()
        );
        if let Some(dir) = &f.folder {
            s.push_str(&format!(" folder=\"{}\"", dir));
        }
        if !f.selected_files.is_empty() {
            let sel: Vec<String> = f
                .selected_files
                .iter()
                .take(8)
                .map(|p| format!("\"{}\"", p))
                .collect();
            s.push_str(&format!(" selected_files=[{}]", sel.join(", ")));
        }
        if let Some(fp) = &f.doc_path {
            s.push_str(&format!(" file=\"{}\"", fp));
            if is_file_write_locked(fp) {
                s.push_str(" locked=true");
            }
        }
        if f.elevated {
            s.push_str(" elevated=true(UAC_BLOCKS_INPUT)");
        }
        s.push(']');
        parts.push(s);
    }
    if !others.is_empty() {
        let names: Vec<String> = others
            .iter()
            .take(4)
            .map(|w| {
                let mut item = format!(
                    "{}({}:{}",
                    w.id,
                    w.uwp.as_deref().unwrap_or(&w.name),
                    w.title.chars().take(30).collect::<String>()
                );
                if let Some(fp) = &w.doc_path {
                    item.push_str(&format!(" file=\"{}\"", fp));
                    if is_file_write_locked(fp) {
                        item.push_str(" locked=true");
                    }
                }
                if w.elevated {
                    item.push_str(" elevated=true");
                }
                item.push(')');
                item
            })
            .collect();
        parts.push(format!("[Other visible windows: {}]", names.join(", ")));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("[Desktop context]\n{}", parts.join("\n"))
    }
}

pub fn format_agent_prewarm_context(
    focused: Option<&WindowInfo>,
    others: &[WindowInfo],
    snap: Option<&UiaTreeSnapshot>,
) -> String {
    let base = format_context_hint(focused, others);
    let Some(s) = snap else {
        return base;
    };
    let ctrls = format_visible_controls(s, 128);
    if ctrls.is_empty() {
        return base;
    }
    if base.is_empty() {
        format!("[Visible controls]\n{}", ctrls)
    } else {
        format!("{}\n[Visible controls]\n{}", base, ctrls)
    }
}

pub(super) fn has_substantive_controls_in_snap(snap: &UiaTreeSnapshot) -> bool {
    let mut interactive = 0usize;
    for el in &snap.elements {
        if !el.enabled || el.password {
            continue;
        }
        let n = clean_control_name(&el.name, el.inside_doc);
        if !el.inside_doc && el.kind == "Button" && FRAME_CHROME_BTN_RE.is_match(&n) {
            continue;
        }
        let is_fillable_doc = crate::grounding::surface::is_fillable_document(el);
        if is_fillable_doc {
            // A single fillable rich-text Document is itself a substantive interactive surface
            // (matching Compact Planner's `has_substantive_controls`).
            return true;
        }
        let is_ctrl = if el.kind == "Document" {
            false
        } else {
            el.invoke_pattern
                || el.select_pattern
                || el.value_writable
                || matches!(
                    el.kind.as_str(),
                    "Button"
                        | "Hyperlink"
                        | "Edit"
                        | "ComboBox"
                        | "Slider"
                        | "TabItem"
                        | "MenuItem"
                        | "CheckBox"
                        | "RadioButton"
                )
        };
        if is_ctrl && (!n.is_empty() || el.value_writable) {
            interactive += 1;
            if interactive >= 2 {
                return true;
            }
        }
    }
    false
}

/// Format interactive accessibility controls into compact reading-order lines with exact `[key]`
/// IDs, `[tab i/N]` indices, checkbox/selection states, and normalized `@(x,y)` 0..1000 positions.
pub fn format_visible_controls(snap: &UiaTreeSnapshot, max_items: usize) -> String {
    let rows = project_control_rows(snap);
    if rows.is_empty() {
        return String::new();
    }
    let total = rows.len();
    let mut lines: Vec<String> = rows
        .into_iter()
        .take(max_items)
        .map(|(_, line)| line)
        .collect();
    if total > max_items || snap.truncated {
        let extra = total.saturating_sub(max_items);
        if extra > 0 {
            lines.push(format!(
                "...({} more controls truncated out of {}; call inspect_window(filter=...) or screenshot()+click_point() for elements below)",
                extra, total
            ));
        } else {
            lines.push("...(more controls; call inspect_window(filter=...) or scroll)".into());
        }
    }
    lines.join("\n")
}

pub(crate) fn project_control_rows(snap: &UiaTreeSnapshot) -> Vec<(String, String)> {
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
        .filter(|e| !e.inside_doc && e.enabled && e.kind == "TabItem" && !e.name.trim().is_empty())
        .count();
    let mut tab_idx = 0usize;
    let mut frame_top: Vec<(String, String)> = Vec::new();
    type SurfaceControlRow = (Option<(i32, i32)>, usize, String, String);
    let mut surface_items: Vec<SurfaceControlRow> = Vec::new();
    let mut frame_rest: Vec<(String, String)> = Vec::new();

    for el in &snap.elements {
        if !el.enabled || el.password {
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
                        | "ComboBox"
                        | "Slider"
                        | "TabItem"
                        | "MenuItem"
                        | "CheckBox"
                        | "RadioButton"
                )
        };
        if !is_interactive {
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
        let mut tag = String::new();
        if !el.inside_doc && el.kind == "TabItem" {
            tab_idx += 1;
            tag = if el.selected {
                format!(" [tab {}/{} selected]", tab_idx, tab_total.max(tab_idx))
            } else {
                format!(" [tab {}/{}]", tab_idx, tab_total.max(tab_idx))
            };
        } else if el.kind == "TabItem" && el.selected {
            tag = " [selected]".into();
        } else if el.kind == "CheckBox" {
            tag = if el.selected {
                " [checked]".into()
            } else {
                " [unchecked]".into()
            };
        } else if el.kind == "RadioButton" && el.selected {
            tag = " [selected]".into();
        }

        let name_clip: String = n.chars().take(84).collect();
        let val_clip: String = v.chars().take(84).collect();
        let is_surface = el.inside_doc || (!has_doc && el.kind != "TabItem");
        let mut norm_xy: Option<(i32, i32)> = None;
        let pos_tag = if is_surface {
            if let (Some([wl, wt, wr, wb]), Some([el_l, el_t, el_r, el_b])) = (win_rect, el.bounds)
            {
                let cx = ((el_l + el_r) / 2 - wl) * 1000 / (wr - wl);
                let cy = ((el_t + el_b) / 2 - wt) * 1000 / (wb - wt);
                if (0..=1000).contains(&cx) && (0..=1000).contains(&cy) {
                    norm_xy = Some((cx, cy));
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
                el.key, el.kind, tag, name_clip, val_clip, pos_tag
            )
        } else {
            format!(
                "[{}] {}{} \"{}\"{}",
                el.key, el.kind, tag, name_clip, pos_tag
            )
        };

        if is_surface {
            let ord = surface_items.len();
            surface_items.push((norm_xy, ord, el.key.clone(), row));
        } else if el.kind == "TabItem" || el.kind == "Edit" {
            frame_top.push((el.key.clone(), row));
        } else if frame_rest.len() < 16 {
            frame_rest.push((el.key.clone(), row));
        }
    }

    // Adaptive 2D reading-order sort: cluster controls whose vertical center y lies
    // within 18/1000 of the row anchor into one visual row, then sort left-to-right by x.
    // Avoids interleaving adjacent dense toolbar/table rows (~28-46px apart on 1080p).
    let mut with_xy: Vec<((i32, i32), usize, String, String)> = Vec::new();
    let mut without_xy: Vec<(usize, String, String)> = Vec::new();
    for (xy, ord, k, r) in surface_items {
        if let Some(p) = xy {
            with_xy.push((p, ord, k, r));
        } else {
            without_xy.push((ord, k, r));
        }
    }
    with_xy.sort_by_key(|&((cx, cy), ord, _, _)| (cy, cx, ord));
    let mut i = 0usize;
    while i < with_xy.len() {
        let row_y = with_xy[i].0 .1;
        let mut j = i + 1;
        while j < with_xy.len() && (with_xy[j].0 .1 - row_y).abs() <= 18 {
            j += 1;
        }
        with_xy[i..j].sort_by_key(|&((cx, _), ord, _, _)| (cx, ord));
        i = j;
    }

    frame_top
        .into_iter()
        .take(24)
        .chain(with_xy.into_iter().map(|(_, _, k, r)| (k, r)))
        .chain(without_xy.into_iter().map(|(_, k, r)| (k, r)))
        .chain(frame_rest)
        .collect()
}

pub(super) fn snapshot_control_map(
    snap: &UiaTreeSnapshot,
) -> std::collections::BTreeMap<String, String> {
    project_control_rows(snap).into_iter().collect()
}

pub(super) fn extract_focused_control(snap: &UiaTreeSnapshot) -> Option<String> {
    let mut best: Option<&crate::types::UiaElement> = None;
    let mut best_rank = 0u8;
    for el in &snap.elements {
        if !el.focused || el.password {
            continue;
        }
        let rank = match el.kind.as_str() {
            "Edit" | "ComboBox" | "Slider" | "DataItem" => 3,
            "Button" | "CheckBox" | "RadioButton" | "TabItem" | "MenuItem" | "ListItem"
            | "TreeItem" | "Hyperlink" | "Document" => 2,
            _ => 1,
        };
        if rank >= best_rank {
            best = Some(el);
            best_rank = rank;
        }
    }
    let el = best?;
    let clean_name = clean_control_name(&el.name, el.inside_doc);
    let name: String = clean_name.chars().take(60).collect();
    let val_clean = clean_control_name(el.value.as_deref().unwrap_or(""), el.inside_doc);
    let val_len = val_clean.chars().count();
    let val: String = val_clean.chars().take(60).collect();
    if !val.is_empty() && val != name {
        Some(format!(
            "[{}] {} \"{}\" value=\"{}\" (len={})",
            el.key, el.kind, name, val, val_len
        ))
    } else if !name.is_empty() {
        Some(format!("[{}] {} \"{}\"", el.key, el.kind, name))
    } else {
        Some(format!("[{}] {}", el.key, el.kind))
    }
}

static OVERLAY_DISMISS_BTN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:not\s+now|never(?:\s+translate)?|no\s+thanks?|dismiss|later|remind\s+me\s+later|got\s+it|close(?:\s+(?:banner|popup|dialog|notification|bar|panel|translation))?|skip|暂不|以后再说|永不|不再提示|不了|忽略|关闭(?:提示|弹窗|横幅|翻译)?|知道了|我知道了)$",
    )
    .unwrap()
});

static MODAL_CHOOSER_CONFIRM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:just\s+once|once|always|open|ok|continue|select|use\s+this\s+app|仅一次|始终|打开|确定|继续|选择)$",
    )
    .unwrap()
});

static TAB_TITLE_QUOTED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\]\s+TabItem\b[^"]*"([^"]+)""#).unwrap()
});

static BTN_LABEL_QUOTED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\]\s+Button\b[^"]*"([^"]+)""#).unwrap()
});

/// Detect a newly appeared dismissible floating popup/banner (e.g. translation bubble, cookie bar,
/// notification toast) in `ui_added`, returning the exact dismiss button row if found.
pub(crate) fn detect_obstructing_overlay_dismiss(ui_added: &[String]) -> Option<String> {
    if ui_added.len() < 2 {
        return None;
    }
    for row in ui_added {
        if let Some(caps) = BTN_LABEL_QUOTED_RE.captures(row) {
            let label = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
            if !label.is_empty() && OVERLAY_DISMISS_BTN_RE.is_match(label) {
                return Some(row.clone());
            }
        }
    }
    None
}

/// Detect an OS modal chooser dialog (e.g. file-association / app-picker modal) that took focus
/// with selectable items and a confirm button (`Just once` / `Always` / `Open` / `OK`).
pub(crate) fn detect_modal_chooser_hint(dialog_controls: &[String]) -> Option<String> {
    if dialog_controls.len() < 2 {
        return None;
    }
    let has_selector = dialog_controls.iter().any(|r| {
        r.contains("] ListItem ")
            || r.contains("] RadioButton ")
            || r.contains("] DataItem ")
            || r.contains("] TreeItem ")
    });
    if !has_selector {
        return None;
    }
    let mut confirm_btns = Vec::new();
    for row in dialog_controls {
        if let Some(caps) = BTN_LABEL_QUOTED_RE.captures(row) {
            let label = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
            if !label.is_empty() && MODAL_CHOOSER_CONFIRM_RE.is_match(label) {
                confirm_btns.push(row.clone());
                if confirm_btns.len() >= 2 {
                    break;
                }
            }
        }
    }
    if confirm_btns.is_empty() {
        return None;
    }
    Some(format!(
        "A modal chooser dialog took focus. Select the target app/item in `dialog_controls` and click {} (or press Enter) on `active_window_id` instead of acting on the blocked parent window.",
        confirm_btns.join(" or ")
    ))
}

/// Return any non-blank tab titles that appear more than once in `live_tabs` (e.g. restored
/// session tabs sharing the same filename as a newly opened document).
pub(crate) fn detect_duplicate_tab_titles(live_tabs: &[String]) -> Vec<String> {
    let mut counts: std::collections::BTreeMap<String, (usize, String)> =
        std::collections::BTreeMap::new();
    for row in live_tabs {
        if let Some(caps) = TAB_TITLE_QUOTED_RE.captures(row) {
            let title = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
            let low = title.to_ascii_lowercase();
            if title.is_empty()
                || matches!(
                    low.as_str(),
                    "new tab" | "untitled" | "blank" | "新标签页" | "无标题"
                )
            {
                continue;
            }
            let entry = counts.entry(low).or_insert_with(|| (0, title.to_string()));
            entry.0 += 1;
        }
    }
    counts
        .into_values()
        .filter(|(c, _)| *c >= 2)
        .map(|(_, orig)| orig)
        .collect()
}

pub(crate) async fn attach_ui_diff(
    backend: &dyn DesktopBackend,
    last_ctrl_map: &mut std::collections::BTreeMap<String, String>,
    last_active_win_id: &mut String,
    out_text: &mut String,
) {
    let _ = attach_ui_diff_with_options(
        backend,
        last_ctrl_map,
        last_active_win_id,
        None,
        None,
        out_text,
        true,
        None,
    )
    .await;
}

/// Returns `(ctrl_map_fresh, active_win_queried)` where `ctrl_map_fresh` is `true` when
/// `last_ctrl_map` was freshly populated from a successful UIA read of the current active window,
/// and `active_win_queried` is `true` when `list_windows(true, false)` returned an active window
/// (so callers know whether `last_active_win` was already refreshed from live OS state).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn attach_ui_diff_with_options(
    backend: &dyn DesktopBackend,
    last_ctrl_map: &mut std::collections::BTreeMap<String, String>,
    last_active_win_id: &mut String,
    last_active_win: Option<&mut Option<WindowInfo>>,
    target_win: Option<&WindowInfo>,
    out_text: &mut String,
    baseline_pre_step: bool,
    hold_guard: Option<(&crate::runtime::engine::TurnTelemetry, u64)>,
) -> (bool, bool) {
    let Ok(mut parsed) = serde_json::from_str::<Value>(out_text) else {
        return (false, false);
    };
    let Some(obj) = parsed.as_object_mut() else {
        return (false, false);
    };
    let Some(active_win) = backend
        .list_windows(true, false)
        .await
        .ok()
        .and_then(|v| v.into_iter().find(|w| w.active && !w.min && !w.id.is_empty()))
    else {
        return (false, false);
    };
    let session_window_switched = if let Some(prev_win) = last_active_win
        .as_deref()
        .and_then(|slot| slot.as_ref())
    {
        !active_win.same_identity(prev_win)
    } else {
        !last_active_win_id.is_empty() && active_win.id != *last_active_win_id
    };
    *last_active_win_id = active_win.id.clone();
    if let Some(prev_slot) = last_active_win {
        *prev_slot = Some(active_win.clone());
    }
    let receipt_ok = obj.get("ok").and_then(|v| v.as_bool()) == Some(true);
    let target_wid = obj
        .get("window_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let matches_tool_target = if let Some(tw) = target_win {
        active_win.same_identity(tw)
    } else {
        let recycled_id_reported = obj
            .get("active_window_changed")
            .and_then(|v| v.as_bool())
            == Some(true)
            && obj.get("active_window_id").and_then(|v| v.as_str())
                == Some(active_win.id.as_str());
        !recycled_id_reported
            && target_wid
                .as_deref()
                .is_some_and(|tid| tid == active_win.id)
    };
    // Detect departure from a confirmed input/action target even if focus returned to the prior
    // session window A after targeting window B. Exclude `window_action(close)` receipts so
    // background close results keep their own target's `dialog_controls` intact.
    let is_window_close_receipt =
        obj.get("action").and_then(|v| v.as_str()) == Some("close");
    let departed_confirmed_target =
        receipt_ok && !is_window_close_receipt && target_wid.is_some() && !matches_tool_target;
    let window_context_changed = session_window_switched || departed_confirmed_target;
    // Distinguish a tool focusing its own inactive target window (`session_window_switched`
    // with `matches_tool_target == true`) from focus switching AWAY from the tool's target.
    let switched_away_from_target = window_context_changed && !matches_tool_target;

    if window_context_changed {
        // Invalidate the previous window's control baseline immediately so a subsequent
        // failed UIA read never leaves stale controls from another window in `last_ctrl_map`.
        last_ctrl_map.clear();
    }

    let hold_clean_for_verify = || {
        hold_guard.is_none_or(|(t, exp)| !t.is_soft_held() && t.soft_hold_epoch() == exp)
    };
    let mut receipt_mutated = false;
    if switched_away_from_target {
        receipt_mutated = true;
        obj.insert("active_window_id".into(), json!(active_win.id));
        obj.insert("active_window_title".into(), json!(active_win.title));
        obj.insert("active_window_changed".into(), json!(true));
        if obj.contains_key("active_title") {
            obj.insert("active_title".into(), json!(active_win.title));
        }
        if obj.contains_key("title_changed") {
            obj.insert("title_changed".into(), json!(false));
        }
        if obj
            .get("hint")
            .and_then(|v| v.as_str())
            .is_some_and(|h| h.contains("Enter was already dispatched"))
        {
            obj.remove("hint");
        }
        if receipt_ok
            && hold_clean_for_verify()
            && obj.get("effect_verified").and_then(|v| v.as_bool()) == Some(false)
        {
            obj.insert("effect_verified".into(), json!(true));
        }
        if let Some(ref dp) = active_win.doc_path {
            obj.insert("active_doc_path".into(), json!(dp));
        }
    } else {
        if !obj.contains_key("active_window_id") {
            obj.insert("active_window_id".into(), json!(active_win.id));
            receipt_mutated = true;
        }
        // Refresh same-window identity, change flags, and title fields together so returning
        // to the target window or reverting a temporary title between executor poll and UI diff
        // never leaves stale titles, stale `effect_verified`, or missing submit hints.
        if matches_tool_target {
            let wid_stale = obj.get("active_window_id").and_then(|v| v.as_str())
                != Some(active_win.id.as_str())
                || obj.get("active_window_changed").and_then(|v| v.as_bool()) == Some(true);
            let before_t = obj
                .get("before_title")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let late_title_changed = !active_win.title.is_empty()
                && before_t
                    .as_deref()
                    .is_some_and(|bt| active_win.title != bt);
            let title_stale = obj
                .get("active_title")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t != active_win.title)
                || obj
                    .get("active_window_title")
                    .and_then(|v| v.as_str())
                    .is_some_and(|t| t != active_win.title)
                || obj
                    .get("title_changed")
                    .and_then(|v| v.as_bool())
                    .is_some_and(|tc| tc != late_title_changed);
            if wid_stale || title_stale || late_title_changed {
                receipt_mutated = true;
                obj.insert("active_window_id".into(), json!(active_win.id));
                if obj.contains_key("active_window_changed") {
                    obj.insert("active_window_changed".into(), json!(false));
                }
                if obj.contains_key("active_title") {
                    obj.insert("active_title".into(), json!(active_win.title));
                }
                if obj.contains_key("active_window_title") {
                    obj.insert("active_window_title".into(), json!(active_win.title));
                }
                if obj.contains_key("title_changed") {
                    obj.insert("title_changed".into(), json!(late_title_changed));
                }
                if late_title_changed {
                    if obj
                        .get("hint")
                        .and_then(|v| v.as_str())
                        .is_some_and(|h| h.contains("Enter was already dispatched"))
                    {
                        obj.remove("hint");
                    }
                    if receipt_ok
                        && hold_clean_for_verify()
                        && obj.get("effect_verified").and_then(|v| v.as_bool()) == Some(false)
                    {
                        obj.insert("effect_verified".into(), json!(true));
                    }
                } else {
                    // Focus returned to the unchanged target or a temporary title reverted:
                    // recompute `effect_verified` and restore the post-submit hint if needed.
                    if obj.contains_key("effect_verified") {
                        let vis_true = obj
                            .get("visual_changed")
                            .and_then(|v| v.as_bool())
                            == Some(true);
                        obj.insert("effect_verified".into(), json!(receipt_ok && vis_true));
                    }
                    if obj.get("submit_dispatched").and_then(|v| v.as_bool()) == Some(true)
                        && !obj.contains_key("hint")
                    {
                        obj.insert(
                            "hint".into(),
                            json!("Enter was already dispatched by paste_text(submit=true), though the window title has not changed yet. Check page or window state before pressing Enter again."),
                        );
                    }
                }
            }
        }
    }

    // Folder/file-manager windows can contain hundreds of shell list items; keep
    // `last_active_win_id` synced above so switching OUT of a folder window into a newly opened
    // app or modal chooser reliably triggers `session_window_switched`, while skipping heavy UIA crawls.
    if active_win.folder.is_some() {
        if receipt_mutated {
            *out_text = parsed.to_string();
        }
        return (false, true);
    }

    let Ok(snap) = backend.read_uia(&active_win, 360, 28, false).await else {
        if receipt_mutated {
            *out_text = parsed.to_string();
        }
        return (false, true);
    };
    if let Some(fc) = extract_focused_control(&snap) {
        obj.insert("focused_control".into(), json!(fc));
    }
    let cur_rows = project_control_rows(&snap);
    let mut next_map = std::collections::BTreeMap::new();
    if window_context_changed {
        // A new dialog, modal, or newly focused window is now active — surface its interactive
        // controls when focus switched away from the tool's target window, and establish a fresh
        // baseline without pretending every existing control is a post-input diff.
        let mut dialog_ctrls = Vec::new();
        let mut live_tabs = Vec::new();
        for (k, row) in cur_rows {
            if row.contains("] TabItem ") && live_tabs.len() < 12 {
                live_tabs.push(row.clone());
            }
            if dialog_ctrls.len() < 32 {
                dialog_ctrls.push(row.clone());
            }
            next_map.insert(k, row);
        }
        *last_ctrl_map = next_map;
        let surface_new_window_controls = switched_away_from_target
            || (session_window_switched
                && obj.get("still_open").and_then(|v| v.as_bool()) == Some(true));
        if surface_new_window_controls && !dialog_ctrls.is_empty() {
            if let Some(hint) = detect_modal_chooser_hint(&dialog_ctrls) {
                obj.insert("modal_focus_hint".into(), json!(hint));
            }
            obj.insert("dialog_controls".into(), json!(dialog_ctrls));
        } else if session_window_switched && !dialog_ctrls.is_empty() {
            let preview: Vec<String> = dialog_ctrls.into_iter().take(24).collect();
            obj.insert("window_controls".into(), json!(preview));
        }
        if !live_tabs.is_empty() && surface_new_window_controls {
            let dup_tabs = detect_duplicate_tab_titles(&live_tabs);
            if !dup_tabs.is_empty() {
                obj.insert(
                    "duplicate_tabs_warning".into(),
                    json!(format!(
                        "Multiple tabs share the same title ({}). Older restored session tabs can point to stale files; verify the active tab's content or check the newest tab before editing and saving.",
                        dup_tabs.join(", ")
                    )),
                );
            }
            obj.insert("open_tabs".into(), json!(live_tabs));
        }
        *out_text = parsed.to_string();
        return (true, true);
    }

    let had_baseline = !last_ctrl_map.is_empty();
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut removed_tabs = Vec::new();
    let mut live_tabs = Vec::new();
    let mut tab_mutated = false;
    for (k, row) in cur_rows {
        let is_tab = row.contains("] TabItem ");
        if is_tab && live_tabs.len() < 12 {
            live_tabs.push(row.clone());
        }
        match last_ctrl_map.get(&k) {
            None => {
                if is_tab {
                    tab_mutated = true;
                }
                if added.len() < 20 {
                    added.push(row.clone());
                }
            }
            Some(prev) if prev != &row => {
                if is_tab {
                    tab_mutated = true;
                }
                if changed.len() < 12 {
                    changed.push(row.clone());
                }
            }
            _ => {}
        }
        next_map.insert(k, row);
    }
    for (old_k, old_row) in last_ctrl_map.iter() {
        if !next_map.contains_key(old_k) && old_row.contains("] TabItem ") {
            tab_mutated = true;
            if removed_tabs.len() < 8 {
                removed_tabs.push(old_row.clone());
            }
        }
    }
    *last_ctrl_map = next_map;
    if !added.is_empty() {
        if let Some(dismiss_row) = detect_obstructing_overlay_dismiss(&added) {
            obj.insert("overlay_popup_detected".into(), json!(true));
            obj.insert(
                "overlay_dismiss_hint".into(),
                json!(format!(
                    "An unexpected popup/banner appeared ({}). Dismiss it FIRST (click {} or press Escape) before continuing on the underlying page.",
                    dismiss_row, dismiss_row
                )),
            );
        }
        obj.insert("ui_added".into(), json!(added));
    }
    if !changed.is_empty() {
        obj.insert("ui_changed".into(), json!(changed));
    }
    if receipt_ok
        && baseline_pre_step
        && hold_clean_for_verify()
        && had_baseline
        && (!added.is_empty() || !changed.is_empty())
        && obj.get("effect_verified").and_then(|v| v.as_bool()) == Some(false)
    {
        obj.insert("effect_verified".into(), json!(true));
    }
    if !removed_tabs.is_empty() {
        obj.insert("ui_removed_tabs".into(), json!(removed_tabs));
    }
    let title_changed = obj
        .get("title_changed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !live_tabs.is_empty() && (tab_mutated || title_changed) {
        let dup_tabs = detect_duplicate_tab_titles(&live_tabs);
        if !dup_tabs.is_empty() {
            obj.insert(
                "duplicate_tabs_warning".into(),
                json!(format!(
                    "Multiple tabs share the same title ({}). Verify you are editing the current workspace tab (not a stale restored session tab) before saving.",
                    dup_tabs.join(", ")
                )),
            );
        }
        obj.insert("open_tabs".into(), json!(live_tabs));
    }
    *out_text = parsed.to_string();
    (true, true)
}

pub(crate) async fn resolve_window_arg(
    backend: &dyn DesktopBackend,
    window_id: Option<&str>,
) -> Option<WindowInfo> {
    let rows = backend.list_windows(false, false).await.ok()?;
    if let Some(id) = window_id.filter(|s| !s.is_empty()) {
        if let Some(found) = rows.into_iter().find(|w| w.id == id) {
            return Some(found);
        }
        // Fallback to foreground query so an untitled/modal `active_window_id` surfaced by
        // `attach_ui_diff` (via `list_windows(true, false)`) is never rejected as "window not found".
        if let Ok(fg_rows) = backend.list_windows(true, false).await {
            if let Some(found) = fg_rows.into_iter().find(|w| w.id == id) {
                return Some(found);
            }
        }
        None
    } else {
        rows.into_iter().find(|w| w.active && !w.min)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_context_hint_includes_selected_files_and_elevation() {
        let focused = WindowInfo {
            id: "42".into(),
            pid: 900,
            name: "explorer".into(),
            title: "Docs".into(),
            active: true,
            folder: Some("D:\\work\\docs".into()),
            selected_files: vec![
                "D:\\work\\docs\\report.pdf".into(),
                "D:\\work\\docs\\notes.md".into(),
            ],
            elevated: true,
            ..Default::default()
        };
        let hint = format_context_hint(Some(&focused), &[]);
        assert!(hint.contains("folder=\"D:\\work\\docs\""));
        assert!(hint.contains("selected_files=[\"D:\\work\\docs\\report.pdf\", \"D:\\work\\docs\\notes.md\"]"));
        assert!(hint.contains("elevated=true(UAC_BLOCKS_INPUT)"));
    }

    #[test]
    fn project_control_rows_marks_tab_items_consistently_for_open_tabs_tracking() {
        let mk_tab = |key: &str, name: &str, selected: bool| crate::types::UiaElement {
            key: key.into(),
            kind: "TabItem".into(),
            name: name.into(),
            value: None,
            focused: selected,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: false,
            select_pattern: true,
            selected,
            password: false,
            inside_doc: false,
            shallow: true,
            bounds: Some([0, 0, 180, 34]),
        };
        let snap = UiaTreeSnapshot {
            window_id: "1".into(),
            title: "Gamma - Browser".into(),
            bounds: "0,0,1000,700".into(),
            elements: vec![
                mk_tab("t1", "Alpha", false),
                mk_tab("t2", "Gamma", true),
            ],
            truncated: false,
        };
        let rows = project_control_rows(&snap);
        let tab_rows: Vec<&String> = rows
            .iter()
            .filter_map(|(_, r)| r.contains("] TabItem ").then_some(r))
            .collect();
        assert_eq!(tab_rows.len(), 2);
        assert!(tab_rows[0].contains("Alpha"));
        assert!(tab_rows[1].contains("selected") && tab_rows[1].contains("Gamma"));
    }

    #[test]
    fn overlay_modal_and_duplicate_tab_detectors_are_generic_and_precise() {
        let popup_added = vec![
            r#"[c1] ComboBox "Translate from English" @(720,120)"#.to_string(),
            r#"[c2] Button "Translate" @(780,170)"#.to_string(),
            r#"[c3] Button "Not now" @(840,170)"#.to_string(),
        ];
        let dismiss = detect_obstructing_overlay_dismiss(&popup_added)
            .expect("must detect dismissible popup");
        assert!(dismiss.contains("Not now"));
        assert!(detect_obstructing_overlay_dismiss(&[r#"[c3] Button "Not now""#.into()]).is_none());

        let chooser = vec![
            r#"[l1] ListItem "Text Editor" @(420,380)"#.to_string(),
            r#"[l2] ListItem "Code Editor" @(420,440)"#.to_string(),
            r#"[b1] Button "Just once" @(560,620)"#.to_string(),
            r#"[b2] Button "Always" @(430,620)"#.to_string(),
        ];
        let hint = detect_modal_chooser_hint(&chooser).expect("must detect OS app chooser");
        assert!(hint.contains("Just once"));
        assert!(detect_modal_chooser_hint(&[
            r#"[b1] Button "OK""#.into(),
            r#"[b2] Button "Cancel""#.into(),
        ])
        .is_none());

        let tabs = vec![
            r#"[t1] TabItem [tab 1/3] "release_summary.txt""#.to_string(),
            r#"[t2] TabItem [tab 2/3] "release_brief.txt""#.to_string(),
            r#"[t3] TabItem [tab 3/3 selected] "release_summary.txt""#.to_string(),
            r#"[t4] TabItem [tab 4/4] "New Tab""#.to_string(),
            r#"[t5] TabItem [tab 5/5] "New Tab""#.to_string(),
        ];
        let dups = detect_duplicate_tab_titles(&tabs);
        assert_eq!(dups, vec!["release_summary.txt".to_string()]);
    }

    #[test]
    fn document_precedence_hides_readonly_action_doc_and_keeps_standalone_editable_doc_substantive() {
        // 1. Read-only Document with invoke_pattern=true (e.g. AT-SPI n_act > 0) must NOT be
        // advertised in visible controls or counted as a substantive interactive control.
        let ro_action_doc = crate::types::UiaElement {
            key: "ro_doc".into(),
            kind: "Document".into(),
            name: "Web Article".into(),
            enabled: true,
            invoke_pattern: true,
            bounds: Some([0, 80, 1200, 760]),
            ..Default::default()
        };
        let ro_snap = UiaTreeSnapshot {
            window_id: "1".into(),
            title: "Web Article".into(),
            bounds: "0,0,1200,800".into(),
            elements: vec![ro_action_doc],
            truncated: false,
        };
        assert!(!has_substantive_controls_in_snap(&ro_snap));
        assert!(project_control_rows(&ro_snap).is_empty());

        // 2. Single standalone editable Document (even unnamed, no other controls) IS substantive
        // and projected cleanly.
        let solo_editor = crate::types::UiaElement {
            key: "ed_doc".into(),
            kind: "Document".into(),
            name: String::new(),
            enabled: true,
            text_editable: true,
            bounds: Some([0, 40, 900, 680]),
            ..Default::default()
        };
        let editor_snap = UiaTreeSnapshot {
            window_id: "2".into(),
            title: "Untitled".into(),
            bounds: "0,0,900,700".into(),
            elements: vec![solo_editor],
            truncated: false,
        };
        assert!(has_substantive_controls_in_snap(&editor_snap));
        let rows = project_control_rows(&editor_snap);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "ed_doc");

        // 3. Standalone fillable Document named "Close"/"System"/"Restore" must NOT be stripped
        // by frame-chrome Button regex.
        let named_editor = crate::types::UiaElement {
            key: "doc_close".into(),
            kind: "Document".into(),
            name: "Close".into(),
            enabled: true,
            text_editable: true,
            bounds: Some([0, 40, 900, 680]),
            ..Default::default()
        };
        let named_snap = UiaTreeSnapshot {
            window_id: "3".into(),
            title: "Close.txt".into(),
            bounds: "0,0,900,700".into(),
            elements: vec![named_editor],
            truncated: false,
        };
        assert!(has_substantive_controls_in_snap(&named_snap));
        assert_eq!(project_control_rows(&named_snap).len(), 1);
    }

    #[test]
    fn combobox_controls_project_without_value_writable_or_invoke_pattern() {
        let search_combo = crate::types::UiaElement {
            key: "cb_search".into(),
            kind: "ComboBox".into(),
            name: "Search the web".into(),
            enabled: true,
            inside_doc: true,
            bounds: Some([300, 260, 900, 310]),
            ..Default::default()
        };
        let submit_btn = crate::types::UiaElement {
            key: "btn_go".into(),
            kind: "Button".into(),
            name: "Search".into(),
            enabled: true,
            inside_doc: true,
            bounds: Some([910, 260, 960, 310]),
            ..Default::default()
        };
        let snap = UiaTreeSnapshot {
            window_id: "10".into(),
            title: "Search".into(),
            bounds: "0,0,1200,800".into(),
            elements: vec![search_combo, submit_btn],
            truncated: false,
        };
        assert!(has_substantive_controls_in_snap(&snap));
        let rows = project_control_rows(&snap);
        assert!(
            rows.iter().any(|(k, r)| k == "cb_search" && r.contains("ComboBox") && r.contains("@(500,356)")),
            "expected ComboBox with normalized coords in projected rows, got: {:?}",
            rows
        );
    }
}
