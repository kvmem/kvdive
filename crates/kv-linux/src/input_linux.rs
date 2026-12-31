#![cfg(target_os = "linux")]

use crate::capture_linux::sample_region_luma;
use crate::safety_linux::{
    is_input_cancelled, mark_button_held, mark_button_released, mark_key_held, mark_key_released,
    record_synthetic_pointer, release_all_inputs_on_conn,
};
use crate::windows_linux::{
    collect_client_windows, focus_window_x11, is_protected_title, parse_window_id,
    window_rect_root, window_title, with_x11,
};
use anyhow::{anyhow, Result};
use kv_core::types::{MouseButton, OverlayClickResult, WindowInfo};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

fn key_name_to_keysym(raw: &str) -> Option<u32> {
    let k = raw.trim().to_lowercase();
    let sym = match k.as_str() {
        "ctrl" | "control" => 0xffe3,
        "alt" | "option" => 0xffe9,
        "shift" => 0xffe1,
        "win" | "super" | "meta" | "cmd" => 0xffeb,
        "enter" | "return" => 0xff0d,
        "tab" => 0xff09,
        "esc" | "escape" => 0xff1b,
        "backspace" | "bksp" | "back_space" => 0xff08,
        "delete" | "del" => 0xffff,
        "space" => 0x0020,
        "up" | "arrowup" => 0xff52,
        "down" | "arrowdown" => 0xff54,
        "left" | "arrowleft" => 0xff51,
        "right" | "arrowright" => 0xff53,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" | "pgup" | "page_up" | "prior" => 0xff55,
        "pagedown" | "pgdn" | "page_down" | "next" => 0xff56,
        "insert" | "ins" => 0xff63,
        "f1" => 0xffbe,
        "f2" => 0xffbf,
        "f3" => 0xffc0,
        "f4" => 0xffc1,
        "f5" => 0xffc2,
        "f6" => 0xffc3,
        "f7" => 0xffc4,
        "f8" => 0xffc5,
        "f9" => 0xffc6,
        "f10" => 0xffc7,
        "f11" => 0xffc8,
        "f12" => 0xffc9,
        "plus" | "+" => 0x002b,
        "minus" | "-" => 0x002d,
        "equal" | "=" => 0x003d,
        "slash" | "/" => 0x002f,
        "backslash" | "\\" => 0x005c,
        "period" | "." => 0x002e,
        "comma" | "," => 0x002c,
        _ => {
            let mut chars = raw.trim().chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            let cp = ch as u32;
            if (0x20..=0x7e).contains(&cp) {
                cp
            } else {
                0x0100_0000 | cp
            }
        }
    };
    Some(sym)
}

fn lookup_keycode(conn: &RustConnection, keysym: u32) -> Option<(u8, bool)> {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc) + 1;
    let reply = conn
        .get_keyboard_mapping(min_kc, count)
        .ok()?
        .reply()
        .ok()?;
    let per = reply.keysyms_per_keycode as usize;
    if per == 0 {
        return None;
    }
    for (idx, chunk) in reply.keysyms.chunks(per).enumerate() {
        let kc = min_kc.wrapping_add(idx as u8);
        if chunk.first().copied() == Some(keysym) {
            return Some((kc, false));
        }
        if chunk.get(1).copied() == Some(keysym) {
            return Some((kc, true));
        }
    }
    None
}

fn xtest_key(conn: &RustConnection, keycode: u8, press: bool) -> Result<()> {
    let ev = if press {
        KEY_PRESS_EVENT
    } else {
        KEY_RELEASE_EVENT
    };
    if press {
        mark_key_held(keycode);
    }
    let res = conn.xtest_fake_input(ev, keycode, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0);
    if !press {
        mark_key_released(keycode);
    }
    res?;
    Ok(())
}

