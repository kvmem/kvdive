//! Native macOS mouse, scroll, keyboard chord, and clipboard-paste injection via
//! CoreGraphics `CGEvent` + `/usr/bin/pbcopy` / `/usr/bin/pbpaste`.

use crate::mac::capture::sample_region_luma;
use crate::mac::ffi::{
    CfRef, CGEventCreateKeyboardEvent, CGEventCreateMouseEvent, CGEventCreateScrollWheelEvent2,
    CGEventKeyboardSetUnicodeString, CGEventPost, CGEventSetFlags, CGEventSetIntegerValueField,
    CGPoint, K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND,
    K_CG_EVENT_FLAG_MASK_CONTROL, K_CG_EVENT_FLAG_MASK_SHIFT, K_CG_EVENT_LEFT_MOUSE_DOWN,
    K_CG_EVENT_LEFT_MOUSE_DRAGGED, K_CG_EVENT_LEFT_MOUSE_UP, K_CG_EVENT_MOUSE_MOVED,
    K_CG_EVENT_RIGHT_MOUSE_DOWN, K_CG_EVENT_RIGHT_MOUSE_UP, K_CG_HID_EVENT_TAP,
    K_CG_MOUSE_BUTTON_LEFT, K_CG_MOUSE_BUTTON_RIGHT, K_CG_MOUSE_EVENT_CLICK_STATE,
    K_CG_SCROLL_EVENT_UNIT_LINE,
};
use crate::mac::windows::{focus_window_sync, is_protected_title, list_windows_sync, parse_bounds_str, window_rect_for_target};
use kv_core::types::{MouseButton, OverlayClickResult, Rect, WindowInfo};
use std::io::Write;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static INPUT_CANCELLED: AtomicBool = AtomicBool::new(false);

pub fn is_input_cancelled() -> bool {
    INPUT_CANCELLED.load(Ordering::Acquire)
}

pub fn clear_input_cancel() {
    INPUT_CANCELLED.store(false, Ordering::Release);
}

/// Immediately set the cancellation flag and release common modifier keys so emergency stop
/// never leaves a stuck modifier on macOS.
pub fn cancel_and_release_inputs_now() {
    INPUT_CANCELLED.store(true, Ordering::Release);
    // Modifier virtual keycodes: Command(0x37), Shift(0x38), Option(0x3A), Control(0x3B)
    for vk in [0x37u16, 0x38, 0x3A, 0x3B] {
        post_key_event(vk, false, 0, None);
    }
}

pub fn window_relative_to_screen_pt(rect: &Rect, x_thousandths: i32, y_thousandths: i32) -> (f64, f64) {
    let w = rect.width().max(1) as f64;
    let h = rect.height().max(1) as f64;
    let rx = x_thousandths.clamp(0, 1000) as f64 / 1000.0;
    let ry = y_thousandths.clamp(0, 1000) as f64 / 1000.0;
    (rect.left as f64 + w * rx, rect.top as f64 + h * ry)
}

fn post_mouse_event(ev_type: u32, pt: CGPoint, button: u32, click_state: Option<i64>) {
    let Some(ev) = (unsafe { CfRef::from_owned(CGEventCreateMouseEvent(ptr::null(), ev_type, pt, button)) }) else {
        return;
    };
    if let Some(cs) = click_state {
        unsafe {
            CGEventSetIntegerValueField(ev.as_ptr(), K_CG_MOUSE_EVENT_CLICK_STATE, cs);
        }
    }
    unsafe {
        CGEventPost(K_CG_HID_EVENT_TAP, ev.as_ptr());
    }
}

fn post_key_event(vk: u16, key_down: bool, flags: u64, unicode: Option<&[u16]>) {
    let Some(ev) = (unsafe { CfRef::from_owned(CGEventCreateKeyboardEvent(ptr::null(), vk, key_down)) }) else {
        return;
    };
    unsafe {
        // Explicitly clear/apply flags so stale system modifier state never leaks into key taps.
        CGEventSetFlags(ev.as_ptr(), flags);
        if let Some(u) = unicode {
            CGEventKeyboardSetUnicodeString(ev.as_ptr(), u.len(), u.as_ptr());
        }
        CGEventPost(K_CG_HID_EVENT_TAP, ev.as_ptr());
    }
}

