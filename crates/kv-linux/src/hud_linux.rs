pub use kv_core::hud_hub::{HudHub, HudSignal};
use kv_core::types::{
    ActivityEvent, ConfirmDecision, ConfirmRequest, HaloTarget, HudEvent, HudKvMetrics,
    WorkerHudStatus,
};
#[cfg(target_os = "linux")]
use kv_core::types::{
    ActivityKind, HaloStyle, HUD_CLICK_PASSTHROUGH_MARGIN_PX, point_overlaps_hud_rect,
    rect_overlaps_hud_rect,
};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicI32};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;

static SUPPRESS_TAKEOVER_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static HUD_SCREEN_RECT_ATOMIC: [AtomicI32; 4] = [
    AtomicI32::new(0),
    AtomicI32::new(0),
    AtomicI32::new(0),
    AtomicI32::new(0),
];
#[cfg(target_os = "linux")]
static HUD_X11_WINDOW_ATOMIC: AtomicU32 = AtomicU32::new(0);
#[cfg(target_os = "linux")]
static HUD_CONFIRM_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "linux")]
static TEMP_CLICK_PASSTHROUGH_DEPTH: AtomicU32 = AtomicU32::new(0);

#[cfg(target_os = "linux")]
pub(crate) fn update_hud_screen_rect(rect: [i32; 4]) {
    HUD_SCREEN_RECT_ATOMIC[0].store(rect[0], Ordering::Relaxed);
    HUD_SCREEN_RECT_ATOMIC[1].store(rect[1], Ordering::Relaxed);
    HUD_SCREEN_RECT_ATOMIC[2].store(rect[2], Ordering::Relaxed);
    HUD_SCREEN_RECT_ATOMIC[3].store(rect[3], Ordering::Release);
}

#[cfg(target_os = "linux")]
pub(crate) fn current_hud_screen_rect() -> Option<[i32; 4]> {
    let b = HUD_SCREEN_RECT_ATOMIC[3].load(Ordering::Acquire);
    let l = HUD_SCREEN_RECT_ATOMIC[0].load(Ordering::Relaxed);
    let t = HUD_SCREEN_RECT_ATOMIC[1].load(Ordering::Relaxed);
    let r = HUD_SCREEN_RECT_ATOMIC[2].load(Ordering::Relaxed);
    if r > l && b > t {
        Some([l, t, r, b])
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn set_hud_x11_window(win: u32) {
    HUD_X11_WINDOW_ATOMIC.store(win, Ordering::Release);
}

#[cfg(target_os = "linux")]
pub(crate) fn set_hud_confirm_active(active: bool) {
    HUD_CONFIRM_ACTIVE.store(active, Ordering::SeqCst);
}

/// Pure ref-counted RAII click-passthrough state machine shared by X11 click/drag guards
/// and unit tests. Enters once on `0 -> 1` and restores once on `1 -> 0` only when the
/// pointer target overlaps the active HUD rectangle and no Confirm overlay is active.
pub struct HudClickPassthroughGuard<F: FnOnce()> {
    engaged: bool,
    depth: &'static AtomicU32,
    on_restore: Option<F>,
}

impl<F: FnOnce()> HudClickPassthroughGuard<F> {
    pub fn is_engaged(&self) -> bool {
        self.engaged
    }
}

impl<F: FnOnce()> Drop for HudClickPassthroughGuard<F> {
    fn drop(&mut self) {
        if !self.engaged {
            return;
        }
        if self.depth.fetch_sub(1, Ordering::SeqCst) == 1 {
            if let Some(restore) = self.on_restore.take() {
                restore();
            }
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn begin_click_passthrough_with<E, R>(
    overlaps_hud: bool,
    has_hud_window: bool,
    confirm_active: bool,
    depth: &'static AtomicU32,
    on_enter: E,
    on_restore: R,
) -> HudClickPassthroughGuard<R>
where
    E: FnOnce(),
    R: FnOnce(),
{
    if !overlaps_hud || !has_hud_window || confirm_active {
        return HudClickPassthroughGuard {
            engaged: false,
            depth,
            on_restore: None,
        };
    }
    if depth.fetch_add(1, Ordering::SeqCst) == 0 {
        on_enter();
    }
    HudClickPassthroughGuard {
        engaged: true,
        depth,
        on_restore: Some(on_restore),
    }
}

#[cfg(target_os = "linux")]
pub fn with_hud_click_passthrough_for_point_on_conn<'a>(
    conn: &'a x11rb::rust_connection::RustConnection,
    x: i32,
    y: i32,
) -> HudClickPassthroughGuard<Box<dyn FnOnce() + 'a>> {
    let overlaps = current_hud_screen_rect()
        .is_some_and(|hr| point_overlaps_hud_rect(x, y, hr, HUD_CLICK_PASSTHROUGH_MARGIN_PX));
    engage_x11_click_passthrough_on_conn(conn, overlaps)
}

#[cfg(target_os = "linux")]
pub fn with_hud_click_passthrough_for_rect_on_conn<'a>(
    conn: &'a x11rb::rust_connection::RustConnection,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
) -> HudClickPassthroughGuard<Box<dyn FnOnce() + 'a>> {
    let overlaps = current_hud_screen_rect().is_some_and(|hr| {
        rect_overlaps_hud_rect(x1, y1, x2, y2, hr, HUD_CLICK_PASSTHROUGH_MARGIN_PX)
    });
    engage_x11_click_passthrough_on_conn(conn, overlaps)
}

#[cfg(target_os = "linux")]
pub fn with_hud_click_passthrough_for_point(
    x: i32,
    y: i32,
) -> HudClickPassthroughGuard<Box<dyn FnOnce()>> {
    let overlaps = current_hud_screen_rect()
        .is_some_and(|hr| point_overlaps_hud_rect(x, y, hr, HUD_CLICK_PASSTHROUGH_MARGIN_PX));
    engage_x11_click_passthrough_standalone(overlaps)
}

#[cfg(target_os = "linux")]
pub fn with_hud_click_passthrough_for_rect(
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
) -> HudClickPassthroughGuard<Box<dyn FnOnce()>> {
    let overlaps = current_hud_screen_rect().is_some_and(|hr| {
        rect_overlaps_hud_rect(x1, y1, x2, y2, hr, HUD_CLICK_PASSTHROUGH_MARGIN_PX)
    });
    engage_x11_click_passthrough_standalone(overlaps)
}

#[cfg(target_os = "linux")]
fn engage_x11_click_passthrough_on_conn<'a>(
    conn: &'a x11rb::rust_connection::RustConnection,
    overlaps: bool,
) -> HudClickPassthroughGuard<Box<dyn FnOnce() + 'a>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt};
    use x11rb::protocol::xproto::ClipOrdering;
    use x11rb::wrapper::ConnectionExt as WrapperExt;

    let win = HUD_X11_WINDOW_ATOMIC.load(Ordering::Acquire);
    let confirm_active = HUD_CONFIRM_ACTIVE.load(Ordering::Acquire);
    let restore: Box<dyn FnOnce() + 'a> = Box::new(move || {
        std::thread::sleep(std::time::Duration::from_millis(12));
        if HUD_X11_WINDOW_ATOMIC.load(Ordering::Acquire) == win && win != 0 {
            let _ = conn.shape_mask(shape::SO::SET, shape::SK::INPUT, win, 0, 0, x11rb::NONE);
            let _ = conn.flush();
        }
    });
    begin_click_passthrough_with(
        overlaps,
        win != 0,
        confirm_active,
        &TEMP_CLICK_PASSTHROUGH_DEPTH,
        || {
            let _ = conn.shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                win,
                0,
                0,
                &[],
            );
            let _ = conn.sync();
            std::thread::sleep(std::time::Duration::from_millis(16));
        },
        restore,
    )
}

#[cfg(target_os = "linux")]
fn engage_x11_click_passthrough_standalone(
    overlaps: bool,
) -> HudClickPassthroughGuard<Box<dyn FnOnce()>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt};
    use x11rb::protocol::xproto::ClipOrdering;
    use x11rb::wrapper::ConnectionExt as WrapperExt;

    let win = HUD_X11_WINDOW_ATOMIC.load(Ordering::Acquire);
    let confirm_active = HUD_CONFIRM_ACTIVE.load(Ordering::Acquire);
    let restore: Box<dyn FnOnce()> = Box::new(move || {
        std::thread::sleep(std::time::Duration::from_millis(12));
        if HUD_X11_WINDOW_ATOMIC.load(Ordering::Acquire) == win && win != 0 {
            let _ = crate::windows_linux::with_x11(|conn, _, _, _, _, _| {
                let _ =
                    conn.shape_mask(shape::SO::SET, shape::SK::INPUT, win, 0, 0, x11rb::NONE);
                let _ = conn.flush();
                Ok(())
            });
        }
    });
    begin_click_passthrough_with(
        overlaps,
        win != 0,
        confirm_active,
        &TEMP_CLICK_PASSTHROUGH_DEPTH,
        || {
            let _ = crate::windows_linux::with_x11(|conn, _, _, _, _, _| {
                let _ = conn.shape_rectangles(
                    shape::SO::SET,
                    shape::SK::INPUT,
                    ClipOrdering::UNSORTED,
                    win,
                    0,
                    0,
                    &[],
                );
                let _ = conn.sync();
                Ok(())
            });
            std::thread::sleep(std::time::Duration::from_millis(16));
        },
        restore,
    )
}

// X11 keysym constants for global single-key Push-to-Talk (`DIVE_PTT_KEY`).
const XK_CONTROL_R: u32 = 0xffe4;
const XK_ALT_R: u32 = 0xffea;
const XK_F2: u32 = 0xffbf;
const XK_F8: u32 = 0xffc5;
const XK_F9: u32 = 0xffc6;
const XK_PAUSE: u32 = 0xff13;
const XK_SCROLL_LOCK: u32 = 0xff14;
const XK_CAPS_LOCK: u32 = 0xffe5;

/// Parse `DIVE_PTT_KEY` into `(Option<x11_keysym>, display_label)`.
/// Defaults to Right Ctrl (`XK_Control_R = 0xffe4`), matching Windows `DIVE_PTT_KEY=rctrl`.
pub fn resolve_ptt_key_from_str(raw: &str) -> (Option<u32>, String) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "0" | "disabled" => (None, "未启用".into()),
        "ralt" | "rightalt" | "right_alt" | "right-alt" => (Some(XK_ALT_R), "右Alt".into()),
        "f2" => (Some(XK_F2), "F2".into()),
        "f8" => (Some(XK_F8), "F8".into()),
        "f9" => (Some(XK_F9), "F9".into()),
        "pause" => (Some(XK_PAUSE), "Pause".into()),
        "scrolllock" | "scroll" => (Some(XK_SCROLL_LOCK), "ScrollLock".into()),
        "capslock" | "caps" => (Some(XK_CAPS_LOCK), "CapsLock".into()),
        _ => (Some(XK_CONTROL_R), "右Ctrl".into()),
    }
}

#[cfg(target_os = "linux")]
fn resolve_ptt_key_env() -> (Option<u32>, String) {
    let raw = std::env::var("DIVE_PTT_KEY").unwrap_or_default();
    resolve_ptt_key_from_str(&raw)
}

