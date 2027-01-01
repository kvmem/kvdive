#![cfg(windows)]

use crate::capture_win::{
    clamped_window_rect, sample_region_luma, topmost_overlays, virtual_screen_rect,
};
use crate::display_geom::{
    crop_rect_in_bounds, map_window_thousandths, point_in_bounds, to_abs_virtual_coords,
};
use crate::windows_win::{
    hwnd_to_id, id_to_hwnd, is_protected_overlay_title, window_rect_dpi, window_title,
};
use anyhow::Result;
use kv_core::types::{MouseButton, OverlayClickResult, WindowInfo};
use std::time::Duration;
use windows::Win32::Foundation::{HANDLE, HWND, POINT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardData,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE,
    VK_F1,
    VK_F10, VK_F11, VK_F12, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_HOME,
    VK_LEFT, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_NEXT, VK_OEM_MINUS, VK_OEM_PERIOD,
    VK_OEM_PLUS, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetForegroundWindow, WindowFromPoint, GA_ROOT,
};

fn root_window_at(x: i32, y: i32) -> HWND {
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let h = WindowFromPoint(POINT { x, y });
        let root = if h.0.is_null() {
            HWND::default()
        } else {
            let r = GetAncestor(h, GA_ROOT);
            if r.0.is_null() {
                h
            } else {
                r
            }
        };
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
        root
    }
}

fn is_protected_at(x: i32, y: i32) -> bool {
    let h = root_window_at(x, y);
    if h.0.is_null() {
        return false;
    }
    is_protected_overlay_title(&window_title(h))
}

const SENDINPUT_BLOCKED_ERR: &str =
    "SendInput blocked by OS/UIPI (target window may be elevated or input desktop locked)";

fn to_abs_virtual(x: i32, y: i32) -> (i32, i32) {
    to_abs_virtual_coords(x, y, virtual_screen_rect())
}

/// Build an absolute virtual-desktop mouse `INPUT` packet always tagged with
/// `KVDIVE_INPUT_EXTRA_INFO` so KV-Dive's own low-level mouse hook never mistakes
/// synthetic clicks, drags, scrolls, or freehand strokes for physical user takeover.
pub(crate) fn build_mouse_abs_input(x: i32, y: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    let (ax, ay) = to_abs_virtual(x, y);
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: ax,
                dy: ay,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | flags,
                time: 0,
                dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
            },
        },
    }
}

pub(crate) fn send_mouse_abs_input(x: i32, y: i32, flags: MOUSE_EVENT_FLAGS) -> bool {
    let inp = build_mouse_abs_input(x, y, flags);
    unsafe { SendInput(&[inp], std::mem::size_of::<INPUT>() as i32) == 1 }
}

fn build_mouse_wheel_input(delta_lines: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta_lines.saturating_mul(120) as u32,
                dwFlags: MOUSEEVENTF_WHEEL,
                time: 0,
                dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
            },
        },
    }
}

/// RAII guard guaranteeing that any synthetic `MOUSEEVENTF_LEFTDOWN` is paired with a
/// tagged `MOUSEEVENTF_LEFTUP` even on early return, user takeover cancellation, or panic.
struct LeftButtonGuard<F: FnMut(i32, i32) -> bool> {
    held: bool,
    last_x: i32,
    last_y: i32,
    release_fn: F,
}

impl<F: FnMut(i32, i32) -> bool> LeftButtonGuard<F> {
    fn new_held(x: i32, y: i32, release_fn: F) -> Self {
        Self {
            held: true,
            last_x: x,
            last_y: y,
            release_fn,
        }
    }

    fn update_pos(&mut self, x: i32, y: i32) {
        self.last_x = x;
        self.last_y = y;
    }

    fn release(mut self, x: i32, y: i32) -> std::result::Result<(), String> {
        self.last_x = x;
        self.last_y = y;
        self.held = false;
        if !(self.release_fn)(x, y) {
            return Err(SENDINPUT_BLOCKED_ERR.into());
        }
        Ok(())
    }
}

impl<F: FnMut(i32, i32) -> bool> Drop for LeftButtonGuard<F> {
    fn drop(&mut self) {
        if self.held {
            self.held = false;
            let _ = (self.release_fn)(self.last_x, self.last_y);
        }
    }
}

fn press_left_button_guard(
    x: i32,
    y: i32,
) -> std::result::Result<LeftButtonGuard<impl FnMut(i32, i32) -> bool>, String> {
    if !send_mouse_abs_input(x, y, MOUSEEVENTF_LEFTDOWN) {
        return Err(SENDINPUT_BLOCKED_ERR.into());
    }
    Ok(LeftButtonGuard::new_held(x, y, |rx, ry| {
        send_mouse_abs_input(rx, ry, MOUSEEVENTF_LEFTUP)
    }))
}

#[derive(Debug, Clone, Copy)]
struct InputCancelSnapshot {
    start_epoch: u64,
    started_with_agent_active: bool,
}

impl InputCancelSnapshot {
    fn capture() -> Self {
        Self {
            start_epoch: crate::hud_win::user_interrupt_epoch(),
            started_with_agent_active: crate::hud_win::is_agent_active(),
        }
    }

    fn is_interrupted(&self) -> bool {
        is_input_interrupted(
            self.start_epoch,
            crate::hud_win::user_interrupt_epoch(),
            self.started_with_agent_active,
            crate::hud_win::is_agent_active(),
        )
    }
}

fn is_input_interrupted(
    start_epoch: u64,
    current_epoch: u64,
    started_with_agent_active: bool,
    current_agent_active: bool,
) -> bool {
    current_epoch != start_epoch || (started_with_agent_active && !current_agent_active)
}

fn format_not_foreground_error(
    target_id: &str,
    target_title: &str,
    active_id: Option<&str>,
    active_title: &str,
) -> String {
    let tgt = if target_title.trim().is_empty() {
        format!("window_id={}", target_id)
    } else {
        format!("'{}' (window_id={})", target_title.trim(), target_id)
    };
    let active = match (active_id, active_title.trim()) {
        (Some(aid), t) if !t.is_empty() => format!("'{}' (window_id={})", t, aid),
        (Some(aid), _) => format!("window_id={}", aid),
        (None, _) => "none".into(),
    };
    format!(
        "target window {} is not in foreground (active foreground window: {}); focus the target window before sending input",
        tgt, active
    )
}

