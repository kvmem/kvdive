//! Native macOS window enumeration (`CGWindowListCopyWindowInfo`) and window actions
//! (`AXUIElement` with `osascript` fallback).

use crate::mac::ffi::{
    accessibility_trusted, ax_attr_string, ax_copy_attr, ax_element_bounds, ax_perform_action,
    ax_set_bool_attr, ax_set_point_attr, ax_set_size_attr, cf_array_get, cf_array_len, cf_dict_get,
    cf_to_f64, cf_to_i64, cf_to_string, main_display_bounds, pid_exec_path, CfRef, CGPoint, CGRect,
    CGSize, AXUIElementCreateApplication, AXUIElementCreateSystemWide, AXUIElementGetPid,
    AXUIElementSetMessagingTimeout, CGRectMakeWithDictionaryRepresentation,
    CGWindowListCopyWindowInfo, K_AX_ERROR_SUCCESS, K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
    K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY,
};
use anyhow::Result;
use kv_core::types::{Rect, WindowAction, WindowInfo};
use std::collections::HashMap;
use std::process::{Command, Stdio};

const SKIP_SYSTEM_OWNERS: &[&str] = &[
    "Window Server",
    "Dock",
    "Control Center",
    "SystemUIServer",
    "Notification Center",
    "Spotlight",
    "Wallpaper",
];

pub fn parse_window_id(id: &str) -> Option<u32> {
    id.trim().parse::<u32>().ok()
}

pub fn parse_bounds_str(bounds: &str) -> Option<Rect> {
    let parts: Vec<i32> = bounds
        .split(',')
        .map(|s| s.trim().parse::<i32>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;
    if parts.len() != 4 {
        return None;
    }
    let rect = Rect {
        left: parts[0],
        top: parts[1],
        right: parts[2],
        bottom: parts[3],
    };
    if rect.width() > 0 && rect.height() > 0 {
        Some(rect)
    } else {
        None
    }
}

pub fn is_protected_title(title: &str) -> bool {
    let t = title.trim().to_lowercase();
    t == "kv-dive"
        || t == "kv-dive hud"
        || t == "kv-dive halo"
        || t.contains("securityagent")
        || t.contains("keychain")
}

/// Resolve the frontmost application's PID via Accessibility when trusted.
pub fn frontmost_pid_ax() -> Option<u32> {
    if !accessibility_trusted() {
        return None;
    }
    let sys = unsafe { CfRef::from_owned(AXUIElementCreateSystemWide()) }?;
    let focused_app = ax_copy_attr(sys.as_ptr(), "AXFocusedApplication")?;
    let mut pid: i32 = 0;
    let err = unsafe { AXUIElementGetPid(focused_app.as_ptr(), &mut pid) };
    if err == K_AX_ERROR_SUCCESS && pid > 0 {
        Some(pid as u32)
    } else {
        None
    }
}

/// Collect visible on-screen macOS application windows in front-to-back z-order.
pub fn list_windows_sync(foreground_only: bool, _with_frame: bool) -> Result<Vec<WindowInfo>> {
    let list = unsafe {
        CfRef::from_owned(CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        ))
    };
    let Some(list) = list else {
        return Ok(Vec::new());
    };

    let ax_front_pid = frontmost_pid_ax();
    let mut exe_cache: HashMap<u32, String> = HashMap::new();
    let mut rows: Vec<WindowInfo> = Vec::new();
    let mut assigned_active = false;
    let count = cf_array_len(list.as_ptr());

    for i in 0..count {
        let Some(dict) = cf_array_get(list.as_ptr(), i) else {
            continue;
        };
        let layer = cf_dict_get(dict, "kCGWindowLayer")
            .and_then(cf_to_i64)
            .unwrap_or(0);
        if layer != 0 {
            continue;
        }
        let alpha = cf_dict_get(dict, "kCGWindowAlpha")
            .and_then(cf_to_f64)
            .unwrap_or(1.0);
        if alpha <= 0.05 {
            continue;
        }
        let Some(win_num) = cf_dict_get(dict, "kCGWindowNumber").and_then(cf_to_i64) else {
            continue;
        };
        if win_num <= 0 {
            continue;
        }
        let pid = cf_dict_get(dict, "kCGWindowOwnerPID")
            .and_then(cf_to_i64)
            .unwrap_or(0)
            .max(0) as u32;
        if pid == 0 {
            continue;
        }
        let owner = cf_dict_get(dict, "kCGWindowOwnerName")
            .and_then(cf_to_string)
            .unwrap_or_default();
        if owner.is_empty()
            || SKIP_SYSTEM_OWNERS
                .iter()
                .any(|skip| owner.eq_ignore_ascii_case(skip))
        {
            continue;
        }

        let mut cg_rect = CGRect::default();
        let has_bounds = cf_dict_get(dict, "kCGWindowBounds")
            .is_some_and(|b| unsafe { CGRectMakeWithDictionaryRepresentation(b, &mut cg_rect) });
        if !has_bounds {
            continue;
        }
        let l = cg_rect.origin.x.round() as i32;
        let t = cg_rect.origin.y.round() as i32;
        let w = cg_rect.size.width.round() as i32;
        let h = cg_rect.size.height.round() as i32;
        if w < 40 || h < 30 {
            continue;
        }
        let rect = Rect {
            left: l,
            top: t,
            right: l + w,
            bottom: t + h,
        };

        let raw_title = cf_dict_get(dict, "kCGWindowName")
            .and_then(cf_to_string)
            .unwrap_or_default();
        let title = if raw_title.trim().is_empty() {
            owner.clone()
        } else {
            raw_title
        };

        let exe = exe_cache
            .entry(pid)
            .or_insert_with(|| pid_exec_path(pid))
            .clone();

        let mut info = WindowInfo {
            id: win_num.to_string(),
            pid,
            start: String::new(),
            exe,
            name: owner,
            title,
            active: false,
            min: false,
            bounds: Some(rect.bounds_str()),
            ..Default::default()
        };
        if info.is_self_window() {
            continue;
        }

        if !assigned_active {
            if let Some(fp) = ax_front_pid {
                if pid == fp {
                    info.active = true;
                    assigned_active = true;
                }
            } else {
                info.active = true;
                assigned_active = true;
            }
        }

        rows.push(info);
    }

    if !assigned_active {
        if let Some(first) = rows.first_mut() {
            first.active = true;
        }
    }

    if foreground_only {
        if let Some(active) = rows.into_iter().find(|w| w.active) {
            return Ok(vec![active]);
        }
        return Ok(Vec::new());
    }

    Ok(rows)
}