/// Independent held-state tracker for Linux global single-key PTT (`DIVE_PTT_KEY`) and
/// `Alt+V` PTT (`VoiceMode::Ptt`), ensuring overlapping presses never double-emit
/// `HudSignal::PttState` and mode switches cleanly release active PTT state.
#[derive(Debug, Default)]
pub struct LinuxPttTracker {
    single_held: bool,
    alt_v_held: bool,
}

impl LinuxPttTracker {
    pub fn is_any_held(&self) -> bool {
        self.single_held || self.alt_v_held
    }

    pub fn is_alt_v_held(&self) -> bool {
        self.alt_v_held
    }

    /// Observe live physical state of `DIVE_PTT_KEY` (`single_down`) under hotkey mode
    /// (`0 = off`, `1 = session/continuous`, `2 = ptt`). Returns `Some(active)` only when
    /// the combined PTT state transitions.
    pub fn observe_single_key(&mut self, hk_mode: u8, single_down: bool) -> Option<bool> {
        let want = hk_mode != 0 && single_down;
        if want && !self.single_held {
            self.single_held = true;
            if !self.alt_v_held {
                return Some(true);
            }
        } else if !want && self.single_held {
            self.single_held = false;
            if !self.alt_v_held {
                return Some(false);
            }
        }
        None
    }

    /// Observe `Alt+V` key press/release while in `VoiceMode::Ptt` (`hk_mode == 2`).
    pub fn observe_alt_v(&mut self, hk_mode: u8, alt_v_down: bool) -> Option<bool> {
        let want = hk_mode == 2 && alt_v_down;
        if want && !self.alt_v_held {
            self.alt_v_held = true;
            if !self.single_held {
                return Some(true);
            }
        } else if !want && self.alt_v_held {
            self.alt_v_held = false;
            if !self.single_held {
                return Some(false);
            }
        }
        None
    }

    /// Reconcile held state when voice hotkey mode changes (`0` releases both,
    /// `1` releases `Alt+V` PTT while preserving single-key `Right Ctrl` PTT).
    pub fn reconcile_mode(&mut self, hk_mode: u8) -> Option<bool> {
        let was_any = self.is_any_held();
        if hk_mode != 2 {
            self.alt_v_held = false;
        }
        if hk_mode == 0 {
            self.single_held = false;
        }
        let now_any = self.is_any_held();
        if was_any && !now_any {
            Some(false)
        } else {
            None
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Briefly suppress manual-takeover detection while KV-Dive itself injects
/// synthetic XTest mouse clicks or scrolls.
pub fn suppress_takeover_for(duration_ms: u64) {
    SUPPRESS_TAKEOVER_UNTIL_MS.store(now_ms().saturating_add(duration_ms), Ordering::SeqCst);
}

// The URL is a bearer capability. Send it once, over a private pipe, never
// through the process command line or inherited environment.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn spawn_webkit_host(script: &str, url: &str) -> std::io::Result<std::process::Child> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let bootstrap =
        format!("import sys\nurl = sys.stdin.read()\nif not url: sys.exit(2)\n{script}");
    let mut child = Command::new("python3")
        .args(["-u", "-c", &bootstrap])
        .env("WEBKIT_DISABLE_COMPOSITING_MODE", "1")
        .env("WEBKIT_DISABLE_DMABUF_RENDERER", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let sent = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("HUD pipe unavailable"))
        .and_then(|mut pipe| pipe.write_all(url.as_bytes()));
    // Dropping the writer signals EOF before we wait for WEBKIT_READY.
    if let Err(error) = sent {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child)
}

#[cfg(target_os = "linux")]
mod x11_hud {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU8};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::sync::oneshot;
    use x11rb::connection::Connection;
    use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt};
    use x11rb::protocol::xproto::*;
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as WrapperExt;

    const HUD_W: u16 = 540;
    const HUD_H: u16 = 126;

    // Button rects inside the 540x126 HUD during interactive Confirm overlay mode:
    // [left, top, right, bottom] in window-local pixels.
    const BTN_CONFIRM: [i32; 4] = [212, 82, 314, 114];
    const BTN_CANCEL: [i32; 4] = [324, 82, 420, 114];
    const BTN_STOP: [i32; 4] = [430, 82, 522, 114];

    const HUD_PAINTER_PY: &str = r#"
import json, struct, sys
try:
    import cairo, gi
    gi.require_version("Pango", "1.0")
    gi.require_version("PangoCairo", "1.0")
    from gi.repository import Pango, PangoCairo
    OK = True
except Exception:
    OK = False

def hex_rgb(v):
    return ((v >> 16) & 0xFF) / 255.0, ((v >> 8) & 0xFF) / 255.0, (v & 0xFF) / 255.0

def draw_pill_btn(cr, x, y, w, h, bg_hex, fg_hex, text):
    r = 6.0
    cr.new_sub_path()
    cr.arc(x + w - r, y + r, r, -1.5708, 0)
    cr.arc(x + w - r, y + h - r, r, 0, 1.5708)
    cr.arc(x + r, y + h - r, r, 1.5708, 3.14159)
    cr.arc(x + r, y + r, r, 3.14159, 4.71239)
    cr.close_path()
    br, bg, bb = hex_rgb(bg_hex)
    cr.set_source_rgb(br, bg, bb)
    cr.fill()
    layout = PangoCairo.create_layout(cr)
    layout.set_font_description(Pango.FontDescription("Noto Sans CJK SC, Sans Bold 10"))
    layout.set_width(w * Pango.SCALE)
    layout.set_alignment(Pango.Alignment.CENTER)
    layout.set_text(text, -1)
    _, logical = layout.get_pixel_extents()
    fr, fg, fb = hex_rgb(fg_hex)
    cr.set_source_rgb(fr, fg, fb)
    cr.move_to(x, y + max(2, (h - logical.height) / 2))
    PangoCairo.show_layout(cr, layout)

def render(w, h, accent, label, detail, confirm_rem=None):
    surf = cairo.ImageSurface(cairo.FORMAT_RGB24, w, h)
    cr = cairo.Context(surf)

    # Dark slate card background
    cr.set_source_rgb(0.067, 0.094, 0.153)  # #111827
    cr.rectangle(0, 0, w, h)
    cr.fill()

    # Left state accent bar
    ar, ag, ab = hex_rgb(accent)
    cr.set_source_rgb(ar, ag, ab)
    cr.rectangle(0, 0, 8, h)
    cr.fill()

    # Subtle 1px border (amber-terracotta glow when confirming)
    if confirm_rem is not None:
        cr.set_source_rgb(0.85, 0.31, 0.16)  # #D94E28
    else:
        cr.set_source_rgb(0.24, 0.31, 0.42)  # #3D4F6B
    cr.set_line_width(2.0)
    cr.rectangle(1, 1, w - 2, h - 2)
    cr.stroke()

    # Status indicator dot
    cr.set_source_rgb(ar, ag, ab)
    cr.arc(28, 28, 7.5, 0, 6.283185)
    cr.fill()

    # Bold header label
    layout_t = PangoCairo.create_layout(cr)
    layout_t.set_font_description(Pango.FontDescription("Noto Sans CJK SC, Sans Bold 14"))
    layout_t.set_width((w - 64) * Pango.SCALE)
    layout_t.set_ellipsize(Pango.EllipsizeMode.END)
    layout_t.set_text(label or "KV-Dive", -1)
    cr.set_source_rgb(0.97, 0.98, 1.0)
    cr.move_to(46, 15)
    PangoCairo.show_layout(cr, layout_t)

    if confirm_rem is not None:
        # Detail line (single compact line above button bar)
        layout_d = PangoCairo.create_layout(cr)
        layout_d.set_font_description(Pango.FontDescription("Noto Sans CJK SC, Sans 11"))
        layout_d.set_width((w - 42) * Pango.SCALE)
        layout_d.set_ellipsize(Pango.EllipsizeMode.END)
        layout_d.set_text(detail or "", -1)
        cr.set_source_rgb(0.86, 0.90, 0.96)
        cr.move_to(24, 48)
        PangoCairo.show_layout(cr, layout_d)

        # Countdown badge on bottom-left
        layout_c = PangoCairo.create_layout(cr)
        layout_c.set_font_description(Pango.FontDescription("Noto Sans CJK SC, Sans Bold 10"))
        layout_c.set_width(180 * Pango.SCALE)
        layout_c.set_text(f"自动取消：{confirm_rem}s", -1)
        cr.set_source_rgb(0.98, 0.75, 0.14)
        cr.move_to(24, 90)
        PangoCairo.show_layout(cr, layout_c)

        # 3 clickable action pills matching BTN_CONFIRM / BTN_CANCEL / BTN_STOP
        draw_pill_btn(cr, 212, 82, 102, 32, 0x10B981, 0xFFFFFF, "确认 Confirm")
        draw_pill_btn(cr, 324, 82, 96, 32, 0x334155, 0xF8FAFC, "取消 Cancel")
        draw_pill_btn(cr, 430, 82, 92, 32, 0xDC2626, 0xFFFFFF, "急停 Stop")
    else:
        # Multi-line wrapped detail (up to 2 lines)
        layout_d = PangoCairo.create_layout(cr)
        layout_d.set_font_description(Pango.FontDescription("Noto Sans CJK SC, Sans 12"))
        layout_d.set_width((w - 42) * Pango.SCALE)
        layout_d.set_height(50 * Pango.SCALE)
        layout_d.set_wrap(Pango.WrapMode.WORD_CHAR)
        layout_d.set_ellipsize(Pango.EllipsizeMode.END)
        layout_d.set_text(detail or "", -1)
        cr.set_source_rgb(0.86, 0.90, 0.96)
        cr.move_to(24, 48)
        PangoCairo.show_layout(cr, layout_d)

        # Bottom hint bar
        layout_h = PangoCairo.create_layout(cr)
        layout_h.set_font_description(Pango.FontDescription("Noto Sans CJK SC, Sans 9"))
        layout_h.set_width((w - 36) * Pango.SCALE)
        layout_h.set_alignment(Pango.Alignment.RIGHT)
        layout_h.set_text("Alt+Shift+S 急停  ·  Alt+Shift+M 静音", -1)
        cr.set_source_rgb(0.58, 0.64, 0.72)
        cr.move_to(18, h - 22)
        PangoCairo.show_layout(cr, layout_h)

    surf.flush()
    return bytes(surf.get_data())

out = sys.stdout.buffer
if not OK:
    out.write(struct.pack("<I", 0))
    out.flush()
    sys.exit(0)

out.write(struct.pack("<I", 1))
out.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
        buf = render(
            int(req.get("w", 540)),
            int(req.get("h", 126)),
            int(req.get("accent", 0x10B981)),
            str(req.get("label", "KV-Dive")),
            str(req.get("detail", "")),
            req.get("confirm_rem", None),
        )
        out.write(struct.pack("<I", len(buf)))
        out.write(buf)
        out.flush()
    except Exception:
        out.write(struct.pack("<I", 0))
        out.flush()
"#;

    struct HudPainter {
        child: Child,
        stdin: ChildStdin,
        stdout: ChildStdout,
    }