fn format_protected_point_error(
    px: i32,
    py: i32,
    norm: [i32; 2],
    overlay_title: &str,
) -> String {
    let overlay = overlay_title.trim();
    if overlay.is_empty() {
        format!(
            "blocked by protected HUD/overlay area at norm [{}, {}] (screen {}, {})",
            norm[0], norm[1], px, py
        )
    } else {
        format!(
            "blocked by protected HUD/overlay area '{}' at norm [{}, {}] (screen {}, {})",
            overlay, norm[0], norm[1], px, py
        )
    }
}

fn resolve_foreground_hwnd(target: &WindowInfo) -> std::result::Result<HWND, String> {
    let hwnd = id_to_hwnd(&target.id)
        .ok_or_else(|| format!("invalid target window handle '{}'", target.id))?;
    let fg = unsafe { GetForegroundWindow() };
    if fg != hwnd {
        let active_id = if fg.0.is_null() {
            None
        } else {
            Some(hwnd_to_id(fg))
        };
        let active_title = if fg.0.is_null() {
            String::new()
        } else {
            window_title(fg)
        };
        return Err(format_not_foreground_error(
            &target.id,
            &target.title,
            active_id.as_deref(),
            &active_title,
        ));
    }
    Ok(hwnd)
}

fn resolve_window_rect(hwnd: HWND, target: &WindowInfo) -> std::result::Result<[i32; 4], String> {
    clamped_window_rect(hwnd)
        .or_else(|| window_rect_dpi(hwnd).map(|r| [r.left, r.top, r.right, r.bottom]))
        .ok_or_else(|| {
            format!(
                "target window '{}' bounds unavailable (window may be minimized or closed)",
                target.title
            )
        })
}

fn ensure_point_unprotected(
    px: i32,
    py: i32,
    norm: [i32; 2],
) -> std::result::Result<(), String> {
    let h = root_window_at(px, py);
    if !h.0.is_null() {
        let title = window_title(h);
        if is_protected_overlay_title(&title) {
            return Err(format_protected_point_error(px, py, norm, &title));
        }
    }
    Ok(())
}

pub fn click_point_raw(x: i32, y: i32) -> bool {
    click_point_raw_button(x, y, MouseButton::Left)
}

pub fn click_point_raw_button(x: i32, y: i32, button: MouseButton) -> bool {
    click_point_raw_button_detailed(x, y, button).is_ok()
}

fn click_point_raw_button_detailed(
    x: i32,
    y: i32,
    button: MouseButton,
) -> std::result::Result<(), String> {
    let _hud_guard = crate::hud_win::with_hud_click_passthrough_for_point(x, y);
    if !send_mouse_abs_input(x, y, MOUSEEVENTF_MOVE) {
        return Err(SENDINPUT_BLOCKED_ERR.into());
    }
    std::thread::sleep(Duration::from_millis(45));
    match button {
        MouseButton::Left => {
            let lmb = press_left_button_guard(x, y)?;
            std::thread::sleep(Duration::from_millis(35));
            lmb.release(x, y)
        }
        MouseButton::Right => {
            if !send_mouse_abs_input(x, y, MOUSEEVENTF_RIGHTDOWN) {
                return Err(SENDINPUT_BLOCKED_ERR.into());
            }
            std::thread::sleep(Duration::from_millis(35));
            if !send_mouse_abs_input(x, y, MOUSEEVENTF_RIGHTUP) {
                return Err(SENDINPUT_BLOCKED_ERR.into());
            }
            Ok(())
        }
        MouseButton::Double => {
            let lmb1 = press_left_button_guard(x, y)?;
            std::thread::sleep(Duration::from_millis(30));
            lmb1.release(x, y)?;
            std::thread::sleep(Duration::from_millis(60));
            let lmb2 = press_left_button_guard(x, y)?;
            std::thread::sleep(Duration::from_millis(30));
            lmb2.release(x, y)
        }
        MouseButton::Hover => Ok(()),
    }
}

pub fn click_screen_guarded(x: i32, y: i32) -> OverlayClickResult {
    let vdesk = virtual_screen_rect();
    if !point_in_bounds(x, y, vdesk) {
        return OverlayClickResult {
            dispatched: false,
            blocked: Some("out-of-bounds".into()),
            x,
            y,
            changed: false,
            changed_cells: 0,
            max_delta: 0,
            window_gone: false,
        };
    }
    if is_protected_at(x, y) {
        return OverlayClickResult {
            dispatched: false,
            blocked: Some("protected".into()),
            x,
            y,
            changed: false,
            changed_cells: 0,
            max_delta: 0,
            window_gone: false,
        };
    }
    let [pl, pt, pr, pb] = crop_rect_in_bounds(x, y, 260, vdesk);
    let pw = (pr - pl).max(1);
    let ph = (pb - pt).max(1);

    let before_win = root_window_at(x, y);
    let before_ovs = topmost_overlays(vdesk).len();
    let before = sample_region_luma(pl, pt, pw, ph, 32, 32);

    let ok = click_point_raw(x, y);
    std::thread::sleep(Duration::from_millis(380));

    let after_win = root_window_at(x, y);
    let after_ovs = topmost_overlays(vdesk).len();
    let after = sample_region_luma(pl, pt, pw, ph, 32, 32);

    let mut changed_cells = 0usize;
    let mut max_delta = 0u8;
    if let (Some(a), Some(b)) = (before, after) {
        for (pa, pb) in a.iter().zip(b.iter()) {
            let d = pa.abs_diff(*pb);
            if d > max_delta {
                max_delta = d;
            }
            if d >= 14 {
                changed_cells += 1;
            }
        }
    }
    let window_gone =
        (!before_win.0.is_null() && after_win != before_win) || after_ovs < before_ovs;
    let changed = window_gone || changed_cells >= 12;

    OverlayClickResult {
        dispatched: ok,
        blocked: None,
        x,
        y,
        changed,
        changed_cells,
        max_delta,
        window_gone,
    }
}