/// Resolve current screen bounds for `target` from live CoreGraphics window state,
/// falling back to the snapshot's stored `bounds`.
pub fn window_rect_for_target(target: &WindowInfo) -> Option<Rect> {
    if let Some(wid) = parse_window_id(&target.id) {
        if let Ok(wins) = list_windows_sync(false, false) {
            if let Some(found) = wins.into_iter().find(|w| parse_window_id(&w.id) == Some(wid)) {
                if let Some(b) = found.bounds.as_deref().and_then(parse_bounds_str) {
                    return Some(b);
                }
            }
        }
    }
    target.bounds.as_deref().and_then(parse_bounds_str)
}

/// Find the best matching `AXWindow` element inside `pid` for `target`.
pub fn find_ax_window_for_target(target: &WindowInfo) -> Option<(CfRef, CfRef)> {
    if !accessibility_trusted() || target.pid == 0 {
        return None;
    }
    let app = unsafe { CfRef::from_owned(AXUIElementCreateApplication(target.pid as i32)) }?;
    unsafe {
        AXUIElementSetMessagingTimeout(app.as_ptr(), 0.25);
    }
    // Enable on-demand Accessibility trees in Electron / Chromium apps on macOS.
    let _ = ax_set_bool_attr(app.as_ptr(), "AXManualAccessibility", true);

    let target_rect = target.bounds.as_deref().and_then(parse_bounds_str);
    if let Some(wins_arr) = ax_copy_attr(app.as_ptr(), "AXWindows") {
        let n = cf_array_len(wins_arr.as_ptr());
        let mut best: Option<(i32, CfRef)> = None;
        for i in 0..n {
            let Some(raw) = cf_array_get(wins_arr.as_ptr(), i) else {
                continue;
            };
            let Some(win) = (unsafe { CfRef::from_borrowed(raw) }) else {
                continue;
            };
            let mut score = 0i32;
            if let Some(t) = ax_attr_string(win.as_ptr(), "AXTitle") {
                if !target.title.is_empty() && t == target.title {
                    score += 100;
                } else if !target.title.is_empty()
                    && (t.contains(&target.title) || target.title.contains(&t))
                {
                    score += 50;
                }
            }
            if let (Some(tr), Some(wr)) = (&target_rect, ax_element_bounds(win.as_ptr())) {
                let dx = (wr[0] - tr.left).abs() + (wr[1] - tr.top).abs();
                let ds = ((wr[2] - wr[0]) - tr.width()).abs() + ((wr[3] - wr[1]) - tr.height()).abs();
                if dx <= 16 && ds <= 24 {
                    score += 80;
                } else if dx <= 80 && ds <= 80 {
                    score += 30;
                }
            }
            if best.as_ref().is_none_or(|(bs, _)| score > *bs) {
                best = Some((score, win));
            }
        }
        if let Some((_, win)) = best {
            return Some((app, win));
        }
    }

    for attr in ["AXFocusedWindow", "AXMainWindow"] {
        if let Some(win) = ax_copy_attr(app.as_ptr(), attr) {
            return Some((app, win));
        }
    }
    None
}