pub fn click_window_relative_button_sync(
    target: &WindowInfo,
    x_thousandths: i32,
    y_thousandths: i32,
    button: MouseButton,
) -> bool {
    if is_input_cancelled() {
        return false;
    }
    let _ = focus_window_sync(target);
    std::thread::sleep(Duration::from_millis(25));
    let Some(rect) = window_rect_for_target(target) else {
        return false;
    };
    let (sx, sy) = window_relative_to_screen_pt(&rect, x_thousandths, y_thousandths);
    let pt = CGPoint { x: sx, y: sy };
    post_mouse_event(K_CG_EVENT_MOUSE_MOVED, pt, K_CG_MOUSE_BUTTON_LEFT, None);
    std::thread::sleep(Duration::from_millis(12));
    if is_input_cancelled() {
        return false;
    }

    match button {
        MouseButton::Hover => true,
        MouseButton::Left => {
            post_mouse_event(K_CG_EVENT_LEFT_MOUSE_DOWN, pt, K_CG_MOUSE_BUTTON_LEFT, Some(1));
            std::thread::sleep(Duration::from_millis(18));
            post_mouse_event(K_CG_EVENT_LEFT_MOUSE_UP, pt, K_CG_MOUSE_BUTTON_LEFT, Some(1));
            true
        }
        MouseButton::Right => {
            post_mouse_event(K_CG_EVENT_RIGHT_MOUSE_DOWN, pt, K_CG_MOUSE_BUTTON_RIGHT, Some(1));
            std::thread::sleep(Duration::from_millis(18));
            post_mouse_event(K_CG_EVENT_RIGHT_MOUSE_UP, pt, K_CG_MOUSE_BUTTON_RIGHT, Some(1));
            true
        }
        MouseButton::Double => {
            post_mouse_event(K_CG_EVENT_LEFT_MOUSE_DOWN, pt, K_CG_MOUSE_BUTTON_LEFT, Some(1));
            std::thread::sleep(Duration::from_millis(14));
            post_mouse_event(K_CG_EVENT_LEFT_MOUSE_UP, pt, K_CG_MOUSE_BUTTON_LEFT, Some(1));
            std::thread::sleep(Duration::from_millis(45));
            post_mouse_event(K_CG_EVENT_LEFT_MOUSE_DOWN, pt, K_CG_MOUSE_BUTTON_LEFT, Some(2));
            std::thread::sleep(Duration::from_millis(14));
            post_mouse_event(K_CG_EVENT_LEFT_MOUSE_UP, pt, K_CG_MOUSE_BUTTON_LEFT, Some(2));
            true
        }
    }
}

pub fn drag_window_relative_sync(
    target: &WindowInfo,
    from_x_thousandths: i32,
    from_y_thousandths: i32,
    to_x_thousandths: i32,
    to_y_thousandths: i32,
) -> bool {
    if is_input_cancelled() {
        return false;
    }
    let _ = focus_window_sync(target);
    std::thread::sleep(Duration::from_millis(25));
    let Some(rect) = window_rect_for_target(target) else {
        return false;
    };
    let (fx, fy) = window_relative_to_screen_pt(&rect, from_x_thousandths, from_y_thousandths);
    let (tx, ty) = window_relative_to_screen_pt(&rect, to_x_thousandths, to_y_thousandths);
    let start = CGPoint { x: fx, y: fy };
    let end = CGPoint { x: tx, y: ty };

    post_mouse_event(K_CG_EVENT_MOUSE_MOVED, start, K_CG_MOUSE_BUTTON_LEFT, None);
    std::thread::sleep(Duration::from_millis(12));
    post_mouse_event(K_CG_EVENT_LEFT_MOUSE_DOWN, start, K_CG_MOUSE_BUTTON_LEFT, Some(1));
    std::thread::sleep(Duration::from_millis(18));

    let steps = 14usize;
    let mut last_pt = start;
    for i in 1..=steps {
        if is_input_cancelled() {
            post_mouse_event(K_CG_EVENT_LEFT_MOUSE_UP, last_pt, K_CG_MOUSE_BUTTON_LEFT, Some(1));
            return false;
        }
        let t = i as f64 / steps as f64;
        last_pt = CGPoint {
            x: fx + (tx - fx) * t,
            y: fy + (ty - fy) * t,
        };
        post_mouse_event(K_CG_EVENT_LEFT_MOUSE_DRAGGED, last_pt, K_CG_MOUSE_BUTTON_LEFT, None);
        std::thread::sleep(Duration::from_millis(10));
    }

    post_mouse_event(K_CG_EVENT_LEFT_MOUSE_UP, end, K_CG_MOUSE_BUTTON_LEFT, Some(1));
    true
}