pub fn click_window_relative_button_sync(
    target: &WindowInfo,
    x_thou: i32,
    y_thou: i32,
    button: MouseButton,
) -> std::result::Result<(), String> {
    let hwnd = resolve_foreground_hwnd(target)?;
    let rect = resolve_window_rect(hwnd, target)?;
    let (x, y) = map_window_thousandths(rect, x_thou, y_thou);
    let _hud_guard = crate::hud_win::with_hud_click_passthrough_for_point(x, y);
    ensure_point_unprotected(x, y, [x_thou, y_thou])?;
    click_point_raw_button_detailed(x, y, button)
}

/// Compute an adaptive drag step count based on pixel distance so both short slider drags
/// and wide cross-column drags move smoothly without overshooting or skipping drop-zone events.
pub(crate) fn compute_drag_steps(sx: i32, sy: i32, ex: i32, ey: i32) -> i32 {
    let dx = (ex - sx) as f64;
    let dy = (ey - sy) as f64;
    let dist_px = (dx * dx + dy * dy).sqrt();
    ((dist_px / 14.0).ceil() as i32).clamp(16, 48)
}

/// Split a large wheel scroll request into smooth multi-notch impulses (`<= 4` lines each)
/// so virtualized long tables, web feeds, and native desktop views scroll predictably.
pub(crate) fn split_scroll_chunks(delta_lines: i32) -> Vec<i32> {
    if delta_lines == 0 {
        return Vec::new();
    }
    let sign = delta_lines.signum();
    let mut rem = delta_lines.abs();
    let mut chunks = Vec::new();
    while rem > 0 {
        let step = rem.min(4);
        chunks.push(sign * step);
        rem -= step;
    }
    chunks
}

