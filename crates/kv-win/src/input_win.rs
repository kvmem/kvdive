#![cfg(windows)]

use crate::capture_win::{
    clamped_window_rect, sample_region_luma, topmost_overlays, virtual_screen_rect,
};
use crate::display_geom::{
    crop_rect_in_bounds, map_window_thousandths, point_in_bounds, to_abs_virtual_coords,
};
use crate::windows_win::{id_to_hwnd, is_protected_overlay_title, window_rect_dpi, window_title};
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
    MOUSEINPUT, VIRTUAL_KEY, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1,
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

fn to_abs_virtual(x: i32, y: i32) -> (i32, i32) {
    to_abs_virtual_coords(x, y, virtual_screen_rect())
}

pub fn click_point_raw(x: i32, y: i32) -> bool {
    click_point_raw_button(x, y, MouseButton::Left)
}

pub fn click_point_raw_button(x: i32, y: i32, button: MouseButton) -> bool {
    let (ax, ay) = to_abs_virtual(x, y);
    let send = |flags| unsafe {
        let inp = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ax,
                    dy: ay,
                    mouseData: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                },
            },
        };
        SendInput(&[inp], std::mem::size_of::<INPUT>() as i32) == 1
    };
    let abs = MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    if !send(abs | MOUSEEVENTF_MOVE) {
        return false;
    }
    std::thread::sleep(Duration::from_millis(45));
    match button {
        MouseButton::Left => {
            if !send(abs | MOUSEEVENTF_LEFTDOWN) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(35));
            send(abs | MOUSEEVENTF_LEFTUP)
        }
        MouseButton::Right => {
            if !send(abs | MOUSEEVENTF_RIGHTDOWN) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(35));
            send(abs | MOUSEEVENTF_RIGHTUP)
        }
        MouseButton::Double => {
            if !send(abs | MOUSEEVENTF_LEFTDOWN) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(30));
            if !send(abs | MOUSEEVENTF_LEFTUP) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(60));
            if !send(abs | MOUSEEVENTF_LEFTDOWN) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(30));
            send(abs | MOUSEEVENTF_LEFTUP)
        }
        MouseButton::Hover => true,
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

pub fn click_window_relative_sync(target: &WindowInfo, x_thou: i32, y_thou: i32) -> bool {
    click_window_relative_button_sync(target, x_thou, y_thou, MouseButton::Left)
}

pub fn click_window_relative_button_sync(
    target: &WindowInfo,
    x_thou: i32,
    y_thou: i32,
    button: MouseButton,
) -> bool {
    let Some(hwnd) = id_to_hwnd(&target.id) else {
        return false;
    };
    if unsafe { GetForegroundWindow() != hwnd } {
        return false;
    }
    let Some(rect) = clamped_window_rect(hwnd).or_else(|| {
        window_rect_dpi(hwnd).map(|r| [r.left, r.top, r.right, r.bottom])
    }) else {
        return false;
    };
    let (x, y) = map_window_thousandths(rect, x_thou, y_thou);
    if is_protected_at(x, y) {
        return false;
    }
    click_point_raw_button(x, y, button)
}

pub fn drag_window_relative_sync(
    target: &WindowInfo,
    from_x_thou: i32,
    from_y_thou: i32,
    to_x_thou: i32,
    to_y_thou: i32,
) -> bool {
    let Some(hwnd) = id_to_hwnd(&target.id) else {
        return false;
    };
    if unsafe { GetForegroundWindow() != hwnd } {
        return false;
    }
    let Some(rect) = clamped_window_rect(hwnd).or_else(|| {
        window_rect_dpi(hwnd).map(|r| [r.left, r.top, r.right, r.bottom])
    }) else {
        return false;
    };
    let (sx, sy) = map_window_thousandths(rect, from_x_thou, from_y_thou);
    let (ex, ey) = map_window_thousandths(rect, to_x_thou, to_y_thou);
    if is_protected_at(sx, sy) || is_protected_at(ex, ey) {
        return false;
    }
    let send_at = |x: i32, y: i32, flags| -> bool {
        let (ax, ay) = to_abs_virtual(x, y);
        unsafe {
            let inp = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: ax,
                        dy: ay,
                        mouseData: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                    },
                },
            };
            SendInput(&[inp], std::mem::size_of::<INPUT>() as i32) == 1
        }
    };
    let abs = MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    if !send_at(sx, sy, abs | MOUSEEVENTF_MOVE) {
        return false;
    }
    std::thread::sleep(Duration::from_millis(40));
    if !send_at(sx, sy, abs | MOUSEEVENTF_LEFTDOWN) {
        return false;
    }
    std::thread::sleep(Duration::from_millis(40));
    let steps = 16i32;
    for i in 1..=steps {
        let ix = sx + ((ex - sx) * i) / steps;
        let iy = sy + ((ey - sy) * i) / steps;
        let _ = send_at(ix, iy, abs | MOUSEEVENTF_MOVE);
        std::thread::sleep(Duration::from_millis(14));
    }
    std::thread::sleep(Duration::from_millis(40));
    send_at(ex, ey, abs | MOUSEEVENTF_LEFTUP)
}