pub fn stroke_paths_window_relative_sync(target: &WindowInfo, strokes: &[Vec<[i32; 2]>]) -> bool {
    if strokes.is_empty() || is_input_cancelled() {
        return false;
    }
    let _ = focus_window_sync(target);
    std::thread::sleep(Duration::from_millis(25));
    let Some(rect) = window_rect_for_target(target) else {
        return false;
    };
    let mut any_ok = false;
    for stroke in strokes {
        if stroke.len() < 2 || is_input_cancelled() {
            continue;
        }
        let (sx, sy) = window_relative_to_screen_pt(&rect, stroke[0][0], stroke[0][1]);
        let mut cur = CGPoint { x: sx, y: sy };
        post_mouse_event(K_CG_EVENT_MOUSE_MOVED, cur, K_CG_MOUSE_BUTTON_LEFT, None);
        std::thread::sleep(Duration::from_millis(10));
        post_mouse_event(K_CG_EVENT_LEFT_MOUSE_DOWN, cur, K_CG_MOUSE_BUTTON_LEFT, Some(1));
        std::thread::sleep(Duration::from_millis(12));
        for pt in &stroke[1..] {
            if is_input_cancelled() {
                break;
            }
            let (nx, ny) = window_relative_to_screen_pt(&rect, pt[0], pt[1]);
            let segs = 4usize;
            for k in 1..=segs {
                let frac = k as f64 / segs as f64;
                let step_pt = CGPoint {
                    x: cur.x + (nx - cur.x) * frac,
                    y: cur.y + (ny - cur.y) * frac,
                };
                post_mouse_event(K_CG_EVENT_LEFT_MOUSE_DRAGGED, step_pt, K_CG_MOUSE_BUTTON_LEFT, None);
                std::thread::sleep(Duration::from_millis(6));
            }
            cur = CGPoint { x: nx, y: ny };
        }
        post_mouse_event(K_CG_EVENT_LEFT_MOUSE_UP, cur, K_CG_MOUSE_BUTTON_LEFT, Some(1));
        std::thread::sleep(Duration::from_millis(15));
        any_ok = true;
    }
    any_ok
}

pub fn scroll_window_sync(target: &WindowInfo, delta_lines: i32) -> bool {
    if is_input_cancelled() {
        return false;
    }
    let _ = focus_window_sync(target);
    std::thread::sleep(Duration::from_millis(20));
    let Some(rect) = window_rect_for_target(target) else {
        return false;
    };
    let cx = rect.left as f64 + rect.width() as f64 / 2.0;
    let cy = rect.top as f64 + rect.height() as f64 / 2.0;
    post_mouse_event(
        K_CG_EVENT_MOUSE_MOVED,
        CGPoint { x: cx, y: cy },
        K_CG_MOUSE_BUTTON_LEFT,
        None,
    );
    std::thread::sleep(Duration::from_millis(10));

    let clamped = delta_lines.clamp(-25, 25);
    let step = if clamped >= 0 { 1 } else { -1 };
    let ticks = clamped.unsigned_abs().max(1);
    for _ in 0..ticks {
        if is_input_cancelled() {
            return false;
        }
        if let Some(ev) = unsafe {
            CfRef::from_owned(CGEventCreateScrollWheelEvent2(
                ptr::null(),
                K_CG_SCROLL_EVENT_UNIT_LINE,
                1,
                step,
                0,
                0,
            ))
        } {
            unsafe {
                CGEventPost(K_CG_HID_EVENT_TAP, ev.as_ptr());
            }
        }
        std::thread::sleep(Duration::from_millis(14));
    }
    true
}