pub fn drag_window_relative_sync(
    target: &WindowInfo,
    from_x_thou: i32,
    from_y_thou: i32,
    to_x_thou: i32,
    to_y_thou: i32,
) -> std::result::Result<(), String> {
    let hwnd = resolve_foreground_hwnd(target)?;
    let rect = resolve_window_rect(hwnd, target)?;
    let (sx, sy) = map_window_thousandths(rect, from_x_thou, from_y_thou);
    let (ex, ey) = map_window_thousandths(rect, to_x_thou, to_y_thou);
    let _hud_guard = crate::hud_win::with_hud_click_passthrough_for_rect(sx, sy, ex, ey);
    ensure_point_unprotected(sx, sy, [from_x_thou, from_y_thou])?;
    ensure_point_unprotected(ex, ey, [to_x_thou, to_y_thou])?;

    let cancel_snap = InputCancelSnapshot::capture();
    if !send_mouse_abs_input(sx, sy, MOUSEEVENTF_MOVE) {
        return Err(SENDINPUT_BLOCKED_ERR.into());
    }
    std::thread::sleep(Duration::from_millis(40));
    if cancel_snap.is_interrupted() {
        return Err("interrupted by user takeover/stop before drag".into());
    }
    let mut lmb = press_left_button_guard(sx, sy)?;
    std::thread::sleep(Duration::from_millis(45));

    // Initial >= 6 px drag-threshold nudge so HTML5 DnD, canvas sliders, and WinUI drag
    // controllers consistently enter drag-active state before sweeping across the target.
    let dx_total = (ex - sx) as f64;
    let dy_total = (ey - sy) as f64;
    let dist_px = (dx_total * dx_total + dy_total * dy_total).sqrt();
    if dist_px >= 10.0 {
        let scale = (7.0 / dist_px).min(0.25);
        let nx = sx + (dx_total * scale).round() as i32;
        let ny = sy + (dy_total * scale).round() as i32;
        if nx != sx || ny != sy {
            lmb.update_pos(nx, ny);
            if !send_mouse_abs_input(nx, ny, MOUSEEVENTF_MOVE) {
                return Err(SENDINPUT_BLOCKED_ERR.into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    let steps = compute_drag_steps(sx, sy, ex, ey);
    for i in 1..=steps {
        if cancel_snap.is_interrupted() {
            return Err("interrupted by user takeover/stop during drag".into());
        }
        let ix = sx + ((ex - sx) * i) / steps;
        let iy = sy + ((ey - sy) * i) / steps;
        lmb.update_pos(ix, iy);
        if !send_mouse_abs_input(ix, iy, MOUSEEVENTF_MOVE) {
            return Err(SENDINPUT_BLOCKED_ERR.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(45));
    lmb.release(ex, ey)
}

/// Trace one or more continuous freehand mouse strokes (`0..1000` window-relative points)
/// using adaptive pixel-space stepping so drawing/whiteboard apps capture smooth curves
/// without stair-stepping or skipped segments.
pub fn stroke_paths_window_relative_sync(
    target: &WindowInfo,
    strokes: &[Vec<[i32; 2]>],
) -> std::result::Result<(), String> {
    if strokes.is_empty() {
        return Err("stroke_paths received empty strokes list".into());
    }
    let hwnd = resolve_foreground_hwnd(target)?;
    let rect = resolve_window_rect(hwnd, target)?;

    // Map all strokes to screen pixels first, acquire HUD click-passthrough for the overall
    // stroke bounding box, then reject the batch if any point hits a protected window.
    let mut pixel_strokes: Vec<Vec<(i32, i32)>> = Vec::with_capacity(strokes.len());
    let mut all_points: Vec<(i32, i32)> = Vec::new();
    let mut norm_pairs: Vec<(i32, i32, [i32; 2])> = Vec::new();
    for stroke in strokes {
        if stroke.len() < 2 {
            continue;
        }
        let mut pts = Vec::with_capacity(stroke.len());
        for pt in stroke {
            let (px, py) = map_window_thousandths(rect, pt[0], pt[1]);
            pts.push((px, py));
            all_points.push((px, py));
            norm_pairs.push((px, py, *pt));
        }
        pixel_strokes.push(pts);
    }
    if pixel_strokes.is_empty() {
        return Err(
            "stroke_paths received no valid strokes (each stroke needs at least 2 points)".into(),
        );
    }
    let _hud_guard = kv_core::types::points_bounding_box(&all_points).map(|[x1, y1, x2, y2]| {
        crate::hud_win::with_hud_click_passthrough_for_rect(x1, y1, x2, y2)
    });
    for (px, py, norm) in norm_pairs {
        ensure_point_unprotected(px, py, norm)?;
    }

    let total_strokes = pixel_strokes.len();
    let cancel_snap = InputCancelSnapshot::capture();

    for (s_idx, pts) in pixel_strokes.iter().enumerate() {
        if cancel_snap.is_interrupted() {
            return Err(format!(
                "interrupted by user takeover/stop after {}/{} strokes",
                s_idx, total_strokes
            ));
        }
        if s_idx > 0 && unsafe { GetForegroundWindow() != hwnd } {
            return Err(format!(
                "target window '{}' lost foreground focus after {}/{} strokes",
                target.title, s_idx, total_strokes
            ));
        }
        let (sx, sy) = pts[0];
        if !send_mouse_abs_input(sx, sy, MOUSEEVENTF_MOVE) {
            return Err(format!(
                "{} after {}/{} strokes",
                SENDINPUT_BLOCKED_ERR, s_idx, total_strokes
            ));
        }
        std::thread::sleep(Duration::from_millis(22));
        if cancel_snap.is_interrupted() {
            return Err(format!(
                "interrupted by user takeover/stop after {}/{} strokes",
                s_idx, total_strokes
            ));
        }
        let mut lmb = press_left_button_guard(sx, sy).map_err(|e| {
            format!("{} after {}/{} strokes", e, s_idx, total_strokes)
        })?;
        std::thread::sleep(Duration::from_millis(22));

        let mut last = (sx, sy);
        let mut since_sleep_px = 0.0f64;
        for idx in 1..pts.len() {
            if cancel_snap.is_interrupted() {
                return Err(format!(
                    "interrupted by user takeover/stop after {}/{} strokes",
                    s_idx, total_strokes
                ));
            }
            let (nx, ny) = pts[idx];
            let dx = nx - last.0;
            let dy = ny - last.1;
            let dist_px = ((dx * dx + dy * dy) as f64).sqrt();
            if dist_px < 0.5 && idx + 1 < pts.len() {
                continue;
            }
            // Flush WM_MOUSEMOVE at sharp vertices (> ~18 deg turn) and every ~12 px along smooth
            // curves so curves stay sub-pixel smooth (<0.3px sagitta) while keeping multi-stroke
            // batches fast even under Windows' default 15.6 ms timer tick.
            let is_corner = if idx + 1 < pts.len() {
                let (px, py) = pts[idx + 1];
                let ndx = (px - nx) as f64;
                let ndy = (py - ny) as f64;
                let nlen = (ndx * ndx + ndy * ndy).sqrt();
                if dist_px > 1.0 && nlen > 1.0 {
                    let cos_a = ((dx as f64) * ndx + (dy as f64) * ndy) / (dist_px * nlen);
                    cos_a < 0.95
                } else {
                    false
                }
            } else {
                true
            };
            if dist_px > 14.0 {
                let substeps = ((dist_px / 12.0).ceil() as i32).clamp(2, 32);
                for k in 1..=substeps {
                    if cancel_snap.is_interrupted() {
                        return Err(format!(
                            "interrupted by user takeover/stop after {}/{} strokes",
                            s_idx, total_strokes
                        ));
                    }
                    let ix = last.0 + (dx * k) / substeps;
                    let iy = last.1 + (dy * k) / substeps;
                    lmb.update_pos(ix, iy);
                    if !send_mouse_abs_input(ix, iy, MOUSEEVENTF_MOVE) {
                        return Err(format!(
                            "{} after {}/{} strokes",
                            SENDINPUT_BLOCKED_ERR, s_idx, total_strokes
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
                since_sleep_px = 0.0;
            } else {
                lmb.update_pos(nx, ny);
                if !send_mouse_abs_input(nx, ny, MOUSEEVENTF_MOVE) {
                    return Err(format!(
                        "{} after {}/{} strokes",
                        SENDINPUT_BLOCKED_ERR, s_idx, total_strokes
                    ));
                }
                since_sleep_px += dist_px;
                if since_sleep_px >= 12.0 || is_corner {
                    std::thread::sleep(Duration::from_millis(4));
                    since_sleep_px = 0.0;
                }
            }
            last = (nx, ny);
        }

        std::thread::sleep(Duration::from_millis(22));
        lmb.release(last.0, last.1).map_err(|e| {
            format!("{} after {}/{} strokes", e, s_idx, total_strokes)
        })?;
        if s_idx + 1 < pixel_strokes.len() {
            std::thread::sleep(Duration::from_millis(24));
        }
    }
    Ok(())
}

pub fn scroll_window_sync(
    target: &WindowInfo,
    delta_lines: i32,
) -> std::result::Result<(), String> {
    let hwnd = resolve_foreground_hwnd(target)?;
    let rect = resolve_window_rect(hwnd, target)?;
    let cx = rect[0] + (rect[2] - rect[0]) / 2;
    let cy = rect[1] + (rect[3] - rect[1]) / 2;
    let _hud_guard = crate::hud_win::with_hud_click_passthrough_for_point(cx, cy);
    // Move cursor onto target window first and let Windows update pointer hit-testing before
    // emitting WM_MOUSEWHEEL so Chromium/Electron/WinUI views never drop the first scroll tick.
    if !send_mouse_abs_input(cx, cy, MOUSEEVENTF_MOVE) {
        return Err(SENDINPUT_BLOCKED_ERR.into());
    }
    std::thread::sleep(Duration::from_millis(18));
    let chunks = split_scroll_chunks(delta_lines);
    for (idx, chunk) in chunks.iter().enumerate() {
        let wheel = build_mouse_wheel_input(*chunk);
        let sent = unsafe { SendInput(&[wheel], std::mem::size_of::<INPUT>() as i32) };
        if sent != 1 {
            return Err(SENDINPUT_BLOCKED_ERR.into());
        }
        if idx + 1 < chunks.len() {
            std::thread::sleep(Duration::from_millis(14));
        }
    }
    Ok(())
}

fn map_vk(key: &str) -> Option<VIRTUAL_KEY> {
    let low = key.trim().to_lowercase();
    match low.as_str() {
        // Use concrete left-side modifier VKs (VK_LCONTROL / VK_LMENU / VK_LSHIFT) so modern
        // Win11 WinUI 3 / Electron / Chromium apps never drop modifier state on shortcuts.
        "ctrl" | "control" => Some(VK_LCONTROL),
        "alt" | "menu" => Some(VK_LMENU),
        "shift" => Some(VK_LSHIFT),
        "win" | "meta" | "super" => Some(VK_LWIN),
        "enter" | "return" => Some(VK_RETURN),
        "escape" | "esc" => Some(VK_ESCAPE),
        "tab" => Some(VK_TAB),
        "space" => Some(VK_SPACE),
        "backspace" | "bs" => Some(VK_BACK),
        "delete" | "del" => Some(VK_DELETE),
        "home" => Some(VK_HOME),
        "end" => Some(VK_END),
        "left" => Some(VK_LEFT),
        "right" => Some(VK_RIGHT),
        "up" => Some(VK_UP),
        "down" => Some(VK_DOWN),
        "pageup" | "pgup" => Some(VK_PRIOR),
        "pagedown" | "pgdn" => Some(VK_NEXT),
        "f1" => Some(VK_F1),
        "f2" => Some(VK_F2),
        "f3" => Some(VK_F3),
        "f4" => Some(VK_F4),
        "f5" => Some(VK_F5),
        "f6" => Some(VK_F6),
        "f7" => Some(VK_F7),
        "f8" => Some(VK_F8),
        "f9" => Some(VK_F9),
        "f10" => Some(VK_F10),
        "f11" => Some(VK_F11),
        "f12" => Some(VK_F12),
        "=" | "+" => Some(VK_OEM_PLUS),
        "-" => Some(VK_OEM_MINUS),
        "." => Some(VK_OEM_PERIOD),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_lowercase() {
                Some(VIRTUAL_KEY((b - b'a' + b'A') as u16))
            } else if b.is_ascii_digit() {
                Some(VIRTUAL_KEY(b as u16))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_extended_vk(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_HOME | VK_END | VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT | VK_DELETE
    )
}

fn send_vk_event(vk: VIRTUAL_KEY, key_up: bool) -> bool {
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) as u16 };
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended_vk(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    let inp = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
            },
        },
    };
    unsafe { SendInput(&[inp], std::mem::size_of::<INPUT>() as i32) == 1 }
}

fn send_unicode_scalar(ch: char) -> bool {
    let mut buf = [0u16; 2];
    let units = ch.encode_utf16(&mut buf);
    unsafe {
        if units.len() == 1 {
            let u = units[0];
            let inputs = [
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: u,
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: u,
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                        },
                    },
                },
            ];
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) as usize == inputs.len()
        } else {
            // Standard Windows WM_CHAR surrogate-pair order: high down/up then low down/up.
            let inputs = [
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: units[0],
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: units[0],
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: units[1],
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: units[1],
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                        },
                    },
                },
            ];
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) as usize == inputs.len()
        }
    }
}