/// Trace one or more continuous freehand mouse strokes (`0..1000` window-relative points)
/// using adaptive pixel-space stepping so drawing/whiteboard apps capture smooth curves
/// without stair-stepping or skipped segments.
pub fn stroke_paths_window_relative_sync(
    target: &WindowInfo,
    strokes: &[Vec<[i32; 2]>],
) -> bool {
    if strokes.is_empty() {
        return false;
    }
    let Some(hwnd) = id_to_hwnd(&target.id) else {
        return false;
    };
    if unsafe { GetForegroundWindow() != hwnd } {
        return false;
    }
    let Some(rect) = clamped_window_rect(hwnd)
        .or_else(|| window_rect_dpi(hwnd).map(|r| [r.left, r.top, r.right, r.bottom]))
    else {
        return false;
    };

    // Map all strokes to screen pixels and reject the batch if any point hits a protected area.
    let mut pixel_strokes: Vec<Vec<(i32, i32)>> = Vec::with_capacity(strokes.len());
    for stroke in strokes {
        if stroke.len() < 2 {
            continue;
        }
        let mut pts = Vec::with_capacity(stroke.len());
        for pt in stroke {
            let (px, py) = map_window_thousandths(rect, pt[0], pt[1]);
            if is_protected_at(px, py) {
                return false;
            }
            pts.push((px, py));
        }
        pixel_strokes.push(pts);
    }
    if pixel_strokes.is_empty() {
        return false;
    }

    let send_at = |x: i32, y: i32, flags| -> bool {
        let (ax, ay) = to_abs_virtual(x, y);
        unsafe {
            let inp = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: ax,
                        dy: ay,
                        mouseData: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            SendInput(&[inp], std::mem::size_of::<INPUT>() as i32) == 1
        }
    };
    let abs = MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;

    for (s_idx, pts) in pixel_strokes.iter().enumerate() {
        let (sx, sy) = pts[0];
        if !send_at(sx, sy, abs | MOUSEEVENTF_MOVE) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(22));
        if !send_at(sx, sy, abs | MOUSEEVENTF_LEFTDOWN) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(22));

        let mut last = (sx, sy);
        let mut since_sleep_px = 0.0f64;
        for idx in 1..pts.len() {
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
                    let ix = last.0 + (dx * k) / substeps;
                    let iy = last.1 + (dy * k) / substeps;
                    let _ = send_at(ix, iy, abs | MOUSEEVENTF_MOVE);
                    std::thread::sleep(Duration::from_millis(4));
                }
                since_sleep_px = 0.0;
            } else {
                let _ = send_at(nx, ny, abs | MOUSEEVENTF_MOVE);
                since_sleep_px += dist_px;
                if since_sleep_px >= 12.0 || is_corner {
                    std::thread::sleep(Duration::from_millis(4));
                    since_sleep_px = 0.0;
                }
            }
            last = (nx, ny);
        }

        std::thread::sleep(Duration::from_millis(22));
        if !send_at(last.0, last.1, abs | MOUSEEVENTF_LEFTUP) {
            return false;
        }
        if s_idx + 1 < pixel_strokes.len() {
            std::thread::sleep(Duration::from_millis(24));
        }
    }
    true
}

pub fn scroll_window_sync(target: &WindowInfo, delta_lines: i32) -> bool {
    let Some(hwnd) = id_to_hwnd(&target.id) else {
        return false;
    };
    if unsafe { GetForegroundWindow() != hwnd } {
        return false;
    }
    let Some(r) = window_rect_dpi(hwnd) else {
        return false;
    };
    let cx = r.left + (r.right - r.left) / 2;
    let cy = r.top + (r.bottom - r.top) / 2;
    let (ax, ay) = to_abs_virtual(cx, cy);
    unsafe {
        let mv = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ax,
                    dy: ay,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                },
            },
        };
        let wheel = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: (delta_lines * 120) as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                },
            },
        };
        SendInput(&[mv, wheel], std::mem::size_of::<INPUT>() as i32) == 2
    }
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

fn send_unicode_scalar(ch: char) {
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
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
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
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

/// BMP text (including Chinese, ASCII, and BMP symbols like `✅`) bypasses Windows Chinese IME
/// cleanly via direct `KEYEVENTF_UNICODE` without touching the clipboard. Only astral emoji
/// (`U+10000+`, which WinUI 3 RichEdit drops over `WM_CHAR`) or long non-ASCII paragraphs (`>=48`
/// chars) route through clipboard-preserving `Ctrl+V` paste.
fn should_use_clipboard_paste_for_literal(lit: &str) -> bool {
    lit.chars().any(|c| (c as u32) > 0xFFFF) || (!lit.is_ascii() && lit.chars().count() >= 48)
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
    if set_clipboard_unicode(text).is_err() {
        return false;
    }
    std::thread::sleep(Duration::from_millis(24));
    let pasted = send_keys_sync(target, &[("v".into(), vec!["ctrl".into()])]);
    std::thread::sleep(Duration::from_millis(160));
    match snap {
        ClipboardSnapshot::Text(prev) => {
            let _ = set_clipboard_unicode(&prev);
        }
        ClipboardSnapshot::Empty => clear_clipboard(),
        ClipboardSnapshot::NonText => {}
    }
    pasted
}

/// Normalize chord syntax so both `("s", ["ctrl"])` and `("ctrl+s", [])` work cleanly.
fn parse_chord<'a>(key: &'a str, mods: &'a [String]) -> (String, Vec<String>) {
    if !mods.is_empty() || !key.contains('+') || key.trim() == "+" {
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
        let parsed_mods = parts[..parts.len() - 1]
            .iter()
            .map(|s| s.to_lowercase())
            .collect();
        return (parts[parts.len() - 1].to_string(), parsed_mods);
    }
    (key.to_string(), mods.to_vec())
}