fn activate_pid_via_osascript(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let script = format!(
        "tell application \"System Events\" to set frontmost of first process whose unix id is {} to true",
        pid
    );
    Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn focus_window_sync(target: &WindowInfo) -> bool {
    let mut ok = false;
    if let Some((app, win)) = find_ax_window_for_target(target) {
        let _ = ax_set_bool_attr(win.as_ptr(), "AXMinimized", false);
        ok |= ax_set_bool_attr(app.as_ptr(), "AXFrontmost", true);
        ok |= ax_perform_action(win.as_ptr(), "AXRaise");
    }
    if !ok {
        ok = activate_pid_via_osascript(target.pid);
    }
    ok
}

pub fn window_action_sync(target: &WindowInfo, action: WindowAction) -> Result<bool> {
    match action {
        WindowAction::Focus | WindowAction::Restore => Ok(focus_window_sync(target)),
        WindowAction::Minimize => {
            if let Some((_, win)) = find_ax_window_for_target(target) {
                if ax_set_bool_attr(win.as_ptr(), "AXMinimized", true) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        WindowAction::Maximize | WindowAction::Fit => {
            let _ = focus_window_sync(target);
            if let Some((_, win)) = find_ax_window_for_target(target) {
                let (dx, dy, dw, dh) = main_display_bounds();
                let menu_bar = 25;
                let (tx, ty, tw, th) = if action == WindowAction::Fit {
                    let fw = ((dw as f64) * 0.85).round() as i32;
                    let fh = (((dh - menu_bar) as f64) * 0.85).round() as i32;
                    (dx + (dw - fw) / 2, dy + menu_bar + (dh - menu_bar - fh) / 2, fw, fh)
                } else {
                    (dx, dy + menu_bar, dw, (dh - menu_bar).max(200))
                };
                let ok_pos = ax_set_point_attr(
                    win.as_ptr(),
                    "AXPosition",
                    CGPoint {
                        x: tx as f64,
                        y: ty as f64,
                    },
                );
                let ok_sz = ax_set_size_attr(
                    win.as_ptr(),
                    "AXSize",
                    CGSize {
                        width: tw as f64,
                        height: th as f64,
                    },
                );
                return Ok(ok_pos || ok_sz);
            }
            Ok(false)
        }
        WindowAction::Close => {
            if let Some((_, win)) = find_ax_window_for_target(target) {
                if let Some(close_btn) = ax_copy_attr(win.as_ptr(), "AXCloseButton") {
                    if ax_perform_action(close_btn.as_ptr(), "AXPress") {
                        return Ok(true);
                    }
                }
            }
            // Fallback: focus + Cmd+W
            if focus_window_sync(target) {
                return Ok(crate::mac::input::send_keys_sync(
                    target,
                    &[("w".to_string(), vec!["cmd".to_string()])],
                ));
            }
            Ok(false)
        }
        WindowAction::CloseAll => {
            if target.pid == 0 {
                return Ok(false);
            }
            let script = format!(
                "tell application \"System Events\" to tell (first process whose unix id is {}) to keystroke \"q\" using command down",
                target.pid
            );
            let ok = Command::new("/usr/bin/osascript")
                .args(["-e", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            Ok(ok)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_window_id_and_bounds_cleanly() {
        assert_eq!(parse_window_id("12345"), Some(12345));
        assert_eq!(parse_window_id(" 99 "), Some(99));
        assert_eq!(parse_window_id("abc"), None);

        let r = parse_bounds_str("10,20,810,620").expect("valid bounds");
        assert_eq!(r.left, 10);
        assert_eq!(r.top, 20);
        assert_eq!(r.width(), 800);
        assert_eq!(r.height(), 600);
        assert!(parse_bounds_str("100,100,50,50").is_none());
        assert!(parse_bounds_str("bad").is_none());
    }

    #[test]
    fn lists_on_screen_macos_windows_without_panicking() {
        let wins = list_windows_sync(false, false).expect("CGWindowListCopyWindowInfo works");
        for w in &wins {
            assert!(!w.id.is_empty());
            assert!(w.pid > 0);
            assert!(!w.name.is_empty());
            assert!(w.bounds.is_some());
        }
    }
}