/// Short single-line ASCII strings (`< 20` chars, such as `"Done"`, `"=SUM(A1:A5)"`, `"C2"`,
/// or `"237*27="`) type via `KEYEVENTF_UNICODE` without touching the clipboard (so apps like
/// Calculator work cleanly). Multi-character CJK/IME strings (`>= 2` chars containing any
/// CJK/fullwidth scalar `>= U+2E80`), astral emoji (`U+10000+`), multi-line prose (internal
/// `\n`), or longer strings/URLs (`>= 20` chars) paste atomically via clipboard-preserving
/// `Ctrl+V` so active Windows Chinese IMEs (Microsoft Pinyin, Sogou, Rime) and Win11 WinUI 3
/// `TextInputHost` never mangle punctuation, trigger pinyin candidates, or drop characters.
fn should_use_clipboard_paste_for_literal(lit: &str) -> bool {
    let trimmed_end = lit.trim_end_matches(['\r', '\n']);
    let char_count = trimmed_end.chars().count();
    let has_cjk_or_fullwidth = trimmed_end.chars().any(|c| (c as u32) >= 0x2E80);
    lit.chars().any(|c| (c as u32) > 0xFFFF)
        || (has_cjk_or_fullwidth && char_count >= 2)
        || char_count >= 20
        || trimmed_end.contains('\n')
        || trimmed_end.contains('\r')
}

/// Split an optional single trailing newline (`\n` / `\r\n`) from a literal text payload so
/// pasting a long URL or sentence ending in `\n` still dispatches a real `VK_RETURN` submit key.
fn split_trailing_enter(lit: &str) -> (&str, bool) {
    if let Some(body) = lit.strip_suffix("\r\n") {
        (body, true)
    } else if let Some(body) = lit.strip_suffix('\n') {
        (body, true)
    } else if let Some(body) = lit.strip_suffix('\r') {
        (body, true)
    } else {
        (lit, false)
    }
}

/// Normalize bare `\n` line endings to `\r\n` for Windows clipboard text so both classic Win32
/// multiline Edit controls and WinUI 3 editors preserve line breaks cleanly.
fn normalize_windows_newlines(text: &str) -> String {
    if !text.contains('\n') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut prev_cr = false;
    for ch in text.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
}

enum ClipboardSnapshot {
    Empty,
    Text(String),
    NonText,
}

fn snapshot_clipboard_text_only() -> Option<ClipboardSnapshot> {
    unsafe {
        let mut opened = false;
        for _ in 0..6 {
            if OpenClipboard(HWND::default()).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(12));
        }
        if !opened {
            return None;
        }
        let snap = if CountClipboardFormats() == 0 {
            ClipboardSnapshot::Empty
        } else if IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok() {
            match GetClipboardData(CF_UNICODETEXT.0 as u32) {
                Ok(h) if !h.0.is_null() => {
                    let hglobal = windows::Win32::Foundation::HGLOBAL(h.0);
                    let ptr = GlobalLock(hglobal) as *const u16;
                    if ptr.is_null() {
                        ClipboardSnapshot::NonText
                    } else {
                        let mut len = 0usize;
                        while len < 1_048_576 && *ptr.add(len) != 0 {
                            len += 1;
                        }
                        let slice = std::slice::from_raw_parts(ptr, len);
                        let txt = String::from_utf16_lossy(slice);
                        let _ = GlobalUnlock(hglobal);
                        ClipboardSnapshot::Text(txt)
                    }
                }
                _ => ClipboardSnapshot::NonText,
            }
        } else {
            ClipboardSnapshot::NonText
        };
        let _ = CloseClipboard();
        Some(snap)
    }
}