    impl HudPainter {
        fn spawn() -> Option<Self> {
            let mut child = Command::new("python3")
                .args(["-u", "-c", HUD_PAINTER_PY])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let stdin = child.stdin.take()?;
            let mut stdout = child.stdout.take()?;
            let mut flag = [0u8; 4];
            if stdout.read_exact(&mut flag).is_err() || u32::from_le_bytes(flag) != 1 {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Some(Self {
                child,
                stdin,
                stdout,
            })
        }

        fn render(
            &mut self,
            w: u16,
            h: u16,
            accent: u32,
            label: &str,
            detail: &str,
            confirm_rem: Option<u64>,
        ) -> Option<Vec<u8>> {
            let expected = (w as usize) * (h as usize) * 4;
            let payload = serde_json::json!({
                "w": w,
                "h": h,
                "accent": accent,
                "label": label,
                "detail": detail,
                "confirm_rem": confirm_rem,
            });
            writeln!(self.stdin, "{}", payload).ok()?;
            self.stdin.flush().ok()?;
            let mut hdr = [0u8; 4];
            self.stdout.read_exact(&mut hdr).ok()?;
            let len = u32::from_le_bytes(hdr) as usize;
            if len != expected {
                return None;
            }
            let mut buf = vec![0u8; len];
            self.stdout.read_exact(&mut buf).ok()?;
            Some(buf)
        }
    }

    impl Drop for HudPainter {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Make an X11 overlay window click-through by clearing its XShape input region.
    fn make_click_through(conn: &RustConnection, win: Window) {
        let _ = conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            win,
            0,
            0,
            &[],
        );
    }

    /// Expose ONLY the 3 Confirm/Cancel/Stop button rects as clickable input regions on the
    /// non-focus-stealing override-redirect HUD window.
    fn make_confirm_buttons_clickable(conn: &RustConnection, win: Window) {
        let to_rect = |b: [i32; 4]| Rectangle {
            x: b[0] as i16,
            y: b[1] as i16,
            width: (b[2] - b[0]).max(1) as u16,
            height: (b[3] - b[1]).max(1) as u16,
        };
        let rects = [
            to_rect(BTN_CONFIRM),
            to_rect(BTN_CANCEL),
            to_rect(BTN_STOP),
        ];
        let _ = conn.change_window_attributes(
            win,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS),
        );
        let _ = conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            win,
            0,
            0,
            &rects,
        );
        let _ = conn.flush();
    }

    fn point_in_rect(x: i32, y: i32, r: [i32; 4]) -> bool {
        x >= r[0] && x <= r[2] && y >= r[1] && y <= r[3]
    }

    struct ActiveConfirm {
        action_label: String,
        detail: String,
        deadline: Instant,
        last_rem_secs: u64,
        reply: Option<oneshot::Sender<ConfirmDecision>>,
    }

    const LINUX_WEBKIT_HOST_PY: &str = r#"
import ctypes, json, os, sys
try:
    ctypes.CDLL("libc.so.6").prctl(1, 9)  # PR_SET_PDEATHSIG = SIGKILL
except Exception:
    pass
os.environ.setdefault("WEBKIT_DISABLE_COMPOSITING_MODE", "1")
os.environ.setdefault("WEBKIT_DISABLE_DMABUF_RENDERER", "1")
try:
    import cairo, gi
    gi.require_version("Gtk", "3.0")
    gi.require_version("Gdk", "3.0")
    try:
        gi.require_version("WebKit2", "4.1")
    except Exception:
        gi.require_version("WebKit2", "4.0")
    from gi.repository import Gtk, Gdk, WebKit2, GLib
    try:
        gi.require_version("GdkX11", "3.0")
        from gi.repository import GdkX11
    except Exception:
        GdkX11 = None
except Exception:
    sys.exit(42)