/// Normalize chord syntax (`("s", ["cmd"])` or `("cmd+s", [])`) cleanly.
pub fn parse_chord(key: &str, mods: &[String]) -> (String, Vec<String>) {
    let (mut out_key, out_mods) = if !mods.is_empty() || !key.contains('+') || key.trim() == "+" {
        (key.to_string(), mods.to_vec())
    } else if let Some(prefix) = key.trim().strip_suffix("++") {
        let parts: Vec<&str> = prefix
            .split('+')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if !parts.is_empty() && parts.iter().all(|m| is_modifier_token(m)) {
            (
                "+".to_string(),
                parts.iter().map(|s| s.to_ascii_lowercase()).collect(),
            )
        } else {
            (key.to_string(), mods.to_vec())
        }
    } else {
        let parts: Vec<&str> = key
            .split('+')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() >= 2 && parts[..parts.len() - 1].iter().all(|m| is_modifier_token(m)) {
            (
                parts[parts.len() - 1].to_string(),
                parts[..parts.len() - 1]
                    .iter()
                    .map(|s| s.to_ascii_lowercase())
                    .collect(),
            )
        } else {
            (key.to_string(), mods.to_vec())
        }
    };
    let has_non_shift_mod = out_mods.iter().any(|m| {
        matches!(
            m.trim().to_ascii_lowercase().as_str(),
            "ctrl" | "control" | "alt" | "option" | "menu" | "win" | "meta" | "super" | "cmd" | "command"
        )
    });
    if has_non_shift_mod {
        let trimmed = out_key.trim();
        if trimmed.len() == 1 && trimmed.as_bytes()[0].is_ascii_uppercase() {
            out_key = trimmed.to_ascii_lowercase();
        }
    }
    (out_key, out_mods)
}

fn is_modifier_token(m: &str) -> bool {
    matches!(
        m.trim().to_ascii_lowercase().as_str(),
        "ctrl"
            | "control"
            | "alt"
            | "option"
            | "menu"
            | "shift"
            | "win"
            | "meta"
            | "super"
            | "cmd"
            | "command"
    )
}

pub fn modifier_flags(mods: &[String]) -> u64 {
    let mut flags = 0u64;
    for m in mods {
        match m.trim().to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" | "win" => flags |= K_CG_EVENT_FLAG_MASK_COMMAND,
            "ctrl" | "control" => flags |= K_CG_EVENT_FLAG_MASK_CONTROL,
            "alt" | "option" | "menu" => flags |= K_CG_EVENT_FLAG_MASK_ALTERNATE,
            "shift" => flags |= K_CG_EVENT_FLAG_MASK_SHIFT,
            _ => {}
        }
    }
    flags
}