/// Read current plain-text (`CF_UNICODETEXT`) clipboard content, if present.
pub fn get_clipboard_unicode() -> Option<String> {
    match snapshot_clipboard_text_only()? {
        ClipboardSnapshot::Text(s) => Some(s),
        _ => None,
    }
}

fn clear_clipboard() {
    unsafe {
        for _ in 0..6 {
            if OpenClipboard(HWND::default()).is_ok() {
                let _ = EmptyClipboard();
                let _ = CloseClipboard();
                return;
            }
            std::thread::sleep(Duration::from_millis(12));
        }
    }
}

/// Paste multi-character CJK/non-ASCII text atomically via Ctrl+V while preserving any
/// previous plain-text clipboard content (and refusing to overwrite non-text clipboard items
/// such as screenshots or copied files, falling back cleanly to `KEYEVENTF_UNICODE`).
fn try_paste_preserving_clipboard(target: &WindowInfo, text: &str) -> bool {
    let Some(snap) = snapshot_clipboard_text_only() else {
        return false;
    };
    if matches!(snap, ClipboardSnapshot::NonText) {
        return false;
    }
    let normalized = normalize_windows_newlines(text);
    if set_clipboard_unicode(&normalized).is_err() {
        return false;
    }
    std::thread::sleep(Duration::from_millis(24));
    let pasted = send_keys_sync(target, &[("v".into(), vec!["ctrl".into()])]).is_ok();
    // Heavy desktop office apps (e.g. spreadsheets in Ready Mode under memory load) can take
    // 200-350ms to asynchronously read CF_UNICODETEXT via OLE; wait cleanly before restoring
    // or clearing the clipboard so long pasted strings are never dropped to empty.
    std::thread::sleep(Duration::from_millis(420));
    match snap {
        ClipboardSnapshot::Text(prev) => {
            let _ = set_clipboard_unicode(&prev);
        }
        ClipboardSnapshot::Empty => clear_clipboard(),
        ClipboardSnapshot::NonText => {}
    }
    pasted
}

/// Normalize chord syntax so `("s", ["ctrl"])`, `("ctrl+s", [])`, and redundant inline forms
/// like `("ctrl+g", ["ctrl"])` all map cleanly to a single key and deduplicated modifiers.
fn parse_chord<'a>(key: &'a str, mods: &'a [String]) -> (String, Vec<String>) {
    if !key.contains('+') || key.trim() == "+" {
        return (key.to_string(), mods.to_vec());
    }
    let parts: Vec<&str> = key
        .split('+')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() >= 2
        && parts[..parts.len() - 1].iter().all(|m| {
            matches!(
                m.to_lowercase().as_str(),
                "ctrl" | "control" | "alt" | "menu" | "shift" | "win" | "meta" | "super"
            )
        })
    {
        let mut parsed_mods: Vec<String> = mods.iter().map(|s| s.to_lowercase()).collect();
        for m in &parts[..parts.len() - 1] {
            let low = m.to_lowercase();
            if !parsed_mods.iter().any(|existing| existing == &low) {
                parsed_mods.push(low);
            }
        }
        return (parts[parts.len() - 1].to_string(), parsed_mods);
    }
    (key.to_string(), mods.to_vec())
}

/// Modifier shortcuts that open a new tab, focus an address bar, or open a modal dialog
/// (`Ctrl+T`, `Ctrl+N`, `Ctrl+L`, `Alt+D`, `Ctrl+O`, `Ctrl+S`, `Ctrl+H`) need a short focus
/// settle pause before a subsequent chord in the same batch fires.
fn chord_needs_focus_settle(key: &str, mods: &[String]) -> bool {
    if mods.is_empty() {
        return false;
    }
    let k = key.trim().to_ascii_lowercase();
    let has_ctrl = mods
        .iter()
        .any(|m| matches!(m.to_ascii_lowercase().as_str(), "ctrl" | "control"));
    let has_alt = mods
        .iter()
        .any(|m| matches!(m.to_ascii_lowercase().as_str(), "alt" | "menu"));
    (has_ctrl && matches!(k.as_str(), "t" | "n" | "l" | "o" | "s" | "h"))
        || (has_alt && k == "d")
}