css = Gtk.CssProvider()
css.load_from_data(b"window, window.background { background-color: transparent; background-image: none; border: none; box-shadow: none; }")
Gtk.StyleContext.add_provider_for_screen(Gdk.Screen.get_default(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)

win = Gtk.Window(type=Gtk.WindowType.TOPLEVEL)
win.set_title("KV-Dive HUD")
screen = win.get_screen()
visual = screen.get_rgba_visual()
if visual:
    win.set_visual(visual)
win.set_app_paintable(True)
win.set_decorated(False)
win.set_keep_above(True)
win.set_skip_taskbar_hint(True)
win.set_skip_pager_hint(True)
win.set_accept_focus(False)
win.set_focus_on_map(False)
win.set_type_hint(Gdk.WindowTypeHint.UTILITY)

def get_workarea():
    disp = screen.get_display()
    mon = disp.get_primary_monitor() if disp else None
    if mon:
        wa = mon.get_workarea()
        if wa.width > 0 and wa.height > 0:
            return wa.x, wa.y, wa.width, wa.height
    return 0, 32, max(800, screen.get_width()), max(600, screen.get_height() - 32)

state = {"x": 0, "y": 40, "w": 240, "h": 66, "dragged": False, "anchor_x": 0, "anchor_y": 40, "centered": False, "dock_corner": "top-right"}

def emit_rect():
    print(f"HUD_RECT {state['x']} {state['y']} {state['x']+state['w']} {state['y']+state['h']}", flush=True)

def emit_xid():
    gdk_win = win.get_window()
    if gdk_win is None:
        return False
    xid = None
    try:
        if hasattr(gdk_win, "get_xid"):
            xid = int(gdk_win.get_xid())
        elif GdkX11 is not None:
            xid = int(GdkX11.X11Window.get_xid(gdk_win))
    except Exception:
        xid = None
    if xid:
        print(f"HUD_XID {xid}", flush=True)
    return False

def place_window(w, h, centered=False):
    wx, wy, ww, wh = get_workarea()
    w = max(120, min(680, int(w)))
    h = max(36, min(780, int(h)))
    if centered:
        x = wx + (ww - w) // 2
        y = wy + max(56, min(180, int(wh * 0.17)))
        state["centered"] = True
    else:
        state["centered"] = False
        if not state["dragged"]:
            corner = state.get("dock_corner", "top-right")
            if corner == "top-left":
                x = wx + 12
                y = wy + 10
            elif corner == "bottom-right":
                x = wx + ww - w - 12
                y = wy + wh - h - 12
            elif corner == "bottom-left":
                x = wx + 12
                y = wy + wh - h - 12
            else:
                x = wx + ww - w - 12
                y = wy + 10
        else:
            x = state["anchor_x"]
            y = state["anchor_y"]
    x = max(wx, min(wx + ww - w, x))
    y = max(wy, min(wy + wh - h, y))
    if not centered:
        state["anchor_x"], state["anchor_y"] = x, y
    state["x"], state["y"], state["w"], state["h"] = x, y, w, h
    win.resize(w, h)
    win.move(x, y)
    GLib.idle_add(lambda: (win.move(state["x"], state["y"]), False)[1])
    if not centered and not state["dragged"]:
        GLib.timeout_add(35, lambda: (win.move(state["x"], state["y"]), False)[1])
    win.queue_draw()
    emit_rect()

def on_focus_out(_widget, _event):
    if win.get_accept_focus():
        win.set_accept_focus(False)
    return False
win.connect("focus-out-event", on_focus_out)

def on_draw(widget, cr):
    cr.set_operator(cairo.OPERATOR_CLEAR)
    cr.paint()
    cr.set_operator(cairo.OPERATOR_OVER)
    return False
win.connect("draw", on_draw)

ucm = WebKit2.UserContentManager()
def focus_window_now():
    if not win.get_accept_focus():
        return False
    gdk_win = win.get_window()
    ts = Gdk.CURRENT_TIME
    if GdkX11 is not None and gdk_win is not None:
        try:
            ts = GdkX11.x11_get_server_time(gdk_win)
        except Exception:
            ts = Gdk.CURRENT_TIME
    win.present_with_time(ts)
    if gdk_win is not None:
        try:
            gdk_win.focus(ts)
        except Exception:
            pass
    wv.grab_focus()
    return False

def on_host_msg(_ucm, js_res):
    try:
        raw = js_res.get_js_value().to_string()
        msg = json.loads(raw)
    except Exception:
        return
    t = msg.get("type")
    if t == "resize":
        place_window(msg.get("w", 240), msg.get("h", 66), bool(msg.get("centered", False)))
    elif t == "move_by":
        if state["centered"]:
            return
        wx, wy, ww, wh = get_workarea()
        dx = int(round(msg.get("dx", 0)))
        dy = int(round(msg.get("dy", 0)))
        state["dragged"] = True
        state["x"] = max(wx, min(wx + ww - state["w"], state["x"] + dx))
        state["y"] = max(wy, min(wy + wh - state["h"], state["y"] + dy))
        state["anchor_x"], state["anchor_y"] = state["x"], state["y"]
        win.move(state["x"], state["y"])
        emit_rect()
    elif t == "set_dock_corner":
        c = str(msg.get("corner", "top-right")).strip().lower()
        if c not in ("top-right", "top-left", "bottom-right", "bottom-left"):
            c = "top-right"
        state["dock_corner"] = c
        state["dragged"] = False
        if not state["centered"]:
            place_window(state["w"], state["h"], False)
    elif t == "set_focusable":
        val = bool(msg.get("value", False))
        win.set_accept_focus(val)
        if val:
            focus_window_now()
            GLib.timeout_add(40, focus_window_now)
    elif t == "copy_text":
        txt = msg.get("text", "")
        if txt:
            cb = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
            cb.set_text(txt, -1)
            cb.store()
    elif t == "confirm_rects":
        c = msg.get("confirm", [0,0,0,0])
        ca = msg.get("cancel", [0,0,0,0])
        st = msg.get("stop", [0,0,0,0])
        ox, oy = state["x"], state["y"]
        vals = [c[0]+ox, c[1]+oy, c[2]+ox, c[3]+oy, ca[0]+ox, ca[1]+oy, ca[2]+ox, ca[3]+oy, st[0]+ox, st[1]+oy, st[2]+ox, st[3]+oy]
        print("CONFIRM_RECTS " + " ".join(str(int(v)) for v in vals), flush=True)

ucm.connect("script-message-received::hudHost", on_host_msg)
ucm.register_script_message_handler("hudHost")

wv = WebKit2.WebView.new_with_user_content_manager(ucm)
wv.set_size_request(1, 1)
wv.set_background_color(Gdk.RGBA(0, 0, 0, 0))
settings = wv.get_settings()
settings.set_enable_developer_extras(False)
settings.set_enable_write_console_messages_to_stdout(False)
wv.connect("context-menu", lambda *_: True)
wv.load_uri(url)
win.add(wv)
win.connect("map-event", lambda *_: emit_xid())
place_window(200, 42)
win.show_all()
emit_xid()
GLib.idle_add(emit_xid)
print("WEBKIT_READY", flush=True)

win.connect("destroy", Gtk.main_quit)
Gtk.main()
"#;

    struct WebKitHudProcess {
        child: Child,
    }

    impl WebKitHudProcess {
        fn spawn(
            url: &str,
            hud_rect: Arc<Mutex<[i32; 4]>>,
            confirm_rects: Arc<Mutex<Option<ConfirmButtonRects>>>,
        ) -> Option<Self> {
            let mut host = Self {
                child: spawn_webkit_host(LINUX_WEBKIT_HOST_PY, url).ok()?,
            };
            let stdout = host.child.stdout.take()?;
            let (ready_tx, ready_rx) = mpsc::channel::<bool>();
            std::thread::Builder::new()
                .name("kv-linux-webkit-io".into())
                .spawn(move || {
                    let reader = BufReader::new(stdout);
                    let mut sent_ready = false;
                    for line in reader.lines().map_while(Result::ok) {
                        if line.starts_with("WEBKIT_READY") {
                            if !sent_ready {
                                sent_ready = true;
                                let _ = ready_tx.send(true);
                            }
                        } else if let Some(rest) = line.strip_prefix("HUD_RECT ") {
                            let nums: Vec<i32> = rest
                                .split_whitespace()
                                .filter_map(|s| s.parse().ok())
                                .collect();
                            if nums.len() == 4 {
                                let rect = [nums[0], nums[1], nums[2], nums[3]];
                                update_hud_screen_rect(rect);
                                if let Ok(mut g) = hud_rect.lock() {
                                    *g = rect;
                                }
                            }
                        } else if let Some(rest) = line.strip_prefix("HUD_XID ") {
                            if let Ok(xid) = rest.trim().parse::<u32>() {
                                set_hud_x11_window(xid);
                            }
                        } else if let Some(rest) = line.strip_prefix("CONFIRM_RECTS ") {
                            let nums: Vec<i32> = rest
                                .split_whitespace()
                                .filter_map(|s| s.parse().ok())
                                .collect();
                            if nums.len() == 12 {
                                if let Ok(mut g) = confirm_rects.lock() {
                                    *g = Some((
                                        [nums[0], nums[1], nums[2], nums[3]],
                                        [nums[4], nums[5], nums[6], nums[7]],
                                        [nums[8], nums[9], nums[10], nums[11]],
                                    ));
                                }
                            }
                        }
                    }
                    if !sent_ready {
                        let _ = ready_tx.send(false);
                    }
                })
                .ok()?;

            if matches!(ready_rx.recv_timeout(Duration::from_secs(4)), Ok(true)) {
                Some(host)
            } else {
                // The Drop guard also covers failures during reader setup.
                None
            }
        }
    }

    impl Drop for WebKitHudProcess {
        fn drop(&mut self) {
            set_hud_x11_window(0);
            update_hud_screen_rect([0, 0, 0, 0]);
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    enum HudCmd {
        State(HudEvent),
        Halo(HaloTarget),
        ClearHalo,
        Confirm {
            req: ConfirmRequest,
            reply: oneshot::Sender<ConfirmDecision>,
        },
        ResolveConfirm(ConfirmDecision),
        Close,
    }

    type ConfirmButtonRects = ([i32; 4], [i32; 4], [i32; 4]);

    #[derive(Clone)]
    pub struct HudHandle {
        tx: Option<mpsc::Sender<HudCmd>>,
        hub: Option<HudHub>,
        acting: Arc<AtomicBool>,
        voice_hotkey_mode: Arc<AtomicU8>,
        ptt_shortcut: Arc<Mutex<Option<String>>>,
        headless: bool,
        confirm_rects: Arc<Mutex<Option<ConfirmButtonRects>>>,
    }

    fn state_color(state: &str) -> u32 {
        match state {
            "ready" => 0x10B981,        // emerald
            "listening" => 0x38BDF8,    // sky
            "preview" => 0x60A5FA,      // blue
            "transcribing" => 0xFBBF24, // amber
            "thinking" => 0xA78BFA,     // violet
            "acting" => 0x60A5FA,       // electric blue
            "takeover" | "muted" | "standby" => 0x64748B,
            "error" => 0xEF4444, // rose
            _ => 0x22C55E,
        }
    }

    fn find_keycode(conn: &RustConnection, keysym: u32) -> Option<u8> {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc) + 1;
        let rep = conn
            .get_keyboard_mapping(min_kc, count)
            .ok()?
            .reply()
            .ok()?;
        let per = rep.keysyms_per_keycode as usize;
        if per == 0 {
            return None;
        }
        for (idx, chunk) in rep.keysyms.chunks(per).enumerate() {
            if chunk.first().copied() == Some(keysym) || chunk.get(1).copied() == Some(keysym) {
                return Some(min_kc.wrapping_add(idx as u8));
            }
        }
        None
    }

    fn blit_bgra_strips(
        conn: &RustConnection,
        win: Window,
        gc: Gcontext,
        depth: u8,
        w: u16,
        h: u16,
        bgra: &[u8],
    ) {
        let row_bytes = (w as usize) * 4;
        if row_bytes == 0 || bgra.len() < row_bytes * (h as usize) {
            return;
        }
        let strip_h: u16 = 21;
        let mut y: u16 = 0;
        while y < h {
            let chunk_h = strip_h.min(h - y);
            let start = (y as usize) * row_bytes;
            let end = start + (chunk_h as usize) * row_bytes;
            let _ = conn.put_image(
                ImageFormat::Z_PIXMAP,
                win,
                gc,
                w,
                chunk_h,
                0,
                y as i16,
                0,
                depth,
                &bgra[start..end],
            );
            y += chunk_h;
        }
        let _ = conn.flush();
    }

    fn draw_pill_fallback(
        conn: &RustConnection,
        win: Window,
        gc: Gcontext,
        w: u16,
        h: u16,
        accent: u32,
    ) {
        let bg = 0x111827u32;
        let border = 0x334155u32;
        let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(bg));
        let _ = conn.poly_fill_rectangle(
            win,
            gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width: w,
                height: h,
            }],
        );
        let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(accent));
        let _ = conn.poly_fill_rectangle(
            win,
            gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width: 8,
                height: h,
            }],
        );
        let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(border));
        let _ = conn.poly_rectangle(
            win,
            gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width: w.saturating_sub(1),
                height: h.saturating_sub(1),
            }],
        );
        let _ = conn.flush();
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_hud(
        conn: &RustConnection,
        win: Window,
        gc: Gcontext,
        depth: u8,
        w: u16,
        h: u16,
        accent: u32,
        label: &str,
        detail: &str,
        confirm_rem: Option<u64>,
        painter: &mut Option<HudPainter>,
        cached_bgra: &mut Option<Vec<u8>>,
        re_render: bool,
    ) {
        if re_render {
            let rendered = if depth == 24 || depth == 32 {
                if let Some(p) = painter.as_mut() {
                    p.render(w, h, accent, label, detail, confirm_rem)
                } else {
                    None
                }
            } else {
                None
            };
            if rendered.is_some() {
                *cached_bgra = rendered;
            } else {
                *cached_bgra = None;
            }
        }
        let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        if let Some(ref buf) = cached_bgra {
            blit_bgra_strips(conn, win, gc, depth, w, h, buf);
        } else {
            draw_pill_fallback(conn, win, gc, w, h, accent);
        }
    }

    impl HudHandle {
        pub fn start(headless: bool, takeover: bool, sig_tx: UnboundedSender<HudSignal>) -> Self {
            let (tx, rx) = mpsc::channel::<HudCmd>();
            let acting = Arc::new(AtomicBool::new(false));
            let acting_bg = acting.clone();
            let voice_hotkey_mode = Arc::new(AtomicU8::new(0));
            let voice_hotkey_mode_bg = voice_hotkey_mode.clone();
            let (ptt_keysym, ptt_label_raw) = resolve_ptt_key_env();
            let ptt_shortcut = Arc::new(Mutex::new(ptt_keysym.map(|_| ptt_label_raw)));
            let ptt_shortcut_bg = ptt_shortcut.clone();
            let confirm_rects = Arc::new(Mutex::new(None));
            let confirm_rects_bg = confirm_rects.clone();
            let hud_screen_rect = Arc::new(Mutex::new([0i32; 4]));
            let hud_screen_rect_bg = hud_screen_rect.clone();

            let want_webkit =
                !headless && std::env::var("DIVE_HUD_NATIVE").as_deref() != Ok("1");
            let hub = if want_webkit {
                tokio::runtime::Handle::try_current().ok().and_then(|rt| {
                    let tx_res = tx.clone();
                    let resolver: kv_core::hud_hub::ConfirmResolver = Arc::new(move |dec| {
                        let _ = tx_res.send(HudCmd::ResolveConfirm(dec));
                    });
                    HudHub::start_with_handle(&rt, sig_tx.clone(), Some(resolver)).ok()
                })
            } else {
                None
            };
            let webkit_url = hub.as_ref().map(|h| h.url_for_platform("linux"));
            let hub_bg = hub.clone();

            let spawned = std::thread::Builder::new()
                .name("kv-linux-hud".into())
                .spawn(move || {
                    let _webkit_proc = webkit_url.as_deref().and_then(|url| {
                        WebKitHudProcess::spawn(
                            url,
                            hud_screen_rect_bg.clone(),
                            confirm_rects_bg.clone(),
                        )
                    });
                    let webkit_active = _webkit_proc.is_some();

                    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
                        if let Ok(mut g) = ptt_shortcut_bg.lock() {
                            *g = None;
                        }
                        while let Ok(cmd) = rx.recv() {
                            match cmd {
                                HudCmd::Close => break,
                                HudCmd::Confirm { reply, .. } => {
                                    let _ = reply.send(ConfirmDecision::Cancelled);
                                }
                                _ => {}
                            }
                        }
                        if let Some(ref h) = hub_bg {
                            h.shutdown();
                        }
                        return;
                    };
                    let screen = &conn.setup().roots[screen_num];
                    let root = screen.root;
                    let depth = screen.root_depth;
                    let sw = screen.width_in_pixels as i32;

                    // Global Alt+Shift+S (Stop), Alt+Shift+M (Mute), Alt+V (Voice Session / PTT),
                    // and Spotlight (Alt+Space or Alt+Shift+Space) grabs
                    let kc_s = find_keycode(&conn, b's' as u32);
                    let kc_m = find_keycode(&conn, b'm' as u32);
                    let kc_v = find_keycode(&conn, b'v' as u32);
                    let kc_ptt = ptt_keysym.and_then(|ks| find_keycode(&conn, ks));
                    if kc_ptt.is_none() {
                        if let Ok(mut g) = ptt_shortcut_bg.lock() {
                            *g = None;
                        }
                    }
                    let kc_space = if !headless && webkit_active {
                        find_keycode(&conn, 0x0020)
                    } else {
                        None
                    };
                    let base_mod = ModMask::M1 | ModMask::SHIFT;
                    let lock_variants = [
                        ModMask::default(),
                        ModMask::LOCK,
                        ModMask::M2,
                        ModMask::LOCK | ModMask::M2,
                    ];
                    for kc in [kc_s, kc_m].into_iter().flatten() {
                        for lv in lock_variants {
                            let _ = conn.grab_key(
                                false,
                                root,
                                base_mod | lv,
                                kc,
                                GrabMode::ASYNC,
                                GrabMode::ASYNC,
                            );
                        }
                    }
                    let mut v_grabbed = false;
                    if let Some(v_kc) = kc_v {
                        let ok = conn
                            .grab_key(false, root, ModMask::M1, v_kc, GrabMode::ASYNC, GrabMode::ASYNC)
                            .ok()
                            .and_then(|c| c.check().ok())
                            .is_some();
                        if ok {
                            v_grabbed = true;
                            for lv in lock_variants.iter().skip(1) {
                                let _ = conn.grab_key(
                                    false,
                                    root,
                                    ModMask::M1 | *lv,
                                    v_kc,
                                    GrabMode::ASYNC,
                                    GrabMode::ASYNC,
                                );
                            }
                        }
                    }
                    let mut ptt_tracker = LinuxPttTracker::default();
                    let mut last_v_toggle = Instant::now()
                        .checked_sub(Duration::from_secs(1))
                        .unwrap_or_else(Instant::now);
                    let mut spotlight_mod: Option<ModMask> = None;
                    if let Some(sp_kc) = kc_space {
                        let try_grab_space = |m: ModMask| -> bool {
                            let ok = conn
                                .grab_key(false, root, m, sp_kc, GrabMode::ASYNC, GrabMode::ASYNC)
                                .ok()
                                .and_then(|c| c.check().ok())
                                .is_some();
                            if ok {
                                for lv in lock_variants.iter().skip(1) {
                                    let _ = conn.grab_key(
                                        false,
                                        root,
                                        m | *lv,
                                        sp_kc,
                                        GrabMode::ASYNC,
                                        GrabMode::ASYNC,
                                    );
                                }
                            }
                            ok
                        };
                        if try_grab_space(ModMask::M1) {
                            spotlight_mod = Some(ModMask::M1);
                            if let Some(ref h) = hub_bg {
                                h.set_spotlight_shortcut("Alt+Space");
                            }
                        } else if try_grab_space(base_mod) {
                            spotlight_mod = Some(base_mod);
                            if let Some(ref h) = hub_bg {
                                h.set_spotlight_shortcut("Alt+Shift+Space");
                            }
                        }
                    }
                    let _ = conn.flush();

                    // Floating override-redirect X11 HUD card (fallback when WebKit2 host is inactive)
                    let mut painter = if !headless && !webkit_active {
                        HudPainter::spawn()
                    } else {
                        None
                    };
                    let pill_w: u16 = if painter.is_some() { HUD_W } else { 220 };
                    let pill_h: u16 = if painter.is_some() { HUD_H } else { 14 };
                    let mut hud_win: Option<(Window, Gcontext, i32, i32)> = None;
                    let mut cur_accent = state_color("ready");
                    let mut cur_label = String::from("KV-Dive");
                    let mut cur_detail = String::from("正在初始化…");
                    let mut cached_bgra: Option<Vec<u8>> = None;

                    if !headless && !webkit_active {
                        if let (Ok(win), Ok(gc)) = (conn.generate_id(), conn.generate_id()) {
                            let x = (sw - pill_w as i32 - 20).max(0) as i16;
                            let y = 40i16;
                            let aux = CreateWindowAux::new()
                                .override_redirect(1)
                                .background_pixel(0x111827)
                                .event_mask(EventMask::EXPOSURE);
                            if conn
                                .create_window(
                                    x11rb::COPY_FROM_PARENT as u8,
                                    win,
                                    root,
                                    x,
                                    y,
                                    pill_w,
                                    pill_h,
                                    0,
                                    WindowClass::INPUT_OUTPUT,
                                    0,
                                    &aux,
                                )
                                .is_ok()
                            {
                                let _ = conn.change_property8(
                                    PropMode::REPLACE,
                                    win,
                                    AtomEnum::WM_NAME,
                                    AtomEnum::STRING,
                                    b"KV-Dive HUD",
                                );
                                make_click_through(&conn, win);
                                let _ = conn.create_gc(gc, win, &CreateGCAux::new());
                                let _ = conn.map_window(win);
                                paint_hud(
                                    &conn,
                                    win,
                                    gc,
                                    depth,
                                    pill_w,
                                    pill_h,
                                    cur_accent,
                                    &cur_label,
                                    &cur_detail,
                                    None,
                                    &mut painter,
                                    &mut cached_bgra,
                                    true,
                                );
                                hud_win = Some((win, gc, x as i32, y as i32));
                            }
                        }
                    }

                    let mut halo_win: Option<(Window, Instant)> = None;
                    let mut active_confirm: Option<ActiveConfirm> = None;
                    let mut last_takeover = Instant::now() - Duration::from_secs(5);
                    let mut last_poll = Instant::now();
                    let mut was_acting = false;
                    let mut takeover_det = crate::safety_linux::TakeoverDetector::new(28);
                    let mut esc_det = crate::safety_linux::DoubleEscapeDetector::new(550);
                    let kc_esc: Option<u8> = {
                        let min_kc = conn.setup().min_keycode;
                        let max_kc = conn.setup().max_keycode;
                        let count = max_kc.saturating_sub(min_kc) + 1;
                        conn.get_keyboard_mapping(min_kc, count)
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .and_then(|rep| {
                                let per = rep.keysyms_per_keycode as usize;
                                if per == 0 {
                                    return None;
                                }
                                rep.keysyms
                                    .chunks(per)
                                    .enumerate()
                                    .find(|(_, ch)| ch.first().copied() == Some(0xff1b))
                                    .map(|(idx, _)| min_kc.wrapping_add(idx as u8))
                            })
                    };

                    loop {
                        let mut should_close = false;
                        let mut pending_state: Option<HudEvent> = None;
                        while let Ok(cmd) = rx.try_recv() {
                            match cmd {
                                HudCmd::Close => {
                                    should_close = true;
                                    break;
                                }
                                HudCmd::State(ev) => {
                                    acting_bg.store(ev.state == "acting", Ordering::SeqCst);
                                    pending_state = Some(ev);
                                }
                                HudCmd::ClearHalo => {
                                    if let Some((old, _)) = halo_win.take() {
                                        let _ = conn.destroy_window(old);
                                        let _ = conn.flush();
                                    }
                                }
                                HudCmd::ResolveConfirm(dec) => {
                                    // Physical-origin guard: reject WebKit confirm clicks injected
                                    // during KV-Dive's own synthetic input suppression window.
                                    if dec == ConfirmDecision::Confirmed {
                                        let ts = now_ms();
                                        let sup_until = SUPPRESS_TAKEOVER_UNTIL_MS
                                            .load(Ordering::SeqCst)
                                            .max(crate::safety_linux::takeover_suppressed_until_ms());
                                        if ts < sup_until {
                                            continue;
                                        }
                                    }
                                    if let Some(mut ac) = active_confirm.take() {
                                        set_hud_confirm_active(false);
                                        if let Ok(mut g) = confirm_rects_bg.lock() {
                                            *g = None;
                                        }
                                        if let Some(ref h) = hub_bg {
                                            h.clear_confirm();
                                        }
                                        if let Some((old, _)) = halo_win.take() {
                                            let _ = conn.destroy_window(old);
                                            let _ = conn.flush();
                                        }
                                        if let Some(rtx) = ac.reply.take() {
                                            let _ = rtx.send(dec);
                                        }
                                    }
                                }
                                HudCmd::Confirm { req, reply } => {
                                    // Cancel any superseded pending confirmation cleanly.
                                    if let Some(mut prev) = active_confirm.take() {
                                        if let Some(ptx) = prev.reply.take() {
                                            let _ = ptx.send(ConfirmDecision::Cancelled);
                                        }
                                    }
                                    if hud_win.is_none() && !webkit_active {
                                        let _ = reply.send(ConfirmDecision::Cancelled);
                                        continue;
                                    }
                                    let secs = req.timeout_secs.clamp(2, 60);
                                    let deadline = Instant::now() + Duration::from_secs(secs);
                                    let title = format!("Confirm action? · {}", req.action_label);
                                    let detail = req.detail.clone();
                                    if let Some(ref h) = hub_bg {
                                        h.set_confirm(&req.action_label, &req.detail, deadline);
                                    }
                                    if let Some(h) = req.target {
                                        if let Some((old, _)) = halo_win.take() {
                                            let _ = conn.destroy_window(old);
                                        }
                                        if let Ok(hw) = conn.generate_id() {
                                            let w_px = h.width.unwrap_or(180).clamp(36, 280) as u16;
                                            let h_px = h.height.unwrap_or(36).clamp(28, 120) as u16;
                                            let t = 3u16;
                                            let rx_p = (h.x - (w_px as i32 / 2)).max(0) as i16;
                                            let ry_p = (h.y - (h_px as i32 / 2)).max(0) as i16;
                                            let aux = CreateWindowAux::new()
                                                .override_redirect(1)
                                                .background_pixel(0xD94E28);
                                            if conn
                                                .create_window(
                                                    x11rb::COPY_FROM_PARENT as u8,
                                                    hw,
                                                    root,
                                                    rx_p,
                                                    ry_p,
                                                    w_px,
                                                    h_px,
                                                    0,
                                                    WindowClass::INPUT_OUTPUT,
                                                    0,
                                                    &aux,
                                                )
                                                .is_ok()
                                            {
                                                let _ = conn.change_property8(
                                                    PropMode::REPLACE,
                                                    hw,
                                                    AtomEnum::WM_NAME,
                                                    AtomEnum::STRING,
                                                    b"KV-Dive Halo",
                                                );
                                                let ring = [
                                                    Rectangle { x: 0, y: 0, width: w_px, height: t },
                                                    Rectangle { x: 0, y: (h_px - t) as i16, width: w_px, height: t },
                                                    Rectangle { x: 0, y: t as i16, width: t, height: h_px - 2 * t },
                                                    Rectangle { x: (w_px - t) as i16, y: t as i16, width: t, height: h_px - 2 * t },
                                                ];
                                                let _ = conn.shape_rectangles(
                                                    shape::SO::SET,
                                                    shape::SK::BOUNDING,
                                                    ClipOrdering::UNSORTED,
                                                    hw,
                                                    0,
                                                    0,
                                                    &ring,
                                                );
                                                make_click_through(&conn, hw);
                                                let _ = conn.configure_window(
                                                    hw,
                                                    &ConfigureWindowAux::new()
                                                        .stack_mode(StackMode::ABOVE),
                                                );
                                                let _ = conn.map_window(hw);
                                                let _ = conn.flush();
                                                halo_win = Some((hw, deadline + Duration::from_secs(1)));
                                            }
                                        }
                                    }
                                    if let Some((win, gc, hx, hy)) = hud_win {
                                        make_confirm_buttons_clickable(&conn, win);
                                        paint_hud(
                                            &conn,
                                            win,
                                            gc,
                                            depth,
                                            pill_w,
                                            pill_h,
                                            0xD94E28,
                                            &title,
                                            &detail,
                                            Some(secs),
                                            &mut painter,
                                            &mut cached_bgra,
                                            true,
                                        );
                                        let _ = conn.sync();
                                        let shift =
                                            |b: [i32; 4]| [b[0] + hx, b[1] + hy, b[2] + hx, b[3] + hy];
                                        if let Ok(mut g) = confirm_rects_bg.lock() {
                                            *g = Some((
                                                shift(BTN_CONFIRM),
                                                shift(BTN_CANCEL),
                                                shift(BTN_STOP),
                                            ));
                                        }
                                    }
                                    active_confirm = Some(ActiveConfirm {
                                        action_label: title,
                                        detail,
                                        deadline,
                                        last_rem_secs: secs,
                                        reply: Some(reply),
                                    });
                                    set_hud_confirm_active(true);
                                }
                                HudCmd::Halo(h) => {
                                    if !headless {
                                        if let Some((old, _)) = halo_win.take() {
                                            let _ = conn.destroy_window(old);
                                        }
                                        if let Ok(hw) = conn.generate_id() {
                                            let (max_w, max_h) = if h.style == HaloStyle::Annotate {
                                                (720, 420)
                                            } else {
                                                (260, 120)
                                            };
                                            let w_px = h.width.unwrap_or(36).clamp(36, max_w) as u16;
                                            let h_px = h.height.unwrap_or(36).clamp(28, max_h) as u16;
                                            let t = 3u16;
                                            let hx = (h.x - (w_px as i32 / 2)).max(0) as i16;
                                            let hy = (h.y - (h_px as i32 / 2)).max(0) as i16;
                                            let color = match h.style {
                                                HaloStyle::Risky => 0xD94E28,
                                                HaloStyle::Preview => 0x38BDF8,
                                                HaloStyle::Annotate => 0x06B6D4,
                                                HaloStyle::Click => 0x10B981,
                                            };
                                            let aux = CreateWindowAux::new()
                                                .override_redirect(1)
                                                .background_pixel(color);
                                            if conn
                                                .create_window(
                                                    x11rb::COPY_FROM_PARENT as u8,
                                                    hw,
                                                    root,
                                                    hx,
                                                    hy,
                                                    w_px,
                                                    h_px,
                                                    0,
                                                    WindowClass::INPUT_OUTPUT,
                                                    0,
                                                    &aux,
                                                )
                                                .is_ok()
                                            {
                                                let _ = conn.change_property8(
                                                    PropMode::REPLACE,
                                                    hw,
                                                    AtomEnum::WM_NAME,
                                                    AtomEnum::STRING,
                                                    b"KV-Dive Halo",
                                                );
                                                let ring = [
                                                    Rectangle {
                                                        x: 0,
                                                        y: 0,
                                                        width: w_px,
                                                        height: t,
                                                    },
                                                    Rectangle {
                                                        x: 0,
                                                        y: (h_px - t) as i16,
                                                        width: w_px,
                                                        height: t,
                                                    },
                                                    Rectangle {
                                                        x: 0,
                                                        y: t as i16,
                                                        width: t,
                                                        height: h_px - 2 * t,
                                                    },
                                                    Rectangle {
                                                        x: (w_px - t) as i16,
                                                        y: t as i16,
                                                        width: t,
                                                        height: h_px - 2 * t,
                                                    },
                                                ];
                                                let _ = conn.shape_rectangles(
                                                    shape::SO::SET,
                                                    shape::SK::BOUNDING,
                                                    ClipOrdering::UNSORTED,
                                                    hw,
                                                    0,
                                                    0,
                                                    &ring,
                                                );
                                                make_click_through(&conn, hw);
                                                let _ = conn.map_window(hw);
                                                let _ = conn.flush();
                                                let dur_ms = match h.style {
                                                    HaloStyle::Risky => 12_000,
                                                    HaloStyle::Annotate => 3_600,
                                                    HaloStyle::Preview => 500,
                                                    HaloStyle::Click => 260,
                                                };
                                                halo_win = Some((
                                                    hw,
                                                    Instant::now() + Duration::from_millis(dur_ms),
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if should_close {
                            break;
                        }
                        if let Some(ev) = pending_state {
                            cur_accent = state_color(&ev.state);
                            cur_label = ev.label;
                            cur_detail = ev.detail;
                            if active_confirm.is_none() {
                                if let Some((w, gc, _, _)) = hud_win {
                                    paint_hud(
                                        &conn,
                                        w,
                                        gc,
                                        depth,
                                        pill_w,
                                        pill_h,
                                        cur_accent,
                                        &cur_label,
                                        &cur_detail,
                                        None,
                                        &mut painter,
                                        &mut cached_bgra,
                                        true,
                                    );
                                }
                            }
                            tracing::debug!("hud [{}] {}: {}", ev.state, cur_label, cur_detail);
                        }

                        // Tick countdown / timeout on active Confirm gate
                        let mut resolve_confirm_dec: Option<ConfirmDecision> = None;
                        if let Some(ref mut ac) = active_confirm {
                            let now = Instant::now();
                            if now >= ac.deadline {
                                resolve_confirm_dec = Some(ConfirmDecision::TimedOut);
                            } else {
                                let rem = ac.deadline.saturating_duration_since(now).as_secs().saturating_add(1);
                                if rem != ac.last_rem_secs {
                                    ac.last_rem_secs = rem;
                                    if let Some((w, gc, _, _)) = hud_win {
                                        paint_hud(
                                            &conn,
                                            w,
                                            gc,
                                            depth,
                                            pill_w,
                                            pill_h,
                                            0xD94E28,
                                            &ac.action_label,
                                            &ac.detail,
                                            Some(rem),
                                            &mut painter,
                                            &mut cached_bgra,
                                            true,
                                        );
                                    }
                                }
                            }
                        }

                        if let Some((hw, exp)) = halo_win {
                            if Instant::now() >= exp {
                                let _ = conn.destroy_window(hw);
                                let _ = conn.flush();
                                halo_win = None;
                            }
                        }

                        while let Ok(Some(ev)) = conn.poll_for_event() {
                            match ev {
                                Event::KeyPress(kp) => {
                                    if Some(kp.detail) == kc_s {
                                        let _ = crate::safety_linux::cancel_and_release_inputs_now();
                                        let _ = sig_tx.send(HudSignal::Stop);
                                        if active_confirm.is_some() {
                                            resolve_confirm_dec = Some(ConfirmDecision::Stopped);
                                        }
                                    } else if Some(kp.detail) == kc_m {
                                        let _ = sig_tx.send(HudSignal::Mute);
                                    } else if v_grabbed && Some(kp.detail) == kc_v {
                                        let hk = voice_hotkey_mode_bg.load(Ordering::Relaxed);
                                        if hk == 1 {
                                            if last_v_toggle.elapsed() >= Duration::from_millis(260) {
                                                last_v_toggle = Instant::now();
                                                let _ = sig_tx.send(HudSignal::ToggleVoiceSession);
                                            }
                                        } else if hk == 2 {
                                            if let Some(active) =
                                                ptt_tracker.observe_alt_v(hk, true)
                                            {
                                                let _ = sig_tx.send(HudSignal::PttState(active));
                                            }
                                        }
                                    } else if spotlight_mod.is_some() && Some(kp.detail) == kc_space
                                    {
                                        if let Some(ref h) = hub_bg {
                                            h.toggle_spotlight();
                                        }
                                    }
                                }
                                Event::ButtonPress(bp) => {
                                    if active_confirm.is_some() && bp.detail == 1 {
                                        if let Some((w, _, _, _)) = hud_win {
                                            if bp.event == w {
                                                // Physical-origin guard: reject clicks injected during
                                                // KV-Dive's own synthetic input suppression window so
                                                // external MCP callers cannot self-approve Confirm.
                                                let ts = now_ms();
                                                let sup_until = SUPPRESS_TAKEOVER_UNTIL_MS
                                                    .load(Ordering::SeqCst)
                                                    .max(crate::safety_linux::takeover_suppressed_until_ms());
                                                if ts >= sup_until {
                                                    let lx = bp.event_x as i32;
                                                    let ly = bp.event_y as i32;
                                                    if point_in_rect(lx, ly, BTN_CONFIRM) {
                                                        resolve_confirm_dec = Some(ConfirmDecision::Confirmed);
                                                    } else if point_in_rect(lx, ly, BTN_CANCEL) {
                                                        resolve_confirm_dec = Some(ConfirmDecision::Cancelled);
                                                    } else if point_in_rect(lx, ly, BTN_STOP) {
                                                        let _ = crate::safety_linux::cancel_and_release_inputs_now();
                                                        let _ = sig_tx.send(HudSignal::Stop);
                                                        resolve_confirm_dec = Some(ConfirmDecision::Stopped);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                Event::Expose(_) => {
                                    if let Some((w, gc, _, _)) = hud_win {
                                        if let Some(ref ac) = active_confirm {
                                            paint_hud(
                                                &conn,
                                                w,
                                                gc,
                                                depth,
                                                pill_w,
                                                pill_h,
                                                0xD94E28,
                                                &ac.action_label,
                                                &ac.detail,
                                                Some(ac.last_rem_secs),
                                                &mut painter,
                                                &mut cached_bgra,
                                                false,
                                            );
                                        } else {
                                            paint_hud(
                                                &conn,
                                                w,
                                                gc,
                                                depth,
                                                pill_w,
                                                pill_h,
                                                cur_accent,
                                                &cur_label,
                                                &cur_detail,
                                                None,
                                                &mut painter,
                                                &mut cached_bgra,
                                                false,
                                            );
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }

                        // Physical mouse micro-movement, click takeover, double-Escape instant stop,
                        // and passive non-grabbing XQueryKeymap polling for global single-key PTT
                        // (`DIVE_PTT_KEY`, default Right Ctrl) + `Alt+V` PTT release detection.
                        let is_acting_now = acting_bg.load(Ordering::SeqCst);
                        let confirm_open = active_confirm.is_some();
                        let hk_mode_now = voice_hotkey_mode_bg.load(Ordering::Relaxed);
                        if let Some(active) = ptt_tracker.reconcile_mode(hk_mode_now) {
                            let _ = sig_tx.send(HudSignal::PttState(active));
                        }
                        if (is_acting_now || confirm_open) && !was_acting {
                            takeover_det.reset();
                            esc_det.reset();
                        }
                        was_acting = is_acting_now || confirm_open;
                        let need_keymap_poll = is_acting_now
                            || confirm_open
                            || ptt_tracker.is_any_held()
                            || (hk_mode_now != 0 && kc_ptt.is_some());
                        if need_keymap_poll && last_poll.elapsed() >= Duration::from_millis(20) {
                            last_poll = Instant::now();
                            let ts_ms = now_ms();
                            let need_esc = (is_acting_now || confirm_open) && kc_esc.is_some();
                            let need_ptt_km =
                                ptt_tracker.is_any_held() || (hk_mode_now != 0 && kc_ptt.is_some());
                            if need_esc || need_ptt_km {
                                if let Ok(km_c) = conn.query_keymap() {
                                    if let Ok(km) = km_c.reply() {
                                        let key_is_down = |kc: u8| -> bool {
                                            let idx = (kc / 8) as usize;
                                            let bit = kc % 8;
                                            idx < km.keys.len()
                                                && (km.keys[idx] & (1u8 << bit)) != 0
                                        };
                                        if need_esc {
                                            if let Some(esc_kc) = kc_esc {
                                                let esc_down = key_is_down(esc_kc);
                                                if esc_det.observe(ts_ms, esc_down)
                                                    && last_takeover.elapsed()
                                                        >= Duration::from_millis(500)
                                                {
                                                    last_takeover = Instant::now();
                                                    let _ = crate::safety_linux::cancel_and_release_inputs_now();
                                                    let _ = sig_tx.send(HudSignal::Stop);
                                                    if active_confirm.is_some() {
                                                        resolve_confirm_dec =
                                                            Some(ConfirmDecision::Stopped);
                                                    }
                                                }
                                            }
                                        }
                                        if let Some(ptt_kc) = kc_ptt {
                                            let ptt_down = key_is_down(ptt_kc);
                                            if let Some(active) = ptt_tracker
                                                .observe_single_key(hk_mode_now, ptt_down)
                                            {
                                                let _ = sig_tx.send(HudSignal::PttState(active));
                                            }
                                        }
                                        if ptt_tracker.is_alt_v_held() {
                                            let v_still_down =
                                                kc_v.map(key_is_down).unwrap_or(false);
                                            if let Some(active) = ptt_tracker
                                                .observe_alt_v(hk_mode_now, v_still_down)
                                            {
                                                let _ = sig_tx.send(HudSignal::PttState(active));
                                            }
                                        }
                                    }
                                }
                            }
                            if is_acting_now && !confirm_open && takeover && last_takeover.elapsed() >= Duration::from_millis(600) {
                                let sup_until = SUPPRESS_TAKEOVER_UNTIL_MS
                                    .load(Ordering::SeqCst)
                                    .max(crate::safety_linux::takeover_suppressed_until_ms());
                                if let Ok(c) = conn.query_pointer(root) {
                                    if let Ok(rep) = c.reply() {
                                        let pressed = rep.mask.contains(KeyButMask::BUTTON1)
                                            || rep.mask.contains(KeyButMask::BUTTON3)
                                            || rep.mask.contains(KeyButMask::BUTTON4)
                                            || rep.mask.contains(KeyButMask::BUTTON5);
                                        let in_hud = hud_screen_rect_bg
                                            .lock()
                                            .ok()
                                            .map(|r| {
                                                r[2] > r[0]
                                                    && r[3] > r[1]
                                                    && point_in_rect(
                                                        rep.root_x as i32,
                                                        rep.root_y as i32,
                                                        *r,
                                                    )
                                            })
                                            .unwrap_or(false);
                                        if !in_hud
                                            && takeover_det.observe(
                                                ts_ms,
                                                sup_until,
                                                crate::safety_linux::last_synthetic_pointer(),
                                                rep.root_x as i32,
                                                rep.root_y as i32,
                                                pressed,
                                            )
                                        {
                                            last_takeover = Instant::now();
                                            let _ = crate::safety_linux::cancel_and_release_inputs_now();
                                            let _ = sig_tx.send(HudSignal::Takeover);
                                        }
                                    }
                                }
                            }
                        }

                        if let Some(dec) = resolve_confirm_dec {
                            if let Some(mut ac) = active_confirm.take() {
                                set_hud_confirm_active(false);
                                if let Ok(mut g) = confirm_rects_bg.lock() {
                                    *g = None;
                                }
                                if let Some(ref h) = hub_bg {
                                    h.clear_confirm();
                                }
                                if let Some((old, _)) = halo_win.take() {
                                    let _ = conn.destroy_window(old);
                                }
                                if let Some((w, _, _, _)) = hud_win {
                                    let _ = conn.change_window_attributes(
                                        w,
                                        &ChangeWindowAttributesAux::new()
                                            .event_mask(EventMask::EXPOSURE),
                                    );
                                    make_click_through(&conn, w);
                                }
                                let _ = conn.flush();
                                // Deliver the decision BEFORE repainting the HUD so Cancel/Stop/Confirm
                                // ack latency stays under a few milliseconds.
                                if let Some(rtx) = ac.reply.take() {
                                    let _ = rtx.send(dec);
                                }
                                if let Some((w, gc, _, _)) = hud_win {
                                    paint_hud(
                                        &conn,
                                        w,
                                        gc,
                                        depth,
                                        pill_w,
                                        pill_h,
                                        cur_accent,
                                        &cur_label,
                                        &cur_detail,
                                        None,
                                        &mut painter,
                                        &mut cached_bgra,
                                        true,
                                    );
                                }
                            }
                        }

                        let poll_ms = if active_confirm.is_some() {
                            2
                        } else if is_acting_now {
                            4
                        } else {
                            20
                        };
                        std::thread::sleep(Duration::from_millis(poll_ms));
                    }

                    if let Some(mut ac) = active_confirm.take() {
                        set_hud_confirm_active(false);
                        if let Some(rtx) = ac.reply.take() {
                            let _ = rtx.send(ConfirmDecision::Cancelled);
                        }
                    }
                    set_hud_confirm_active(false);
                    set_hud_x11_window(0);
                    update_hud_screen_rect([0, 0, 0, 0]);
                    if let Ok(mut g) = confirm_rects_bg.lock() {
                        *g = None;
                    }
                    drop(painter);
                    if let Some((hw, _)) = halo_win.take() {
                        let _ = conn.destroy_window(hw);
                    }
                    if let Some((w, gc, _, _)) = hud_win.take() {
                        let _ = conn.free_gc(gc);
                        let _ = conn.destroy_window(w);
                    }
                    for kc in [kc_s, kc_m].into_iter().flatten() {
                        for lv in lock_variants {
                            let _ = conn.ungrab_key(kc, root, base_mod | lv);
                        }
                    }
                    if v_grabbed {
                        if let Some(v_kc) = kc_v {
                            for lv in lock_variants {
                                let _ = conn.ungrab_key(v_kc, root, ModMask::M1 | lv);
                            }
                        }
                    }
                    if let (Some(sp_kc), Some(sp_mod)) = (kc_space, spotlight_mod) {
                        for lv in lock_variants {
                            let _ = conn.ungrab_key(sp_kc, root, sp_mod | lv);
                        }
                    }
                    drop(_webkit_proc);
                    if let Some(ref h) = hub_bg {
                        h.shutdown();
                    }
                    let _ = conn.flush();
                });

            Self {
                tx: if spawned.is_ok() { Some(tx) } else { None },
                hub,
                acting,
                voice_hotkey_mode,
                ptt_shortcut,
                headless,
                confirm_rects,
            }
        }

        pub fn update(&self, ev: &HudEvent) {
            if let Some(ref hub) = self.hub {
                hub.update(ev);
            }
            self.acting.store(
                matches!(ev.state.as_str(), "acting" | "thinking"),
                Ordering::SeqCst,
            );
            if let Some(tx) = &self.tx {
                let _ = tx.send(HudCmd::State(ev.clone()));
            }
        }

        pub fn set_audio_level(&self, level: f32) {
            if let Some(ref hub) = self.hub {
                hub.set_audio_level(level);
            }
        }

        pub fn set_kv_metrics(&self, metrics: HudKvMetrics) {
            if let Some(ref hub) = self.hub {
                hub.set_kv_metrics(metrics);
            }
        }

        pub fn set_sound_enabled(&self, enabled: bool) {
            if let Some(ref hub) = self.hub {
                hub.set_sound_enabled(enabled);
            }
        }

        pub fn set_hud_paused(&self, paused: bool) {
            if let Some(ref hub) = self.hub {
                hub.set_hud_paused(paused);
            }
        }

        pub fn set_settings(&self, settings: kv_core::hud_hub::HudSettingsState) {
            if let Some(ref hub) = self.hub {
                hub.set_settings(settings);
            }
        }

        pub fn set_voice_test(&self, state: Option<kv_core::hud_hub::HudVoiceTestState>) {
            if let Some(ref hub) = self.hub {
                hub.set_voice_test(state);
            }
        }

        pub fn set_routines(&self, routines: Vec<kv_core::hud_hub::HudRoutineView>) {
            if let Some(ref hub) = self.hub {
                hub.set_routines(routines);
            }
        }

        pub fn set_undo_snapshots(&self, snapshots: Vec<kv_core::hud_hub::HudUndoSnapshotView>) {
            if let Some(ref hub) = self.hub {
                hub.set_undo_snapshots(snapshots);
            }
        }

        pub fn set_undo_feedback(&self, feedback: Option<kv_core::hud_hub::HudUndoFeedback>) {
            if let Some(ref hub) = self.hub {
                hub.set_undo_feedback(feedback);
            }
        }

        pub fn set_audit_entries(&self, entries: Vec<kv_core::hud_hub::HudAuditEntryView>) {
            if let Some(ref hub) = self.hub {
                hub.set_audit_entries(entries);
            }
        }

        pub fn set_voice_hotkey_mode(&self, mode: &str) {
            let code = match mode.trim().to_ascii_lowercase().as_str() {
                "ptt" => 2,
                "session" | "continuous" | "toggle" => 1,
                _ => 0,
            };
            self.voice_hotkey_mode.store(code, Ordering::SeqCst);
        }

        pub fn set_ptt_mode(&self, enabled: bool) {
            self.set_voice_hotkey_mode(if enabled { "ptt" } else { "off" });
        }

        pub fn ptt_shortcut_label(&self) -> Option<String> {
            self.ptt_shortcut.lock().ok().and_then(|g| g.clone())
        }

        pub fn begin_turn(&self, prompt: &str) {
            if let Some(ref hub) = self.hub {
                hub.begin_turn(prompt);
            }
            self.update(&HudEvent {
                state: "thinking".into(),
                label: "思考中".into(),
                detail: prompt.to_string(),
                sound: false,
                tts: String::new(),
            });
        }

        pub fn push_activity(&self, ev: &ActivityEvent) {
            if let Some(ref hub) = self.hub {
                hub.push_activity(ev);
            }
            let state = match ev.kind {
                ActivityKind::Action => "acting",
                ActivityKind::Done => "ready",
                _ => "thinking",
            };
            self.acting.store(
                matches!(state, "acting" | "thinking"),
                Ordering::SeqCst,
            );
            if let Some(tx) = &self.tx {
                let _ = tx.send(HudCmd::State(HudEvent {
                    state: state.into(),
                    label: if state == "acting" {
                        "操作中".into()
                    } else {
                        "思考中".into()
                    },
                    detail: ev.summary.clone(),
                    sound: false,
                    tts: String::new(),
                }));
            }
        }

        pub fn finish_turn(&self, state: &str, label: &str, reply: &str, elapsed_ms: u64) {
            self.finish_turn_with_artifacts(state, label, reply, elapsed_ms, &[]);
        }

        pub fn finish_turn_with_artifacts(
            &self,
            state: &str,
            label: &str,
            reply: &str,
            elapsed_ms: u64,
            artifacts: &[String],
        ) {
            if let Some(ref hub) = self.hub {
                hub.finish_turn(state, label, reply, elapsed_ms, artifacts);
            }
            let done_label = if elapsed_ms > 0 && label == "已完成" {
                format!("已完成 · {:.2}s", elapsed_ms as f64 / 1000.0)
            } else {
                label.to_string()
            };
            let clean: String = reply
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(140)
                .collect();
            self.acting.store(false, Ordering::SeqCst);
            if let Some(tx) = &self.tx {
                let _ = tx.send(HudCmd::State(HudEvent {
                    state: state.into(),
                    label: done_label,
                    detail: if clean.is_empty() {
                        "等待语音指令…".into()
                    } else {
                        clean
                    },
                    sound: false,
                    tts: String::new(),
                }));
            }
        }

        pub fn emit_halo(&self, halo: &HaloTarget) {
            if let Some(tx) = &self.tx {
                let _ = tx.send(HudCmd::Halo(halo.clone()));
            }
        }

        pub fn set_worker_status(&self, status: Option<WorkerHudStatus>) {
            if let Some(ref hub) = self.hub {
                hub.set_worker_status(status);
            }
        }

        pub fn notify_balloon(&self, _title: &str, _body: &str) {}

        pub fn clear_halo(&self) {
            if let Some(tx) = &self.tx {
                let _ = tx.send(HudCmd::ClearHalo);
            }
        }

        /// Display a non-focus-stealing local `Confirm action?` overlay on the X11 HUD
        /// (only the Confirm / Cancel / Stop pills accept physical clicks) and await decision.
        pub async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision {
            if self.headless {
                return ConfirmDecision::Cancelled;
            }
            let Some(tx) = &self.tx else {
                return ConfirmDecision::Cancelled;
            };
            let timeout_secs = req.timeout_secs.clamp(2, 60);
            let (rtx, rrx) = oneshot::channel();
            if tx
                .send(HudCmd::Confirm {
                    req: req.clone(),
                    reply: rtx,
                })
                .is_err()
            {
                return ConfirmDecision::Cancelled;
            }
            match tokio::time::timeout(Duration::from_secs(timeout_secs + 1), rrx).await {
                Ok(Ok(dec)) => dec,
                _ => ConfirmDecision::TimedOut,
            }
        }

        /// Return current screen-space `[left, top, right, bottom]` rects for
        /// `(Confirm, Cancel, Stop)` while the Confirm overlay is visible.
        pub fn confirm_button_rects_screen(&self) -> Option<ConfirmButtonRects> {
            self.confirm_rects.lock().ok().and_then(|g| *g)
        }

        pub fn close(&self) {
            if let Some(tx) = &self.tx {
                let _ = tx.send(HudCmd::Close);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod stub_hud {
    use super::*;

    #[derive(Clone)]
    pub struct HudHandle;

    impl HudHandle {
        pub fn start(_headless: bool, _takeover: bool, _tx: UnboundedSender<HudSignal>) -> Self {
            Self
        }
        pub fn update(&self, _ev: &HudEvent) {}
        pub fn set_audio_level(&self, _level: f32) {}
        pub fn set_kv_metrics(&self, _metrics: HudKvMetrics) {}
        pub fn set_sound_enabled(&self, _enabled: bool) {}
        pub fn set_hud_paused(&self, _paused: bool) {}
        pub fn set_settings(&self, _settings: kv_core::hud_hub::HudSettingsState) {}
        pub fn set_voice_test(&self, _state: Option<kv_core::hud_hub::HudVoiceTestState>) {}
        pub fn set_routines(&self, _routines: Vec<kv_core::hud_hub::HudRoutineView>) {}
        pub fn set_undo_snapshots(&self, _snapshots: Vec<kv_core::hud_hub::HudUndoSnapshotView>) {}
        pub fn set_undo_feedback(&self, _feedback: Option<kv_core::hud_hub::HudUndoFeedback>) {}
        pub fn set_audit_entries(&self, _entries: Vec<kv_core::hud_hub::HudAuditEntryView>) {}
        pub fn set_voice_hotkey_mode(&self, _mode: &str) {}
        pub fn set_ptt_mode(&self, _enabled: bool) {}
        pub fn ptt_shortcut_label(&self) -> Option<String> {
            None
        }
        pub fn begin_turn(&self, _prompt: &str) {}
        pub fn push_activity(&self, _ev: &ActivityEvent) {}
        pub fn finish_turn(&self, _state: &str, _label: &str, _reply: &str, _elapsed_ms: u64) {}
        pub fn finish_turn_with_artifacts(
            &self,
            _state: &str,
            _label: &str,
            _reply: &str,
            _elapsed_ms: u64,
            _artifacts: &[String],
        ) {
        }
        pub fn set_worker_status(&self, _status: Option<WorkerHudStatus>) {}
        pub fn notify_balloon(&self, _title: &str, _body: &str) {}
        pub fn emit_halo(&self, _halo: &HaloTarget) {}
        pub fn clear_halo(&self) {}
        pub async fn request_confirmation(&self, _req: &ConfirmRequest) -> ConfirmDecision {
            ConfirmDecision::Cancelled
        }
        pub fn confirm_button_rects_screen(&self) -> Option<([i32; 4], [i32; 4], [i32; 4])> {
            None
        }
        pub fn close(&self) {}
    }
}

#[cfg(not(target_os = "linux"))]
pub use stub_hud::HudHandle;
#[cfg(target_os = "linux")]
pub use x11_hud::HudHandle;

#[cfg(test)]
mod ptt_tests {
    use super::*;

    #[test]
    fn resolves_linux_default_and_custom_ptt_keysyms() {
        assert_eq!(resolve_ptt_key_from_str(""), (Some(XK_CONTROL_R), "右Ctrl".into()));
        assert_eq!(resolve_ptt_key_from_str("rctrl"), (Some(XK_CONTROL_R), "右Ctrl".into()));
        assert_eq!(resolve_ptt_key_from_str("  RCTRL "), (Some(XK_CONTROL_R), "右Ctrl".into()));
        assert_eq!(resolve_ptt_key_from_str("ralt"), (Some(XK_ALT_R), "右Alt".into()));
        assert_eq!(resolve_ptt_key_from_str("right-alt"), (Some(XK_ALT_R), "右Alt".into()));
        assert_eq!(resolve_ptt_key_from_str("f2"), (Some(XK_F2), "F2".into()));
        assert_eq!(resolve_ptt_key_from_str("f8"), (Some(XK_F8), "F8".into()));
        assert_eq!(resolve_ptt_key_from_str("f9"), (Some(XK_F9), "F9".into()));
        assert_eq!(resolve_ptt_key_from_str("pause"), (Some(XK_PAUSE), "Pause".into()));
        assert_eq!(resolve_ptt_key_from_str("scroll"), (Some(XK_SCROLL_LOCK), "ScrollLock".into()));
        assert_eq!(resolve_ptt_key_from_str("caps"), (Some(XK_CAPS_LOCK), "CapsLock".into()));
        for off in ["off", "none", "0", "disabled"] {
            assert_eq!(resolve_ptt_key_from_str(off), (None, "未启用".into()));
        }
    }

    #[test]
    fn linux_ptt_tracker_deduplicates_overlapping_keys_and_releases_on_mode_change() {
        let mut tr = LinuxPttTracker::default();
        // Disabled mode ignores Right Ctrl
        assert_eq!(tr.observe_single_key(0, true), None);
        assert!(!tr.is_any_held());

        // Session mode (1): hold Right Ctrl -> emits true, hold steady -> None, release -> false
        assert_eq!(tr.observe_single_key(1, true), Some(true));
        assert_eq!(tr.observe_single_key(1, true), None);
        assert_eq!(tr.observe_single_key(1, false), Some(false));

        // Ptt mode (2): overlap Right Ctrl + Alt+V -> single true, single false when both released
        assert_eq!(tr.observe_single_key(2, true), Some(true));
        assert_eq!(tr.observe_alt_v(2, true), None);
        assert_eq!(tr.observe_single_key(2, false), None);
        assert!(tr.is_alt_v_held());
        assert_eq!(tr.observe_alt_v(2, false), Some(false));
        assert!(!tr.is_any_held());

        // Switching mode 2 -> 1 releases Alt+V PTT but keeps Right Ctrl PTT if held
        assert_eq!(tr.observe_alt_v(2, true), Some(true));
        assert_eq!(tr.reconcile_mode(1), Some(false));
        assert_eq!(tr.observe_single_key(1, true), Some(true));
        assert_eq!(tr.reconcile_mode(1), None);
        assert_eq!(tr.reconcile_mode(0), Some(false));
    }

    #[test]
    fn linux_click_passthrough_guard_refcounts_and_skips_confirm_or_non_overlap() {
        use std::sync::atomic::AtomicU32;
        static TEST_DEPTH: AtomicU32 = AtomicU32::new(0);
        static RESTORE_COUNT: AtomicU32 = AtomicU32::new(0);

        TEST_DEPTH.store(0, Ordering::SeqCst);
        RESTORE_COUNT.store(0, Ordering::SeqCst);
        let mut enter_count = 0u32;

        // Non-overlapping, missing HUD window, or Confirm active -> zero-overhead no-op
        {
            let g1 = begin_click_passthrough_with(
                false,
                true,
                false,
                &TEST_DEPTH,
                || enter_count += 1,
                || {
                    RESTORE_COUNT.fetch_add(1, Ordering::SeqCst);
                },
            );
            let g2 = begin_click_passthrough_with(
                true,
                false,
                false,
                &TEST_DEPTH,
                || enter_count += 1,
                || {
                    RESTORE_COUNT.fetch_add(1, Ordering::SeqCst);
                },
            );
            let g3 = begin_click_passthrough_with(
                true,
                true,
                true,
                &TEST_DEPTH,
                || enter_count += 1,
                || {
                    RESTORE_COUNT.fetch_add(1, Ordering::SeqCst);
                },
            );
            assert!(!g1.is_engaged());
            assert!(!g2.is_engaged());
            assert!(!g3.is_engaged());
        }
        assert_eq!(enter_count, 0);
        assert_eq!(RESTORE_COUNT.load(Ordering::SeqCst), 0);

        // Nested overlapping guards enter once on 0->1 and restore once on 1->0
        {
            let outer = begin_click_passthrough_with(
                true,
                true,
                false,
                &TEST_DEPTH,
                || enter_count += 1,
                || {
                    RESTORE_COUNT.fetch_add(1, Ordering::SeqCst);
                },
            );
            assert!(outer.is_engaged());
            assert_eq!(enter_count, 1);
            assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 1);
            {
                let inner = begin_click_passthrough_with(
                    true,
                    true,
                    false,
                    &TEST_DEPTH,
                    || enter_count += 1,
                    || {
                        RESTORE_COUNT.fetch_add(1, Ordering::SeqCst);
                    },
                );
                assert!(inner.is_engaged());
                assert_eq!(enter_count, 1);
                assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 2);
                drop(inner);
            }
            assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 1);
            assert_eq!(RESTORE_COUNT.load(Ordering::SeqCst), 0);
            drop(outer);
        }
        assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 0);
        assert_eq!(RESTORE_COUNT.load(Ordering::SeqCst), 1);
    }
}

#[cfg(all(test, unix))]
#[test]
fn hud_url_is_delivered_by_pipe_only() {
    // Exercise the same bootstrap as the GTK host, without starting a GUI.
    let url = "http://127.0.0.1:1234/?token=synthetic-hud-test&platform=linux";
    let script = r#"
import os, sys
assert all(url not in arg for arg in sys.argv)
assert all(url not in value for value in os.environ.values())
if os.path.exists('/proc/self/cmdline'):
    with open('/proc/self/cmdline', 'rb') as f:
        assert url.encode() not in f.read()
print(url, end='')
"#;
    let child = spawn_webkit_host(script, url).expect("start HUD pipe probe");
    assert!(child.stdin.is_none());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, url.as_bytes());
    let empty = spawn_webkit_host("sys.exit(0)", "")
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(empty.code(), Some(2));
}