pub fn send_keys_sync(target: &WindowInfo, chords: &[(String, Vec<String>)]) -> bool {
    let Some(hwnd) = id_to_hwnd(&target.id) else {
        return false;
    };
    if unsafe { GetForegroundWindow() != hwnd } {
        return false;
    }
    for (raw_key, raw_mods) in chords {
        // Explicit IME-bypassing literal text sequence from agent `send_keys(text=...)`
        if raw_mods.is_empty() {
            if let Some(lit) = raw_key.strip_prefix("\0lit:") {
                if should_use_clipboard_paste_for_literal(lit)
                    && try_paste_preserving_clipboard(target, lit)
                {
                    continue;
                }
                for ch in lit.chars() {
                    if ch == '\n' || ch == '\r' {
                        send_vk_event(VK_RETURN, false);
                        std::thread::sleep(Duration::from_millis(16));
                        send_vk_event(VK_RETURN, true);
                    } else if ch == '\t' {
                        send_vk_event(VK_TAB, false);
                        std::thread::sleep(Duration::from_millis(16));
                        send_vk_event(VK_TAB, true);
                    } else {
                        send_unicode_scalar(ch);
                    }
                    // >= 1 frame (18ms) prevents Win11 WinUI 3 TextInputHost from overwriting
                    // pending VK_PACKET slots before TranslateMessage drains the previous char.
                    std::thread::sleep(Duration::from_millis(18));
                }
                std::thread::sleep(Duration::from_millis(28));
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
                    send_unicode_scalar(ch);
                    std::thread::sleep(Duration::from_millis(24));
                    continue;
                }
            }
        }
        let Some(main_vk) = map_vk(&key) else {
            if mod_vks.is_empty() {
                if should_use_clipboard_paste_for_literal(&key)
                    && try_paste_preserving_clipboard(target, &key)
                {
                    continue;
                }
                for ch in key.chars() {
                    if ch == '\n' {
                        send_vk_event(VK_RETURN, false);
                        std::thread::sleep(Duration::from_millis(16));
                        send_vk_event(VK_RETURN, true);
                    } else {
                        send_unicode_scalar(ch);
                    }
                    // >= 1 frame (18ms) prevents Win11 WinUI 3 TextInputHost from overwriting
                    // pending VK_PACKET slots before TranslateMessage drains the previous char.
                    std::thread::sleep(Duration::from_millis(18));
                }
                std::thread::sleep(Duration::from_millis(28));
                continue;
            }
            return false;
        };
        for &m in &mod_vks {
            if !send_vk_event(m, false) {
                return false;
            }
        }
        if !mod_vks.is_empty() {
            std::thread::sleep(Duration::from_millis(25));
        }
        if !send_vk_event(main_vk, false) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
        if !send_vk_event(main_vk, true) {
            return false;
        }
        if !mod_vks.is_empty() {
            std::thread::sleep(Duration::from_millis(25));
            for &m in mod_vks.iter().rev() {
                let _ = send_vk_event(m, true);
            }
        }
        std::thread::sleep(Duration::from_millis(45));
    }
    true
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

pub fn paste_text_sync(target: &WindowInfo, text: &str) -> bool {
    let Some(hwnd) = id_to_hwnd(&target.id) else {
        return false;
    };
    if unsafe { GetForegroundWindow() != hwnd } {
        return false;
    }
    if set_clipboard_unicode(text).is_err() {
        return false;
    }
    std::thread::sleep(Duration::from_millis(25));
    send_keys_sync(target, &[("v".into(), vec!["ctrl".into()])])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_paste_routing_keeps_bmp_direct_and_pastes_astral_or_long_cjk() {
        assert!(!should_use_clipboard_paste_for_literal("Done"));
        assert!(!should_use_clipboard_paste_for_literal("=SUM(A1:A5)"));
        assert!(!should_use_clipboard_paste_for_literal("明天三点开会 ✅"));
        assert!(should_use_clipboard_paste_for_literal("进度同步 🚀"));
        let long_cjk = "明天下午三点在会议室同步本周的实验结果与下一阶段的产品迭代计划，请大家提前把核心数据和截图整理好并放到共享目录里。";
        assert!(should_use_clipboard_paste_for_literal(long_cjk));
    }
}