pub fn send_keys_sync(
    target: &WindowInfo,
    chords: &[(String, Vec<String>)],
) -> std::result::Result<(), String> {
    let _hwnd = resolve_foreground_hwnd(target)?;
    for (chord_idx, (raw_key, raw_mods)) in chords.iter().enumerate() {
        // Explicit IME-bypassing literal text sequence from agent `send_keys(text=...)`
        if raw_mods.is_empty() {
            if let Some(lit) = raw_key.strip_prefix("\0lit:") {
                let (paste_body, trailing_enter) = split_trailing_enter(lit);
                if !paste_body.is_empty()
                    && should_use_clipboard_paste_for_literal(paste_body)
                    && try_paste_preserving_clipboard(target, paste_body)
                {
                    if trailing_enter {
                        if !send_vk_event(VK_RETURN, false) {
                            return Err(SENDINPUT_BLOCKED_ERR.into());
                        }
                        std::thread::sleep(Duration::from_millis(16));
                        if !send_vk_event(VK_RETURN, true) {
                            return Err(SENDINPUT_BLOCKED_ERR.into());
                        }
                    }
                    continue;
                }
                for ch in lit.chars() {
                    if ch == '\n' || ch == '\r' {
                        if !send_vk_event(VK_RETURN, false) {
                            return Err(SENDINPUT_BLOCKED_ERR.into());
                        }
                        std::thread::sleep(Duration::from_millis(16));
                        if !send_vk_event(VK_RETURN, true) {
                            return Err(SENDINPUT_BLOCKED_ERR.into());
                        }
                    } else if ch == '\t' {
                        if !send_vk_event(VK_TAB, false) {
                            return Err(SENDINPUT_BLOCKED_ERR.into());
                        }
                        std::thread::sleep(Duration::from_millis(16));
                        if !send_vk_event(VK_TAB, true) {
                            return Err(SENDINPUT_BLOCKED_ERR.into());
                        }
                    } else if !send_unicode_scalar(ch) {
                        return Err(SENDINPUT_BLOCKED_ERR.into());
                    }
                    // 16ms (>= 1 full Windows 15.6ms timer tick) prevents Win11 WinUI 3
                    // TextInputHost from overwriting pending VK_PACKET slots on short fallbacks.
                    std::thread::sleep(Duration::from_millis(16));
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        }
        let (key, mods) = parse_chord(raw_key, raw_mods);
        let mod_vks: Vec<VIRTUAL_KEY> = mods.iter().filter_map(|m| map_vk(m)).collect();
        // Send printable non-modifier characters via Unicode when mods are empty and key isn't a named special key
        if mod_vks.is_empty() {
            let trimmed = key.trim();
            let mut chars = trimmed.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                if !ch.is_ascii_alphanumeric() {
                    if !send_unicode_scalar(ch) {
                        return Err(SENDINPUT_BLOCKED_ERR.into());
                    }
                    std::thread::sleep(Duration::from_millis(14));
                    continue;
                }
            }
        }
        let Some(main_vk) = map_vk(&key) else {
            if mod_vks.is_empty() {
                let (paste_body, trailing_enter) = split_trailing_enter(&key);
                if !paste_body.is_empty()
                    && should_use_clipboard_paste_for_literal(paste_body)
                    && try_paste_preserving_clipboard(target, paste_body)
                {
                    if trailing_enter {
                        if !send_vk_event(VK_RETURN, false) {
                            return Err(SENDINPUT_BLOCKED_ERR.into());
                        }
                        std::thread::sleep(Duration::from_millis(16));
                        if !send_vk_event(VK_RETURN, true) {
                            return Err(SENDINPUT_BLOCKED_ERR.into());
                        }
                    }
                    continue;
                }
                for ch in key.chars() {
                    if ch == '\n' {
                        if !send_vk_event(VK_RETURN, false) {
                            return Err(SENDINPUT_BLOCKED_ERR.into());
                        }
                        std::thread::sleep(Duration::from_millis(16));
                        if !send_vk_event(VK_RETURN, true) {
                            return Err(SENDINPUT_BLOCKED_ERR.into());
                        }
                    } else if !send_unicode_scalar(ch) {
                        return Err(SENDINPUT_BLOCKED_ERR.into());
                    }
                    std::thread::sleep(Duration::from_millis(16));
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            return Err(format!(
                "unsupported key '{}' with modifiers {:?}",
                key, mods
            ));
        };
        let mut pressed_mods: Vec<VIRTUAL_KEY> = Vec::with_capacity(mod_vks.len());
        for &m in &mod_vks {
            if !send_vk_event(m, false) {
                for &pm in pressed_mods.iter().rev() {
                    let _ = send_vk_event(pm, true);
                }
                return Err(SENDINPUT_BLOCKED_ERR.into());
            }
            pressed_mods.push(m);
        }
        if !pressed_mods.is_empty() {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !send_vk_event(main_vk, false) {
            for &pm in pressed_mods.iter().rev() {
                let _ = send_vk_event(pm, true);
            }
            return Err(SENDINPUT_BLOCKED_ERR.into());
        }
        let hold_ms = if pressed_mods.is_empty() { 8 } else { 20 };
        std::thread::sleep(Duration::from_millis(hold_ms));
        let up_ok = send_vk_event(main_vk, true);
        if !pressed_mods.is_empty() {
            std::thread::sleep(Duration::from_millis(20));
            for &m in pressed_mods.iter().rev() {
                let _ = send_vk_event(m, true);
            }
        }
        if !up_ok {
            return Err(SENDINPUT_BLOCKED_ERR.into());
        }
        let gap_ms = if pressed_mods.is_empty() {
            14
        } else if chord_idx + 1 < chords.len() && chord_needs_focus_settle(&key, &mods) {
            120
        } else {
            30
        };
        std::thread::sleep(Duration::from_millis(gap_ms));
    }
    Ok(())
}

pub fn set_clipboard_unicode(text: &str) -> Result<()> {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * 2;
    unsafe {
        let mut opened = false;
        for _ in 0..8 {
            if OpenClipboard(HWND::default()).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if !opened {
            anyhow::bail!("OpenClipboard failed");
        }
        let res = (|| -> Result<()> {
            EmptyClipboard()?;
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                anyhow::bail!("GlobalLock failed");
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, bytes);
            let _ = GlobalUnlock(hmem);
            SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(hmem.0))?;
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}

pub fn paste_text_sync(target: &WindowInfo, text: &str) -> std::result::Result<(), String> {
    let _hwnd = resolve_foreground_hwnd(target)?;
    let normalized = normalize_windows_newlines(text);
    set_clipboard_unicode(&normalized).map_err(|e| format!("failed to write clipboard: {}", e))?;
    std::thread::sleep(Duration::from_millis(25));
    send_keys_sync(target, &[("v".into(), vec!["ctrl".into()])])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_paste_routing_keeps_short_bmp_direct_and_pastes_long_multiline_or_astral() {
        assert!(!should_use_clipboard_paste_for_literal("Done"));
        assert!(!should_use_clipboard_paste_for_literal("=SUM(A1:A5)"));
        assert!(!should_use_clipboard_paste_for_literal("237*27="));
        assert!(!should_use_clipboard_paste_for_literal("B6\n"));
        assert!(should_use_clipboard_paste_for_literal("正式版"));
        assert!(should_use_clipboard_paste_for_literal("明天三点开会 ✅"));
        assert!(should_use_clipboard_paste_for_literal("进度同步 🚀"));
        assert!(should_use_clipboard_paste_for_literal("Line 1\nLine 2"));
        assert!(should_use_clipboard_paste_for_literal(
            "https://example.com/search?q=systems"
        ));
        let long_cjk = "明天下午三点在会议室同步本周的实验结果与下一阶段的产品迭代计划，请大家提前把核心数据和截图整理好并放到共享目录里。";
        assert!(should_use_clipboard_paste_for_literal(long_cjk));

        assert_eq!(split_trailing_enter("B6\n"), ("B6", true));
        assert_eq!(split_trailing_enter("Line 1\nLine 2\r\n"), ("Line 1\nLine 2", true));
        assert_eq!(split_trailing_enter("plain"), ("plain", false));
        assert_eq!(normalize_windows_newlines("a\nb\r\nc"), "a\r\nb\r\nc");

        let (k, m) = parse_chord("ctrl+g", &["ctrl".into()]);
        assert_eq!(k, "g");
        assert_eq!(m, vec!["ctrl".to_string()]);
    }

    #[test]
    fn build_mouse_abs_input_always_tags_kvdive_extra_info_and_abs_flags() {
        for flag in [MOUSEEVENTF_MOVE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP] {
            let inp = build_mouse_abs_input(100, 200, flag);
            assert_eq!(inp.r#type, INPUT_MOUSE);
            let mi = unsafe { inp.Anonymous.mi };
            assert_eq!(mi.dwExtraInfo, crate::KVDIVE_INPUT_EXTRA_INFO);
            assert_ne!(mi.dwFlags.0 & MOUSEEVENTF_ABSOLUTE.0, 0);
            assert_ne!(mi.dwFlags.0 & MOUSEEVENTF_VIRTUALDESK.0, 0);
            assert_ne!(mi.dwFlags.0 & flag.0, 0);
        }

        let wheel = build_mouse_wheel_input(-3);
        assert_eq!(wheel.r#type, INPUT_MOUSE);
        let wmi = unsafe { wheel.Anonymous.mi };
        assert_eq!(wmi.dwExtraInfo, crate::KVDIVE_INPUT_EXTRA_INFO);
        assert_eq!(wmi.dwFlags, MOUSEEVENTF_WHEEL);
    }

    #[test]
    fn left_button_guard_releases_on_early_drop_and_avoids_double_release() {
        use std::cell::RefCell;
        use std::rc::Rc;

        // 1. Early drop (cancellation/error) releases at the latest tracked position exactly once.
        let calls: Rc<RefCell<Vec<(i32, i32)>>> = Rc::new(RefCell::new(Vec::new()));
        {
            let log = calls.clone();
            let mut guard = LeftButtonGuard::new_held(10, 20, move |x, y| {
                log.borrow_mut().push((x, y));
                true
            });
            guard.update_pos(55, 77);
        }
        assert_eq!(*calls.borrow(), vec![(55, 77)]);

        // 2. Explicit release invokes callback once and subsequent Drop is a no-op.
        let calls2: Rc<RefCell<Vec<(i32, i32)>>> = Rc::new(RefCell::new(Vec::new()));
        {
            let log = calls2.clone();
            let guard = LeftButtonGuard::new_held(10, 20, move |x, y| {
                log.borrow_mut().push((x, y));
                true
            });
            guard.release(99, 88).expect("release ok");
        }
        assert_eq!(*calls2.borrow(), vec![(99, 88)]);

        // 3. Explicit release error propagates cleanly without double release.
        let calls3: Rc<RefCell<Vec<(i32, i32)>>> = Rc::new(RefCell::new(Vec::new()));
        {
            let log = calls3.clone();
            let guard = LeftButtonGuard::new_held(1, 2, move |x, y| {
                log.borrow_mut().push((x, y));
                false
            });
            let err = guard.release(3, 4).unwrap_err();
            assert!(err.contains("SendInput blocked"));
        }
        assert_eq!(*calls3.borrow(), vec![(3, 4)]);
    }

    #[test]
    fn input_interruption_detects_takeover_epoch_or_deactivation_without_false_trips() {
        // Headless / no-HUD run (agent_active=false throughout) never trips unless epoch bumps.
        assert!(!is_input_interrupted(0, 0, false, false));
        assert!(is_input_interrupted(0, 1, false, false));

        // Active HUD turn continues while active and epoch unchanged.
        assert!(!is_input_interrupted(5, 5, true, true));
        // Real user takeover/stop either bumps epoch or flips agent_active -> false.
        assert!(is_input_interrupted(5, 6, true, true));
        assert!(is_input_interrupted(5, 5, true, false));
    }

    #[test]
    fn validation_helpers_return_actionable_errors() {
        let bad_target = WindowInfo {
            id: "not-a-handle".into(),
            title: "Paint".into(),
            ..Default::default()
        };
        let err = resolve_foreground_hwnd(&bad_target).unwrap_err();
        assert!(err.contains("invalid target window handle"), "err={err}");

        let empty_err = stroke_paths_window_relative_sync(&bad_target, &[]).unwrap_err();
        assert!(empty_err.contains("empty strokes"), "err={empty_err}");

        let fg_err =
            format_not_foreground_error("100", "Paint", Some("200"), "File Explorer");
        assert!(fg_err.contains("is not in foreground"), "err={fg_err}");
        assert!(fg_err.contains("File Explorer"), "err={fg_err}");

        let prot_err = format_protected_point_error(1600, 40, [850, 35], "KV-Dive HUD");
        assert!(prot_err.contains("protected HUD/overlay area"), "err={prot_err}");
        assert!(prot_err.contains("[850, 35]"), "err={prot_err}");
        assert!(prot_err.contains("1600, 40"), "err={prot_err}");
    }

    #[test]
    fn adaptive_drag_steps_and_scroll_chunks_scale_cleanly() {
        assert_eq!(compute_drag_steps(100, 100, 140, 100), 16);
        assert!(compute_drag_steps(100, 100, 700, 100) >= 40);
        assert_eq!(compute_drag_steps(0, 0, 2000, 0), 48);

        assert!(split_scroll_chunks(0).is_empty());
        assert_eq!(split_scroll_chunks(-3), vec![-3]);
        assert_eq!(split_scroll_chunks(-10), vec![-4, -4, -2]);
        assert_eq!(split_scroll_chunks(9), vec![4, 4, 1]);

        assert!(chord_needs_focus_settle("t", &["ctrl".into()]));
        assert!(chord_needs_focus_settle("l", &["ctrl".into()]));
        assert!(chord_needs_focus_settle("d", &["alt".into()]));
        assert!(!chord_needs_focus_settle("a", &["ctrl".into()]));
        assert!(!chord_needs_focus_settle("t", &[]));
    }
}