/// Normalize chord syntax so both `("s", ["ctrl"])` and `("ctrl+s", [])` work cleanly,
/// and avoid injecting a spurious Shift when a shortcut uses a capitalized key letter
/// (e.g. `Ctrl+A` / `("A", ["ctrl"])` must send `Ctrl+a`, not `Ctrl+Shift+a`).
fn parse_chord(key: &str, mods: &[String]) -> (String, Vec<String>) {
    let (mut out_key, out_mods) = if !mods.is_empty() || !key.contains('+') || key.trim() == "+" {
        (key.to_string(), mods.to_vec())
    } else if let Some(prefix) = key.trim().strip_suffix("++") {
        let parts: Vec<&str> = prefix
            .split('+')
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .collect();
        if !parts.is_empty()
            && parts.iter().all(|m| {
                matches!(
                    m.to_lowercase().as_str(),
                    "ctrl"
                        | "control"
                        | "alt"
                        | "option"
                        | "menu"
                        | "shift"
                        | "win"
                        | "meta"
                        | "super"
                )
            })
        {
            (
                "+".to_string(),
                parts.iter().map(|s| s.to_lowercase()).collect(),
            )
        } else {
            (key.to_string(), mods.to_vec())
        }
    } else {
        let parts: Vec<&str> = key
            .split('+')
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() >= 2
            && parts[..parts.len() - 1].iter().all(|m| {
                matches!(
                    m.to_lowercase().as_str(),
                    "ctrl"
                        | "control"
                        | "alt"
                        | "option"
                        | "menu"
                        | "shift"
                        | "win"
                        | "meta"
                        | "super"
                )
            })
        {
            let parsed_mods = parts[..parts.len() - 1]
                .iter()
                .map(|s| s.to_lowercase())
                .collect();
            (parts[parts.len() - 1].to_string(), parsed_mods)
        } else {
            (key.to_string(), mods.to_vec())
        }
    };
    let has_non_shift_mod = out_mods.iter().any(|m| {
        matches!(
            m.trim().to_lowercase().as_str(),
            "ctrl" | "control" | "alt" | "option" | "menu" | "win" | "meta" | "super" | "cmd"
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

fn dispatch_keysym(
    conn: &RustConnection,
    shift_kc: Option<u8>,
    sym: u32,
    mods: &[String],
    tap_delay_ms: u64,
) -> bool {
    let Some((main_kc, needs_shift)) = lookup_keycode(conn, sym) else {
        return false;
    };
    let mut mod_kcs = Vec::new();
    for m in mods {
        if let Some(msym) = key_name_to_keysym(m) {
            if let Some((mkc, _)) = lookup_keycode(conn, msym) {
                if !mod_kcs.contains(&mkc) {
                    mod_kcs.push(mkc);
                }
            }
        }
    }
    if needs_shift {
        if let Some(skc) = shift_kc {
            if !mod_kcs.contains(&skc) {
                mod_kcs.push(skc);
            }
        }
    }
    for &mkc in &mod_kcs {
        let _ = xtest_key(conn, mkc, true);
    }
    let _ = conn.flush();
    if !mod_kcs.is_empty() {
        std::thread::sleep(Duration::from_millis(24));
    }
    let _ = xtest_key(conn, main_kc, true);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(18));
    let _ = xtest_key(conn, main_kc, false);
    let _ = conn.flush();
    if !mod_kcs.is_empty() {
        std::thread::sleep(Duration::from_millis(24));
        for &mkc in mod_kcs.iter().rev() {
            let _ = xtest_key(conn, mkc, false);
        }
    }
    let _ = conn.sync();
    let settle_ms = if !mod_kcs.is_empty() {
        tap_delay_ms.max(30)
    } else {
        tap_delay_ms
    };
    std::thread::sleep(Duration::from_millis(settle_ms));
    true
}

pub fn send_keys_sync(target: &WindowInfo, chords: &[(String, Vec<String>)]) -> bool {
    let Some(win) = parse_window_id(&target.id) else {
        return false;
    };
    // Deliver literal text (`\0lit:...`) via X11 CLIPBOARD paste (splitting on Enter/Tab/trailing '=')
    // so active CJK IMEs (ibus-libpinyin, fcitx) never mangle ASCII punctuation like '(' / ')' into
    // full-width glyphs or hijack letters into candidate windows (matching Windows KEYEVENTF_UNICODE).
    let has_literal = chords
        .iter()
        .any(|(k, m)| m.is_empty() && k.starts_with("\0lit:"));
    if has_literal {
        return send_keys_literal_sync(target, chords);
    }
    with_x11(|conn, _sn, root, _sw, _sh, atoms| {
        focus_window_x11(conn, atoms, root, win)?;
        let shift_kc = lookup_keycode(conn, 0xffe1).map(|(kc, _)| kc);
        let mut dispatched = 0usize;

        for (raw_key, raw_mods) in chords {
            if is_input_cancelled() {
                let _ = release_all_inputs_on_conn(conn, root, Instant::now());
                return Ok(false);
            }
            let (key, mods) = parse_chord(raw_key, raw_mods);
            let Some(sym) = key_name_to_keysym(&key) else {
                continue;
            };
            if dispatch_keysym(conn, shift_kc, sym, &mods, 18) {
                dispatched += 1;
            }
        }
        Ok(chords.is_empty() || dispatched > 0)
    })
    .unwrap_or(false)
}

/// Single printable ASCII keystrokes inside `send_keys(text=...)` (e.g. `"2"`, `"5"`, `"r"`, `" "`)
/// must be dispatched as real X11 key events rather than X11 `Ctrl+V` clipboard pastes, so web apps
/// and canvas editors trigger keyboard tool shortcuts instead of pasting a floating text box.
fn single_ascii_key_for_literal(lit: &str) -> Option<String> {
    let bytes = lit.as_bytes();
    if bytes.len() != 1 {
        return None;
    }
    match bytes[0] {
        b' ' => Some("space".to_string()),
        0x21..=0x7e => Some(lit.to_string()),
        _ => None,
    }
}

fn linux_cjk_im_env_active() -> bool {
    for var in ["GTK_IM_MODULE", "QT_IM_MODULE", "XMODIFIERS"] {
        if let Ok(val) = std::env::var(var) {
            let low = val.to_ascii_lowercase();
            if low.contains("ibus")
                || low.contains("fcitx")
                || low.contains("uim")
                || low.contains("scim")
            {
                return true;
            }
        }
    }
    false
}

/// Convert a short pure-ASCII string into direct X11 key chords (avoiding `Ctrl+V` paste
/// interception on canvas/whiteboard editors when no CJK IME env is active).
fn ascii_literal_to_direct_chords(text: &str) -> Option<Vec<(String, Vec<String>)>> {
    if text.is_empty() || text.len() > 48 || !text.is_ascii() {
        return None;
    }
    let mut out = Vec::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b' ' => out.push(("space".to_string(), vec![])),
            0x21..=0x7e => out.push(((b as char).to_string(), vec![])),
            _ => return None,
        }
    }
    Some(out)
}

fn send_keys_literal_sync(target: &WindowInfo, chords: &[(String, Vec<String>)]) -> bool {
    let mut dispatched = 0usize;
    let cjk_im = linux_cjk_im_env_active();
    for (idx, (raw_key, raw_mods)) in chords.iter().enumerate() {
        if raw_mods.is_empty() {
            if let Some(lit) = raw_key.strip_prefix("\0lit:") {
                if let Some(single_key) = single_ascii_key_for_literal(lit) {
                    if send_keys_sync(target, &[(single_key, vec![])]) {
                        dispatched += 1;
                    }
                    continue;
                }
                let mut text_buf = String::new();
                let flush_text = |buf: &mut String, count: &mut usize| {
                    if !buf.is_empty() {
                        if !cjk_im {
                            if let Some(direct) = ascii_literal_to_direct_chords(buf) {
                                if send_keys_sync(target, &direct) {
                                    *count += direct.len();
                                    buf.clear();
                                    return;
                                }
                            }
                        }
                        if paste_text_sync(target, buf) {
                            *count += buf.chars().count();
                        }
                        buf.clear();
                    }
                };
                let chars: Vec<char> = lit.chars().collect();
                for (i, &ch) in chars.iter().enumerate() {
                    if ch == '\n' || ch == '\r' {
                        flush_text(&mut text_buf, &mut dispatched);
                        if send_keys_sync(target, &[("enter".into(), vec![])]) {
                            dispatched += 1;
                        }
                    } else if ch == '\t' {
                        flush_text(&mut text_buf, &mut dispatched);
                        if send_keys_sync(target, &[("tab".into(), vec![])]) {
                            dispatched += 1;
                        }
                    } else if ch == '=' && i + 1 == chars.len() {
                        // Trailing '=' (e.g. calculator evaluate) is sent as an explicit key press
                        // after pasting the expression so apps evaluate immediately.
                        flush_text(&mut text_buf, &mut dispatched);
                        if send_keys_sync(target, &[("=".into(), vec![])]) {
                            dispatched += 1;
                        }
                    } else {
                        text_buf.push(ch);
                    }
                }
                flush_text(&mut text_buf, &mut dispatched);
                continue;
            }
        }
        if send_keys_sync(target, &[(raw_key.clone(), raw_mods.clone())]) {
            dispatched += 1;
            // When a leading Enter/F2 opens an inline editor (e.g. whiteboard shape label or
            // spreadsheet/slide text box) right before literal text, let the editor mount cleanly.
            let next_is_lit = chords
                .get(idx + 1)
                .map(|(k, m)| m.is_empty() && k.starts_with("\0lit:"))
                .unwrap_or(false);
            if next_is_lit
                && raw_mods.is_empty()
                && matches!(
                    raw_key.trim().to_ascii_lowercase().as_str(),
                    "enter" | "return" | "f2"
                )
            {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
    }
    chords.is_empty() || dispatched > 0
}

/// Pure-Rust X11 CLIPBOARD selection owner serving arbitrary UTF-8 (including CJK)
/// without needing `xclip` or `xsel` installed. Signals `served_rx` as soon as the
/// target app actually reads the clipboard payload so `paste_text_sync` avoids fixed sleeps.
fn spawn_x11_clipboard_owner(
    text: String,
    claim_primary: bool,
) -> Result<(std::thread::JoinHandle<()>, mpsc::Receiver<()>)> {
    let (tx, rx) = mpsc::channel::<Result<()>>();
    let (served_tx, served_rx) = mpsc::channel::<()>();
    let handle = std::thread::Builder::new()
        .name("kv-x11-clipboard".into())
        .spawn(move || {
            struct ClipboardX11 {
                conn: RustConnection,
                win: Window,
                targets: Atom,
                utf8: Atom,
                text_plain_utf8: Atom,
                text_plain: Atom,
            }
            let setup = (|| -> Result<ClipboardX11> {
                let (conn, screen_num) = RustConnection::connect(None)?;
                let screen = &conn.setup().roots[screen_num];
                let root = screen.root;
                let win = conn.generate_id()?;
                conn.create_window(
                    x11rb::COPY_FROM_PARENT as u8,
                    win,
                    root,
                    -10,
                    -10,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new(),
                )?;
                let atom =
                    |n: &[u8]| -> Result<Atom> { Ok(conn.intern_atom(false, n)?.reply()?.atom) };
                let clipboard = atom(b"CLIPBOARD")?;
                let targets = atom(b"TARGETS")?;
                let utf8 = atom(b"UTF8_STRING")?;
                let text_plain_utf8 = atom(b"text/plain;charset=utf-8")?;
                let text_plain = atom(b"text/plain")?;
                conn.set_selection_owner(win, clipboard, x11rb::CURRENT_TIME)?;
                // Only claim PRIMARY for PTY terminals that may fall back to Shift+Insert;
                // claiming PRIMARY on regular GTK/office/browser windows sends SelectionClear
                // and immediately wipes any active Ctrl+A / double-click text selection.
                if claim_primary {
                    let primary: Atom = AtomEnum::PRIMARY.into();
                    conn.set_selection_owner(win, primary, x11rb::CURRENT_TIME)?;
                }
                conn.sync()?;
                Ok(ClipboardX11 {
                    conn,
                    win,
                    targets,
                    utf8,
                    text_plain_utf8,
                    text_plain,
                })
            })();

            let ClipboardX11 {
                conn,
                win,
                targets,
                utf8,
                text_plain_utf8,
                text_plain,
            } = match setup {
                Ok(v) => {
                    let _ = tx.send(Ok(()));
                    v
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };

            let bytes = text.into_bytes();
            let mut signalled = false;
            let deadline = Instant::now() + Duration::from_millis(3000);
            while Instant::now() < deadline {
                match conn.poll_for_event() {
                    Ok(Some(Event::SelectionRequest(req))) => {
                        let prop = if req.property == x11rb::NONE {
                            req.target
                        } else {
                            req.property
                        };
                        let mut delivered_text = false;
                        let ok = if req.target == targets {
                            let supported: [u32; 5] = [
                                targets,
                                utf8,
                                text_plain_utf8,
                                text_plain,
                                AtomEnum::STRING.into(),
                            ];
                            conn.change_property32(
                                PropMode::REPLACE,
                                req.requestor,
                                prop,
                                AtomEnum::ATOM,
                                &supported,
                            )
                            .is_ok()
                        } else if req.target == utf8
                            || req.target == text_plain_utf8
                            || req.target == text_plain
                            || req.target == Atom::from(AtomEnum::STRING)
                        {
                            delivered_text = conn
                                .change_property8(
                                    PropMode::REPLACE,
                                    req.requestor,
                                    prop,
                                    req.target,
                                    &bytes,
                                )
                                .is_ok();
                            delivered_text
                        } else {
                            false
                        };
                        let notify = SelectionNotifyEvent {
                            response_type: SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: req.time,
                            requestor: req.requestor,
                            selection: req.selection,
                            target: req.target,
                            property: if ok { prop } else { x11rb::NONE },
                        };
                        let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
                        let _ = conn.flush();
                        if delivered_text && !signalled {
                            signalled = true;
                            let _ = served_tx.send(());
                        }
                    }
                    Ok(Some(Event::SelectionClear(_))) => break,
                    Ok(Some(_)) => {}
                    Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
        })?;
    rx.recv_timeout(Duration::from_secs(2))
        .map_err(|e| anyhow!("Clipboard owner init timeout: {}", e))??;
    Ok((handle, served_rx))
}

/// Detect POSIX terminal emulator windows by checking whether their process holds a
/// pseudo-terminal master descriptor (`/dev/ptmx` or `/dev/pty*`) in `/proc/<pid>/fd`.
/// Terminal emulators treat `Ctrl+V` as tty `LNEXT` (swallowing the next key as `^M`)
/// and expect `Ctrl+Shift+V` or `Shift+Insert` to paste from the X11 clipboard.
fn is_pty_terminal_window(target: &WindowInfo) -> bool {
    if target.pid != 0 {
        if let Ok(rd) = std::fs::read_dir(format!("/proc/{}/fd", target.pid)) {
            for entry in rd.flatten().take(256) {
                if let Ok(link) = std::fs::read_link(entry.path()) {
                    let s = link.to_string_lossy();
                    if s == "/dev/ptmx" || s.starts_with("/dev/pty") {
                        return true;
                    }
                }
            }
            return false;
        }
    }
    let low_name = target.name.to_lowercase();
    let low_exe = target.exe.to_lowercase();
    low_name.contains("terminal") || low_exe.contains("terminal")
}

pub fn paste_text_sync(target: &WindowInfo, text: &str) -> bool {
    let is_pty = is_pty_terminal_window(target);
    let Ok((_clip_guard, served_rx)) = spawn_x11_clipboard_owner(text.to_string(), is_pty) else {
        return false;
    };
    if is_pty {
        let ok = send_keys_sync(target, &[("v".into(), vec!["ctrl".into(), "shift".into()])]);
        if ok && served_rx.recv_timeout(Duration::from_millis(260)).is_ok() {
            std::thread::sleep(Duration::from_millis(60));
            return true;
        }
        // Fallback for terminal emulators bound to PRIMARY paste via Shift+Insert (e.g. xterm).
        let ok_ins = send_keys_sync(target, &[("insert".into(), vec!["shift".into()])]);
        if ok_ins && served_rx.recv_timeout(Duration::from_millis(260)).is_ok() {
            std::thread::sleep(Duration::from_millis(60));
            return true;
        }
        return ok || ok_ins;
    }
    let ok = send_keys_sync(target, &[("v".into(), vec!["ctrl".into()])]);
    if ok && served_rx.recv_timeout(Duration::from_millis(450)).is_ok() {
        // Target app read the selection; give heavy apps (e.g. LibreOffice) a brief commit settle.
        std::thread::sleep(Duration::from_millis(60));
    }
    ok
}

pub fn click_abs_x11(conn: &RustConnection, root: Window, x: i32, y: i32) -> Result<()> {
    click_abs_x11_button(conn, root, x, y, MouseButton::Left)
}

pub fn click_abs_x11_button(
    conn: &RustConnection,
    root: Window,
    x: i32,
    y: i32,
    button: MouseButton,
) -> Result<()> {
    if is_input_cancelled() {
        let _ = release_all_inputs_on_conn(conn, root, Instant::now());
        return Err(anyhow!("input cancelled"));
    }
    let _hud_guard = crate::hud_linux::with_hud_click_passthrough_for_point_on_conn(conn, x, y);
    record_synthetic_pointer(x, y, 450);
    crate::hud_linux::suppress_takeover_for(450);
    // Clear any stale held Button1 state so X11 does not swallow the new ButtonPress
    // under an implicit grab or trigger false manual-takeover detection.
    if let Ok(c) = conn.query_pointer(root) {
        if let Ok(rep) = c.reply() {
            if rep.mask.contains(KeyButMask::BUTTON1) {
                let _ = conn.xtest_fake_input(
                    BUTTON_RELEASE_EVENT,
                    1,
                    x11rb::CURRENT_TIME,
                    x11rb::NONE,
                    0,
                    0,
                    0,
                );
                let _ = conn.sync();
                std::thread::sleep(Duration::from_millis(12));
            }
        }
    }
    conn.xtest_fake_input(
        MOTION_NOTIFY_EVENT,
        0,
        x11rb::CURRENT_TIME,
        root,
        x as i16,
        y as i16,
        0,
    )?
    .check()?;
    std::thread::sleep(Duration::from_millis(10));
    let press_release = |btn: u8| -> Result<()> {
        mark_button_held(btn);
        conn.xtest_fake_input(
            BUTTON_PRESS_EVENT,
            btn,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        )?
        .check()?;
        std::thread::sleep(Duration::from_millis(14));
        let rel = conn.xtest_fake_input(
            BUTTON_RELEASE_EVENT,
            btn,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        );
        mark_button_released(btn);
        rel?.check()?;
        Ok(())
    };
    match button {
        MouseButton::Left => press_release(1)?,
        MouseButton::Right => press_release(3)?,
        MouseButton::Double => {
            press_release(1)?;
            std::thread::sleep(Duration::from_millis(55));
            press_release(1)?;
        }
        MouseButton::Hover => {
            // Nudge pointer slightly into target so GTK/Qt/Web cascading submenus
            // always receive a fresh MotionNotify/EnterNotify event without clicking.
            let _ = conn.xtest_fake_input(
                MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                root,
                (x - 4).max(0) as i16,
                y as i16,
                0,
            );
            let _ = conn.sync();
            std::thread::sleep(Duration::from_millis(25));
            let _ = conn.xtest_fake_input(
                MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                root,
                x as i16,
                y as i16,
                0,
            );
        }
    }
    conn.sync()?;
    Ok(())
}

pub fn scroll_window_sync(target: &WindowInfo, delta_lines: i32) -> bool {
    let Some(win) = parse_window_id(&target.id) else {
        return false;
    };
    with_x11(|conn, _sn, root, _sw, _sh, atoms| {
        let _ = focus_window_x11(conn, atoms, root, win);
        let Some(r) = window_rect_root(conn, root, win) else {
            return Ok(false);
        };
        let cx = r.left + r.width() / 2;
        let cy = r.top + r.height() / 2;
        let _hud_guard =
            crate::hud_linux::with_hud_click_passthrough_for_point_on_conn(conn, cx, cy);
        let _ = conn.xtest_fake_input(
            MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            root,
            cx as i16,
            cy as i16,
            0,
        );
        let btn: u8 = if delta_lines > 0 { 4 } else { 5 };
        let ticks = delta_lines.unsigned_abs().clamp(1, 20);
        crate::hud_linux::suppress_takeover_for((ticks as u64 * 20) + 220);
        for _ in 0..ticks {
            let _ = conn.xtest_fake_input(
                BUTTON_PRESS_EVENT,
                btn,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            );
            let _ = conn.xtest_fake_input(
                BUTTON_RELEASE_EVENT,
                btn,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            );
            let _ = conn.sync();
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(true)
    })
    .unwrap_or(false)
}

pub fn click_window_relative_sync(
    target: &WindowInfo,
    x_thousandths: i32,
    y_thousandths: i32,
) -> bool {
    click_window_relative_button_sync(target, x_thousandths, y_thousandths, MouseButton::Left)
}

pub fn click_window_relative_button_sync(
    target: &WindowInfo,
    x_thousandths: i32,
    y_thousandths: i32,
    button: MouseButton,
) -> bool {
    let Some(win) = parse_window_id(&target.id) else {
        return false;
    };
    with_x11(|conn, _sn, root, sw, sh, atoms| {
        if button != MouseButton::Hover {
            let _ = focus_window_x11(conn, atoms, root, win);
        }
        let Some(r) = window_rect_root(conn, root, win) else {
            return Ok(false);
        };
        let l = r.left.max(0);
        let t = r.top.max(0);
        let rr = r.right.min(sw);
        let bb = r.bottom.min(sh);
        let (bx, by, bw, bh) = if rr > l && bb > t {
            (l, t, rr - l, bb - t)
        } else {
            (r.left, r.top, r.width(), r.height())
        };
        let x = bx + (bw * x_thousandths.clamp(0, 1000)) / 1000;
        let y = by + (bh * y_thousandths.clamp(0, 1000)) / 1000;
        Ok(click_abs_x11_button(conn, root, x, y, button).is_ok())
    })
    .unwrap_or(false)
}

fn adaptive_drag_steps(sx: i32, sy: i32, ex: i32, ey: i32) -> usize {
    let dist_px = ((ex - sx) as f64).hypot((ey - sy) as f64);
    (dist_px / 32.0).round().clamp(10.0, 24.0) as usize
}

pub fn drag_window_relative_sync(
    target: &WindowInfo,
    from_x_thousandths: i32,
    from_y_thousandths: i32,
    to_x_thousandths: i32,
    to_y_thousandths: i32,
) -> bool {
    let Some(win) = parse_window_id(&target.id) else {
        return false;
    };
    with_x11(|conn, _sn, root, sw, sh, atoms| {
        let _ = focus_window_x11(conn, atoms, root, win);
        let Some(r) = window_rect_root(conn, root, win) else {
            return Ok(false);
        };
        let l = r.left.max(0);
        let t = r.top.max(0);
        let rr = r.right.min(sw);
        let bb = r.bottom.min(sh);
        let (bx, by, bw, bh) = if rr > l && bb > t {
            (l, t, rr - l, bb - t)
        } else {
            (r.left, r.top, r.width(), r.height())
        };
        let sx = bx + (bw * from_x_thousandths.clamp(0, 1000)) / 1000;
        let sy = by + (bh * from_y_thousandths.clamp(0, 1000)) / 1000;
        let ex = bx + (bw * to_x_thousandths.clamp(0, 1000)) / 1000;
        let ey = by + (bh * to_y_thousandths.clamp(0, 1000)) / 1000;
        if is_input_cancelled() {
            let _ = release_all_inputs_on_conn(conn, root, Instant::now());
            return Ok(false);
        }
        let _hud_guard =
            crate::hud_linux::with_hud_click_passthrough_for_rect_on_conn(conn, sx, sy, ex, ey);
        record_synthetic_pointer(sx, sy, 950);
        crate::hud_linux::suppress_takeover_for(950);
        if let Ok(c) = conn.query_pointer(root) {
            if let Ok(rep) = c.reply() {
                if rep.mask.contains(KeyButMask::BUTTON1) {
                    let _ = conn.xtest_fake_input(
                        BUTTON_RELEASE_EVENT,
                        1,
                        x11rb::CURRENT_TIME,
                        x11rb::NONE,
                        0,
                        0,
                        0,
                    );
                    mark_button_released(1);
                    let _ = conn.sync();
                    std::thread::sleep(Duration::from_millis(12));
                }
            }
        }
        conn.xtest_fake_input(
            MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            root,
            sx as i16,
            sy as i16,
            0,
        )?
        .check()?;
        std::thread::sleep(Duration::from_millis(12));
        mark_button_held(1);
        conn.xtest_fake_input(
            BUTTON_PRESS_EVENT,
            1,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        )?
        .check()?;
        std::thread::sleep(Duration::from_millis(25));
        let steps = adaptive_drag_steps(sx, sy, ex, ey) as i32;
        for i in 1..=steps {
            if is_input_cancelled() {
                let _ = release_all_inputs_on_conn(conn, root, Instant::now());
                return Ok(false);
            }
            let ix = sx + ((ex - sx) * i) / steps;
            let iy = sy + ((ey - sy) * i) / steps;
            record_synthetic_pointer(ix, iy, 350);
            let _ = conn.xtest_fake_input(
                MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                root,
                ix as i16,
                iy as i16,
                0,
            );
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(8));
        }
        let _ = conn.sync();
        std::thread::sleep(Duration::from_millis(25));
        record_synthetic_pointer(ex, ey, 350);
        let rel = conn.xtest_fake_input(
            BUTTON_RELEASE_EVENT,
            1,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        );
        mark_button_released(1);
        rel?.check()?;
        conn.sync()?;
        Ok(true)
    })
    .unwrap_or(false)
}

pub fn stroke_paths_window_relative_sync(
    target: &WindowInfo,
    strokes: &[Vec<[i32; 2]>],
) -> bool {
    if strokes.is_empty() {
        return false;
    }
    let Some(win) = parse_window_id(&target.id) else {
        return false;
    };
    with_x11(|conn, _sn, root, sw, sh, atoms| {
        let _ = focus_window_x11(conn, atoms, root, win);
        let Some(r) = window_rect_root(conn, root, win) else {
            return Ok(false);
        };
        let l = r.left.max(0);
        let t = r.top.max(0);
        let rr = r.right.min(sw);
        let bb = r.bottom.min(sh);
        let (bx, by, bw, bh) = if rr > l && bb > t {
            (l, t, rr - l, bb - t)
        } else {
            (r.left, r.top, r.width(), r.height())
        };

        let mut pixel_strokes: Vec<Vec<(i32, i32)>> = Vec::with_capacity(strokes.len());
        let mut all_points: Vec<(i32, i32)> = Vec::new();
        for stroke in strokes {
            if stroke.len() < 2 {
                continue;
            }
            let pts: Vec<(i32, i32)> = stroke
                .iter()
                .map(|p| {
                    (
                        bx + (bw * p[0].clamp(0, 1000)) / 1000,
                        by + (bh * p[1].clamp(0, 1000)) / 1000,
                    )
                })
                .collect();
            all_points.extend_from_slice(&pts);
            pixel_strokes.push(pts);
        }
        if pixel_strokes.is_empty() {
            return Ok(false);
        }
        let _hud_guard =
            kv_core::types::points_bounding_box(&all_points).map(|[x1, y1, x2, y2]| {
                crate::hud_linux::with_hud_click_passthrough_for_rect_on_conn(
                    conn, x1, y1, x2, y2,
                )
            });

        if let Ok(c) = conn.query_pointer(root) {
            if let Ok(rep) = c.reply() {
                if rep.mask.contains(KeyButMask::BUTTON1) {
                    let _ = conn.xtest_fake_input(
                        BUTTON_RELEASE_EVENT,
                        1,
                        x11rb::CURRENT_TIME,
                        x11rb::NONE,
                        0,
                        0,
                        0,
                    );
                    mark_button_released(1);
                    let _ = conn.sync();
                    std::thread::sleep(Duration::from_millis(12));
                }
            }
        }

        for (s_idx, pts) in pixel_strokes.iter().enumerate() {
            if is_input_cancelled() {
                let _ = release_all_inputs_on_conn(conn, root, Instant::now());
                return Ok(false);
            }
            let (sx, sy) = pts[0];
            record_synthetic_pointer(sx, sy, 950);
            crate::hud_linux::suppress_takeover_for(950);
            conn.xtest_fake_input(
                MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                root,
                sx as i16,
                sy as i16,
                0,
            )?
            .check()?;
            std::thread::sleep(Duration::from_millis(20));
            mark_button_held(1);
            conn.xtest_fake_input(
                BUTTON_PRESS_EVENT,
                1,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            )?
            .check()?;
            std::thread::sleep(Duration::from_millis(22));

            let mut last = (sx, sy);
            let mut since_sleep_px = 0.0f64;
            for idx in 1..pts.len() {
                if is_input_cancelled() {
                    let _ = release_all_inputs_on_conn(conn, root, Instant::now());
                    return Ok(false);
                }
                let (nx, ny) = pts[idx];
                let dx = nx - last.0;
                let dy = ny - last.1;
                let dist_px = ((dx * dx + dy * dy) as f64).sqrt();
                if dist_px < 0.5 && idx + 1 < pts.len() {
                    continue;
                }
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
                        if is_input_cancelled() {
                            let _ = release_all_inputs_on_conn(conn, root, Instant::now());
                            return Ok(false);
                        }
                        let ix = last.0 + (dx * k) / substeps;
                        let iy = last.1 + (dy * k) / substeps;
                        record_synthetic_pointer(ix, iy, 350);
                        crate::hud_linux::suppress_takeover_for(350);
                        let _ = conn.xtest_fake_input(
                            MOTION_NOTIFY_EVENT,
                            0,
                            x11rb::CURRENT_TIME,
                            root,
                            ix as i16,
                            iy as i16,
                            0,
                        );
                        let _ = conn.flush();
                        std::thread::sleep(Duration::from_millis(4));
                    }
                    since_sleep_px = 0.0;
                } else {
                    record_synthetic_pointer(nx, ny, 350);
                    crate::hud_linux::suppress_takeover_for(350);
                    let _ = conn.xtest_fake_input(
                        MOTION_NOTIFY_EVENT,
                        0,
                        x11rb::CURRENT_TIME,
                        root,
                        nx as i16,
                        ny as i16,
                        0,
                    );
                    let _ = conn.flush();
                    since_sleep_px += dist_px;
                    if since_sleep_px >= 12.0 || is_corner {
                        std::thread::sleep(Duration::from_millis(4));
                        since_sleep_px = 0.0;
                    }
                }
                last = (nx, ny);
            }

            std::thread::sleep(Duration::from_millis(22));
            record_synthetic_pointer(last.0, last.1, 350);
            let rel = conn.xtest_fake_input(
                BUTTON_RELEASE_EVENT,
                1,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                0,
                0,
                0,
            );
            mark_button_released(1);
            rel?.check()?;
            conn.sync()?;
            if s_idx + 1 < pixel_strokes.len() {
                std::thread::sleep(Duration::from_millis(24));
            }
        }
        Ok(true)
    })
    .unwrap_or(false)
}

pub fn click_screen_guarded(x: i32, y: i32) -> OverlayClickResult {
    with_x11(|conn, screen_num, root, sw, sh, atoms| {
        if x < 0 || y < 0 || x >= sw || y >= sh {
            return Ok(OverlayClickResult {
                dispatched: false,
                blocked: Some("out-of-bounds".into()),
                x,
                y,
                changed: false,
                changed_cells: 0,
                max_delta: 0,
                window_gone: false,
            });
        }

        let before_clients = collect_client_windows(conn, atoms, root);
        let mut hit_win: Option<Window> = None;
        for &w in &before_clients {
            let Some(r) = window_rect_root(conn, root, w) else {
                continue;
            };
            if !r.contains(x, y) {
                continue;
            }
            let title = window_title(conn, atoms, w);
            if is_protected_title(&title) {
                return Ok(OverlayClickResult {
                    dispatched: false,
                    blocked: Some("protected-window".into()),
                    x,
                    y,
                    changed: false,
                    changed_cells: 0,
                    max_delta: 0,
                    window_gone: false,
                });
            }
            hit_win = Some(w);
            break;
        }

        let box_sz = 240;
        let bx = (x - box_sz / 2).clamp(0, (sw - 64).max(0));
        let by = (y - box_sz / 2).clamp(0, (sh - 64).max(0));
        let bw = box_sz.min(sw - bx);
        let bh = box_sz.min(sh - by);
        let before = sample_region_luma(conn, screen_num, root, bx, by, bw, bh, 24, 24);

        if click_abs_x11(conn, root, x, y).is_err() {
            return Ok(OverlayClickResult {
                dispatched: false,
                blocked: Some("xtest-click-failed".into()),
                x,
                y,
                changed: false,
                changed_cells: 0,
                max_delta: 0,
                window_gone: false,
            });
        }

        // Adaptive early-exit verification: return as soon as the popup disappears or repaints.
        let mut changed_cells = 0usize;
        let mut max_delta = 0u8;
        let mut window_gone = false;
        let mut changed = false;
        for delay_ms in [70u64, 70, 80] {
            std::thread::sleep(Duration::from_millis(delay_ms));
            changed_cells = 0;
            max_delta = 0;
            let after = sample_region_luma(conn, screen_num, root, bx, by, bw, bh, 24, 24);
            if let (Some(b), Some(a)) = (before.as_ref(), after.as_ref()) {
                for (p1, p2) in b.iter().zip(a.iter()) {
                    let d = p1.abs_diff(*p2);
                    if d > max_delta {
                        max_delta = d;
                    }
                    if d >= 14 {
                        changed_cells += 1;
                    }
                }
            }
            let after_clients = collect_client_windows(conn, atoms, root);
            window_gone = hit_win
                .map(|hw| !after_clients.contains(&hw))
                .unwrap_or(false);
            changed = window_gone || changed_cells >= 6 || max_delta >= 28;
            if changed {
                break;
            }
        }

        Ok(OverlayClickResult {
            dispatched: true,
            blocked: None,
            x,
            y,
            changed,
            changed_cells,
            max_delta,
            window_gone,
        })
    })
    .unwrap_or(OverlayClickResult {
        dispatched: false,
        blocked: Some("x11-connect-failed".into()),
        x,
        y,
        changed: false,
        changed_cells: 0,
        max_delta: 0,
        window_gone: false,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn single_ascii_key_for_literal_routes_single_printable_keys_and_preserves_paste() {
        assert_eq!(super::single_ascii_key_for_literal("2").as_deref(), Some("2"));
        assert_eq!(super::single_ascii_key_for_literal("r").as_deref(), Some("r"));
        assert_eq!(super::single_ascii_key_for_literal("A").as_deref(), Some("A"));
        assert_eq!(super::single_ascii_key_for_literal(" ").as_deref(), Some("space"));
        assert_eq!(super::single_ascii_key_for_literal("/").as_deref(), Some("/"));
        assert_eq!(super::single_ascii_key_for_literal(""), None);
        assert_eq!(super::single_ascii_key_for_literal("\n"), None);
        assert_eq!(super::single_ascii_key_for_literal("\t"), None);
        assert_eq!(super::single_ascii_key_for_literal("2\n"), None);
        assert_eq!(super::single_ascii_key_for_literal("Ship"), None);
        assert_eq!(super::single_ascii_key_for_literal("=SUM(B2:B5)"), None);
        assert_eq!(super::single_ascii_key_for_literal("中"), None);
    }

    #[test]
    fn ascii_literal_to_direct_chords_converts_short_ascii_and_rejects_cjk() {
        let user = super::ascii_literal_to_direct_chords("User").unwrap();
        assert_eq!(user.len(), 4);
        assert_eq!(user[0].0, "U");
        let spaced = super::ascii_literal_to_direct_chords("a b").unwrap();
        assert_eq!(spaced[1].0, "space");
        assert!(super::ascii_literal_to_direct_chords("中文").is_none());
        assert!(super::ascii_literal_to_direct_chords("").is_none());
    }

    use super::*;

    #[test]
    fn parse_chord_lowercases_uppercase_shortcut_keys_to_avoid_spurious_shift() {
        assert_eq!(
            parse_chord("Ctrl+A", &[]),
            ("a".to_string(), vec!["ctrl".to_string()])
        );
        assert_eq!(
            parse_chord("A", &["ctrl".to_string()]),
            ("a".to_string(), vec!["ctrl".to_string()])
        );
        assert_eq!(
            parse_chord("Ctrl+Shift+T", &[]),
            (
                "t".to_string(),
                vec!["ctrl".to_string(), "shift".to_string()]
            )
        );
        assert_eq!(
            parse_chord("Ctrl++", &[]),
            ("+".to_string(), vec!["ctrl".to_string()])
        );
        // Bare uppercase letter without Ctrl/Alt/Win stays uppercase so Shift types 'A'.
        assert_eq!(parse_chord("A", &[]), ("A".to_string(), vec![]));
    }

    #[test]
    fn adaptive_drag_steps_scales_smoothly_and_clamps() {
        assert_eq!(adaptive_drag_steps(100, 100, 150, 100), 10);
        assert_eq!(adaptive_drag_steps(100, 200, 580, 200), 15);
        assert_eq!(adaptive_drag_steps(100, 200, 1000, 200), 24);
        // Diagonal 3-4-5 triangle: dist = 500px -> 500 / 32 = 15.625 -> 16
        assert_eq!(adaptive_drag_steps(0, 0, 300, 400), 16);
    }
}