/// Map a key name or ASCII character to `(macOS virtual keycode, needs_shift)`.
pub fn mac_virtual_keycode(raw: &str) -> Option<(u16, bool)> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "a" => (0x00, false),
        "s" => (0x01, false),
        "d" => (0x02, false),
        "f" => (0x03, false),
        "h" => (0x04, false),
        "g" => (0x05, false),
        "z" => (0x06, false),
        "x" => (0x07, false),
        "c" => (0x08, false),
        "v" => (0x09, false),
        "b" => (0x0B, false),
        "q" => (0x0C, false),
        "w" => (0x0D, false),
        "e" => (0x0E, false),
        "r" => (0x0F, false),
        "y" => (0x10, false),
        "t" => (0x11, false),
        "1" => (0x12, false),
        "2" => (0x13, false),
        "3" => (0x14, false),
        "4" => (0x15, false),
        "6" => (0x16, false),
        "5" => (0x17, false),
        "=" | "equal" => (0x18, false),
        "9" => (0x19, false),
        "7" => (0x1A, false),
        "-" | "minus" => (0x1B, false),
        "8" => (0x1C, false),
        "0" => (0x1D, false),
        "]" => (0x1E, false),
        "o" => (0x1F, false),
        "u" => (0x20, false),
        "[" => (0x21, false),
        "i" => (0x22, false),
        "p" => (0x23, false),
        "enter" | "return" => (0x24, false),
        "l" => (0x25, false),
        "j" => (0x26, false),
        "'" => (0x27, false),
        "k" => (0x28, false),
        ";" => (0x29, false),
        "\\" | "backslash" => (0x2A, false),
        "," | "comma" => (0x2B, false),
        "/" | "slash" => (0x2C, false),
        "n" => (0x2D, false),
        "m" => (0x2E, false),
        "." | "period" => (0x2F, false),
        "tab" => (0x30, false),
        "space" | " " => (0x31, false),
        "`" => (0x32, false),
        "backspace" | "bksp" | "back_space" => (0x33, false),
        "esc" | "escape" => (0x35, false),
        "f1" => (0x7A, false),
        "f2" => (0x78, false),
        "f3" => (0x63, false),
        "f4" => (0x76, false),
        "f5" => (0x60, false),
        "f6" => (0x61, false),
        "f7" => (0x62, false),
        "f8" => (0x64, false),
        "f9" => (0x65, false),
        "f10" => (0x6D, false),
        "f11" => (0x67, false),
        "f12" => (0x6F, false),
        "home" => (0x73, false),
        "pageup" | "pgup" | "page_up" | "prior" => (0x74, false),
        "delete" | "del" => (0x75, false),
        "end" => (0x77, false),
        "pagedown" | "pgdn" | "page_down" | "next" => (0x79, false),
        "left" | "arrowleft" => (0x7B, false),
        "right" | "arrowright" => (0x7C, false),
        "down" | "arrowdown" => (0x7D, false),
        "up" | "arrowup" => (0x7E, false),
        "+" | "plus" => (0x18, true),
        "!" => (0x12, true),
        "@" => (0x13, true),
        "#" => (0x14, true),
        "$" => (0x15, true),
        "%" => (0x17, true),
        "^" => (0x16, true),
        "&" => (0x1A, true),
        "*" => (0x1C, true),
        "(" => (0x19, true),
        ")" => (0x1D, true),
        "_" => (0x1B, true),
        "{" => (0x21, true),
        "}" => (0x1E, true),
        "|" => (0x2A, true),
        ":" => (0x29, true),
        "\"" => (0x27, true),
        "<" => (0x2B, true),
        ">" => (0x2F, true),
        "?" => (0x2C, true),
        "~" => (0x32, true),
        _ => return None,
    };
    let upper_letter = trimmed.len() == 1 && trimmed.as_bytes()[0].is_ascii_uppercase();
    Some((mapped.0, mapped.1 || upper_letter))
}

pub fn send_keys_sync(target: &WindowInfo, chords: &[(String, Vec<String>)]) -> bool {
    if chords.is_empty() || is_input_cancelled() {
        return false;
    }
    let _ = focus_window_sync(target);
    std::thread::sleep(Duration::from_millis(25));

    let mut sent_any = false;
    for (raw_key, raw_mods) in chords {
        if is_input_cancelled() {
            return false;
        }
        let (key, mods) = parse_chord(raw_key, raw_mods);
        let mut flags = modifier_flags(&mods);
        if let Some((vk, needs_shift)) = mac_virtual_keycode(&key) {
            if needs_shift && flags == 0 {
                flags |= K_CG_EVENT_FLAG_MASK_SHIFT;
            }
            post_key_event(vk, true, flags, None);
            std::thread::sleep(Duration::from_millis(16));
            post_key_event(vk, false, flags, None);
            sent_any = true;
        } else if !key.is_empty() {
            // Arbitrary Unicode text fallback via CGEventKeyboardSetUnicodeString
            let utf16: Vec<u16> = key.encode_utf16().collect();
            for chunk in utf16.chunks(20) {
                post_key_event(0, true, flags, Some(chunk));
                std::thread::sleep(Duration::from_millis(12));
                post_key_event(0, false, flags, Some(chunk));
            }
            sent_any = true;
        }
        std::thread::sleep(Duration::from_millis(if flags != 0 { 30 } else { 18 }));
    }
    sent_any
}

fn read_clipboard_pbpaste() -> Option<Vec<u8>> {
    let out = Command::new("/usr/bin/pbpaste")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() {
        Some(out.stdout)
    } else {
        None
    }
}

fn write_clipboard_pbcopy(bytes: &[u8]) -> bool {
    let Ok(mut child) = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(bytes).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

pub fn paste_text_sync(target: &WindowInfo, text: &str) -> bool {
    if is_input_cancelled() {
        return false;
    }
    let prev = read_clipboard_pbpaste();
    if !write_clipboard_pbcopy(text.as_bytes()) {
        return false;
    }
    let _ = focus_window_sync(target);
    std::thread::sleep(Duration::from_millis(25));
    // Cmd+V (`v` virtual keycode = 0x09)
    post_key_event(0x09, true, K_CG_EVENT_FLAG_MASK_COMMAND, None);
    std::thread::sleep(Duration::from_millis(18));
    post_key_event(0x09, false, K_CG_EVENT_FLAG_MASK_COMMAND, None);
    std::thread::sleep(Duration::from_millis(85));
    if let Some(old) = prev {
        let _ = write_clipboard_pbcopy(&old);
    }
    true
}

pub fn click_screen_guarded(x: i32, y: i32) -> OverlayClickResult {
    if is_input_cancelled() {
        return OverlayClickResult {
            dispatched: false,
            blocked: Some("cancelled".into()),
            x,
            y,
            changed: false,
            changed_cells: 0,
            max_delta: 0,
            window_gone: false,
        };
    }

    if let Ok(wins) = list_windows_sync(false, false) {
        for w in wins {
            if is_protected_title(&w.title) {
                if let Some(r) = w.bounds.as_deref().and_then(parse_bounds_str) {
                    if r.contains(x, y) {
                        return OverlayClickResult {
                            dispatched: false,
                            blocked: Some(format!("protected_window:{}", w.title)),
                            x,
                            y,
                            changed: false,
                            changed_cells: 0,
                            max_delta: 0,
                            window_gone: false,
                        };
                    }
                }
            }
        }
    }

    let before = sample_region_luma(x, y, 48);
    let pt = CGPoint {
        x: x as f64,
        y: y as f64,
    };
    post_mouse_event(K_CG_EVENT_MOUSE_MOVED, pt, K_CG_MOUSE_BUTTON_LEFT, None);
    std::thread::sleep(Duration::from_millis(12));
    post_mouse_event(K_CG_EVENT_LEFT_MOUSE_DOWN, pt, K_CG_MOUSE_BUTTON_LEFT, Some(1));
    std::thread::sleep(Duration::from_millis(18));
    post_mouse_event(K_CG_EVENT_LEFT_MOUSE_UP, pt, K_CG_MOUSE_BUTTON_LEFT, Some(1));
    std::thread::sleep(Duration::from_millis(90));
    let after = sample_region_luma(x, y, 48);

    let (changed_cells, max_delta) = match (before, after) {
        (Some(a), Some(b)) if a.len() == b.len() => {
            let mut cells = 0usize;
            let mut max_d = 0u8;
            for (p, q) in a.iter().zip(b.iter()) {
                let d = p.abs_diff(*q);
                if d >= 10 {
                    cells += 1;
                }
                if d > max_d {
                    max_d = d;
                }
            }
            (cells, max_d)
        }
        _ => (0, 0),
    };

    OverlayClickResult {
        dispatched: true,
        blocked: None,
        x,
        y,
        changed: changed_cells >= 8 || max_delta >= 25,
        changed_cells,
        max_delta,
        window_gone: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_macos_keycodes_and_chords_cleanly() {
        assert_eq!(mac_virtual_keycode("a"), Some((0x00, false)));
        assert_eq!(mac_virtual_keycode("A"), Some((0x00, true)));
        assert_eq!(mac_virtual_keycode("v"), Some((0x09, false)));
        assert_eq!(mac_virtual_keycode("enter"), Some((0x24, false)));
        assert_eq!(mac_virtual_keycode("esc"), Some((0x35, false)));
        assert_eq!(mac_virtual_keycode("left"), Some((0x7B, false)));
        assert_eq!(mac_virtual_keycode("f12"), Some((0x6F, false)));

        assert_eq!(
            parse_chord("cmd+S", &[]),
            ("s".to_string(), vec!["cmd".to_string()])
        );
        assert_eq!(
            parse_chord("ctrl+shift+p", &[]),
            (
                "p".to_string(),
                vec!["ctrl".to_string(), "shift".to_string()]
            )
        );
        assert_eq!(
            modifier_flags(&["cmd".into(), "shift".into()]),
            K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_SHIFT
        );
    }

    #[test]
    fn maps_window_relative_coords_to_logical_screen_points() {
        let r = Rect {
            left: 100,
            top: 50,
            right: 1100,
            bottom: 850,
        };
        assert_eq!(window_relative_to_screen_pt(&r, 500, 500), (600.0, 450.0));
        assert_eq!(window_relative_to_screen_pt(&r, 0, 1000), (100.0, 850.0));
    }
}
