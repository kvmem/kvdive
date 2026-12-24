#![cfg(target_os = "linux")]

use anyhow::{anyhow, Result};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

static INPUT_CANCELLED: AtomicBool = AtomicBool::new(false);
static LAST_SYNTH_X: AtomicI32 = AtomicI32::new(i32::MIN);
static LAST_SYNTH_Y: AtomicI32 = AtomicI32::new(i32::MIN);
static SUPPRESS_TAKEOVER_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static HELD_KEYCODES: OnceLock<Mutex<Vec<u8>>> = OnceLock::new();
static HELD_BUTTONS: OnceLock<Mutex<Vec<u8>>> = OnceLock::new();

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn suppress_takeover_for(duration_ms: u64) {
    SUPPRESS_TAKEOVER_UNTIL_MS.store(now_ms().saturating_add(duration_ms), Ordering::SeqCst);
}

pub fn record_synthetic_pointer(x: i32, y: i32, suppress_ms: u64) {
    LAST_SYNTH_X.store(x, Ordering::SeqCst);
    LAST_SYNTH_Y.store(y, Ordering::SeqCst);
    suppress_takeover_for(suppress_ms);
}

pub fn last_synthetic_pointer() -> Option<(i32, i32)> {
    let x = LAST_SYNTH_X.load(Ordering::SeqCst);
    let y = LAST_SYNTH_Y.load(Ordering::SeqCst);
    if x == i32::MIN || y == i32::MIN {
        None
    } else {
        Some((x, y))
    }
}

pub fn takeover_suppressed_until_ms() -> u64 {
    SUPPRESS_TAKEOVER_UNTIL_MS.load(Ordering::SeqCst)
}

pub fn is_input_cancelled() -> bool {
    INPUT_CANCELLED.load(Ordering::SeqCst)
}

pub fn clear_input_cancel() {
    INPUT_CANCELLED.store(false, Ordering::SeqCst);
}

pub fn mark_key_held(kc: u8) {
    let mut g = HELD_KEYCODES
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !g.contains(&kc) {
        g.push(kc);
    }
}

pub fn mark_key_released(kc: u8) {
    let mut g = HELD_KEYCODES
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.retain(|&k| k != kc);
}

pub fn mark_button_held(btn: u8) {
    let mut g = HELD_BUTTONS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !g.contains(&btn) {
        g.push(btn);
    }
}

pub fn mark_button_released(btn: u8) {
    let mut g = HELD_BUTTONS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    g.retain(|&b| b != btn);
}

/// Immediately set input cancellation and release every held key/mouse button over a dedicated
/// X11 connection (never blocks behind `SHARED_X11` even if another thread is mid-drag).
pub fn cancel_and_release_inputs_now() -> Result<ReleaseReport> {
    INPUT_CANCELLED.store(true, Ordering::SeqCst);
    release_all_inputs_on_fresh_x11()
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ReleaseReport {
    pub elapsed_us: u64,
    pub released_keys: Vec<u8>,
    pub released_buttons: Vec<u8>,
    pub remaining_keys: Vec<u8>,
    pub remaining_buttons: Vec<u8>,
}

fn keymap_is_down(keymap: &[u8; 32], kc: u8) -> bool {
    let idx = (kc / 8) as usize;
    let bit = kc % 8;
    idx < keymap.len() && (keymap[idx] & (1u8 << bit)) != 0
}

fn pressed_keycodes_from_keymap(keymap: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::new();
    for (byte_idx, &b) in keymap.iter().enumerate() {
        if b == 0 {
            continue;
        }
        for bit in 0..8u8 {
            if (b & (1u8 << bit)) != 0 {
                let kc = (byte_idx as u8) * 8 + bit;
                if kc >= 8 {
                    out.push(kc);
                }
            }
        }
    }
    out
}

fn pressed_buttons_from_mask(mask: KeyButMask) -> Vec<u8> {
    let mut out = Vec::new();
    if mask.contains(KeyButMask::BUTTON1) {
        out.push(1);
    }
    if mask.contains(KeyButMask::BUTTON2) {
        out.push(2);
    }
    if mask.contains(KeyButMask::BUTTON3) {
        out.push(3);
    }
    if mask.contains(KeyButMask::BUTTON4) {
        out.push(4);
    }
    if mask.contains(KeyButMask::BUTTON5) {
        out.push(5);
    }
    out
}

fn modifier_keycodes_x11(conn: &RustConnection) -> Vec<u8> {
    // Standard modifier + Escape keysyms: Shift_L/R, Control_L/R, Alt_L/R, Super_L/R, Meta_L/R,
    // ISO_Level3_Shift, Escape.
    const MOD_SYMS: &[u32] = &[
        0xffe1, 0xffe2, 0xffe3, 0xffe4, 0xffe9, 0xffea, 0xffeb, 0xffec, 0xffe7, 0xffe8, 0xfe03,
        0xff1b,
    ];
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc) + 1;
    let Some(reply) = conn
        .get_keyboard_mapping(min_kc, count)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return Vec::new();
    };
    let per = reply.keysyms_per_keycode as usize;
    if per == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (idx, chunk) in reply.keysyms.chunks(per).enumerate() {
        let kc = min_kc.wrapping_add(idx as u8);
        if chunk.iter().take(2).any(|sym| MOD_SYMS.contains(sym)) && !out.contains(&kc) {
            out.push(kc);
        }
    }
    out
}

/// Query live X11 keyboard & mouse button pressed states over a fresh connection.
pub fn query_active_x11_inputs() -> Result<(Vec<u8>, Vec<u8>)> {
    let (conn, screen_num) =
        RustConnection::connect(None).map_err(|e| anyhow!("X11 connect failed: {}", e))?;
    let root = conn.setup().roots[screen_num].root;
    let km = conn.query_keymap()?.reply()?.keys;
    let ptr = conn.query_pointer(root)?.reply()?;
    Ok((
        pressed_keycodes_from_keymap(&km),
        pressed_buttons_from_mask(ptr.mask),
    ))
}

/// Release all tracked synthetic keys/buttons PLUS any currently depressed X11 modifier keys or
/// pointer buttons on a fresh X11 connection (sub-millisecond on local X11).
pub fn release_all_inputs_on_fresh_x11() -> Result<ReleaseReport> {
    let t0 = Instant::now();
    let (conn, screen_num) =
        RustConnection::connect(None).map_err(|e| anyhow!("X11 connect failed: {}", e))?;
    let root = conn.setup().roots[screen_num].root;
    release_all_inputs_on_conn(&conn, root, t0)
}

pub fn release_all_inputs_on_conn(
    conn: &RustConnection,
    root: Window,
    t0: Instant,
) -> Result<ReleaseReport> {
    let tracked_keys: Vec<u8> = {
        let mut g = HELD_KEYCODES
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *g)
    };
    let tracked_btns: Vec<u8> = {
        let mut g = HELD_BUTTONS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *g)
    };

    let km_before = conn.query_keymap()?.reply()?.keys;
    let ptr_before = conn.query_pointer(root)?.reply()?;

    let mut keys_to_release = tracked_keys;
    for kc in modifier_keycodes_x11(conn) {
        if keymap_is_down(&km_before, kc) && !keys_to_release.contains(&kc) {
            keys_to_release.push(kc);
        }
    }
    // Also release any non-modifier keys observed down only if we are releasing from a reaper/crash
    // where tracked_keys was empty — keep tracked + modifier keys minimal during normal cancel so
    // we never fight the user's physical typing.
    let mut btns_to_release = tracked_btns;
    for b in pressed_buttons_from_mask(ptr_before.mask) {
        if !btns_to_release.contains(&b) {
            btns_to_release.push(b);
        }
    }

    for &kc in &keys_to_release {
        let _ = conn.xtest_fake_input(
            KEY_RELEASE_EVENT,
            kc,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        );
    }
    for &btn in &btns_to_release {
        let _ = conn.xtest_fake_input(
            BUTTON_RELEASE_EVENT,
            btn,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        );
    }
    conn.flush()?;
    conn.sync()?;
    let elapsed_us = t0.elapsed().as_micros() as u64;

    let km_after = conn.query_keymap()?.reply()?.keys;
    let ptr_after = conn.query_pointer(root)?.reply()?;
    Ok(ReleaseReport {
        elapsed_us,
        released_keys: keys_to_release,
        released_buttons: btns_to_release,
        remaining_keys: pressed_keycodes_from_keymap(&km_after),
        remaining_buttons: pressed_buttons_from_mask(ptr_after.mask),
    })
}

/// Release EVERY currently pressed key and mouse button on X11 (used by the out-of-process
/// `SIGKILL` input reaper after an abnormal parent death so zero synthetic keys remain stuck).
pub fn reaper_release_everything_x11() -> Result<ReleaseReport> {
    let t0 = Instant::now();
    let (conn, screen_num) =
        RustConnection::connect(None).map_err(|e| anyhow!("X11 connect failed: {}", e))?;
    let root = conn.setup().roots[screen_num].root;
    let km_before = conn.query_keymap()?.reply()?.keys;
    let ptr_before = conn.query_pointer(root)?.reply()?;
    let keys = pressed_keycodes_from_keymap(&km_before);
    let btns = pressed_buttons_from_mask(ptr_before.mask);
    for &kc in &keys {
        let _ = conn.xtest_fake_input(
            KEY_RELEASE_EVENT,
            kc,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        );
    }
    for &btn in &btns {
        let _ = conn.xtest_fake_input(
            BUTTON_RELEASE_EVENT,
            btn,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        );
    }
    conn.flush()?;
    conn.sync()?;
    let elapsed_us = t0.elapsed().as_micros() as u64;
    let km_after = conn.query_keymap()?.reply()?.keys;
    let ptr_after = conn.query_pointer(root)?.reply()?;
    Ok(ReleaseReport {
        elapsed_us,
        released_keys: keys,
        released_buttons: btns,
        remaining_keys: pressed_keycodes_from_keymap(&km_after),
        remaining_buttons: pressed_buttons_from_mask(ptr_after.mask),
    })
}

/// Out-of-process `SIGKILL` (`kill -9`) watchdog guard: holds a pipe open to a tiny child
/// (`kv-dive --input-reaper`). If the parent exits normally, `Drop` sends `"CLEAN"` and the child
/// exits silently. If the parent is killed with `SIGKILL` mid-chord or mid-drag, the Linux kernel
/// closes the pipe instantly and the child releases all stuck X11 keys and mouse buttons in <2 ms.
pub struct InputReaperGuard {
    stdin: Option<ChildStdin>,
    child: Child,
}

impl InputReaperGuard {
    pub fn spawn_current_exe() -> Result<Self> {
        let exe = std::env::current_exe()?;
        Self::spawn_exe(&exe)
    }

    pub fn spawn_exe(exe: &std::path::Path) -> Result<Self> {
        let mut child = Command::new(exe)
            .arg("--input-reaper")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take();
        Ok(Self { stdin, child })
    }
}

impl Drop for InputReaperGuard {
    fn drop(&mut self) {
        if let Some(mut s) = self.stdin.take() {
            let _ = s.write_all(b"CLEAN");
            let _ = s.flush();
        }
        let _ = self.child.wait();
    }
}

/// Entrypoint for `kv-dive --input-reaper`: blocks with 0% CPU on stdin EOF; if parent vanished
/// without writing `"CLEAN"` (i.e. `SIGKILL` or hard crash), releases all stuck X11 inputs.
pub fn run_input_reaper_stdin_loop() -> Result<()> {
    let mut buf = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut buf);
    if buf.as_slice() != b"CLEAN" {
        let _ = reaper_release_everything_x11();
    }
    Ok(())
}

/// Pure state machine for physical mouse micro-movement & button-click takeover detection.
#[derive(Debug, Clone)]
pub struct TakeoverDetector {
    deadzone_px: i32,
    last_obs: Option<(i32, i32)>,
}

impl TakeoverDetector {
    pub fn new(deadzone_px: i32) -> Self {
        Self {
            deadzone_px: deadzone_px.max(4),
            last_obs: None,
        }
    }

    pub fn reset(&mut self) {
        self.last_obs = None;
    }

    /// Observe pointer position `(x, y)` and button state at `now_ms`.
    /// Returns `true` when physical human input exceeded the dead-zone or clicked outside a
    /// synthetic suppression window.
    pub fn observe(
        &mut self,
        now_ms: u64,
        suppressed_until_ms: u64,
        last_synth: Option<(i32, i32)>,
        x: i32,
        y: i32,
        any_button_down: bool,
    ) -> bool {
        if now_ms <= suppressed_until_ms {
            self.last_obs = Some((x, y));
            return false;
        }
        if any_button_down {
            self.last_obs = Some((x, y));
            return true;
        }
        let Some((px, py)) = self.last_obs else {
            self.last_obs = Some((x, y));
            return false;
        };
        self.last_obs = Some((x, y));
        let d_prev_sq = i64::from(x - px).pow(2) + i64::from(y - py).pow(2);
        let dz_sq = i64::from(self.deadzone_px).pow(2);
        if d_prev_sq <= dz_sq {
            return false;
        }
        if let Some((sx, sy)) = last_synth {
            let d_synth_sq = i64::from(x - sx).pow(2) + i64::from(y - sy).pow(2);
            if d_synth_sq <= dz_sq {
                return false;
            }
        }
        true
    }
}

/// Non-intrusive double-Escape stop detector (detects two rising edges of Escape within `window_ms`
/// without grabbing Escape away from foreground applications).
#[derive(Debug, Clone)]
pub struct DoubleEscapeDetector {
    window_ms: u64,
    was_down: bool,
    last_press_ms: Option<u64>,
}

impl DoubleEscapeDetector {
    pub fn new(window_ms: u64) -> Self {
        Self {
            window_ms,
            was_down: false,
            last_press_ms: None,
        }
    }

    pub fn reset(&mut self) {
        self.was_down = false;
        self.last_press_ms = None;
    }

    pub fn observe(&mut self, now_ms: u64, is_down: bool) -> bool {
        let rising = !self.was_down && is_down;
        self.was_down = is_down;
        if !rising {
            return false;
        }
        if let Some(prev) = self.last_press_ms {
            let dt = now_ms.saturating_sub(prev);
            if (20..=self.window_ms).contains(&dt) {
                self.last_press_ms = None;
                return true;
            }
        }
        self.last_press_ms = Some(now_ms);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takeover_detector_suppresses_synthetic_moves_and_catches_physical_micro_moves() {
        let mut det = TakeoverDetector::new(28);
        // Baseline during synthetic click suppression
        assert!(!det.observe(100, 300, Some((500, 500)), 500, 500, false));
        // Synthetic jump while suppressed does not trip takeover
        assert!(!det.observe(250, 300, Some((800, 600)), 800, 600, true));
        // Tiny sub-deadzone jitter after suppression stays quiet
        assert!(!det.observe(400, 300, Some((800, 600)), 812, 610, false));
        // Genuine physical mouse movement >28px immediately triggers takeover
        assert!(det.observe(420, 300, Some((800, 600)), 860, 645, false));
        // Button press outside suppression triggers takeover even with 0px motion
        assert!(det.observe(460, 300, Some((800, 600)), 860, 645, true));
    }

    #[test]
    fn double_escape_detector_triggers_only_on_rapid_double_tap() {
        let mut esc = DoubleEscapeDetector::new(550);
        // Single Escape passes through without stopping
        assert!(!esc.observe(100, true));
        assert!(!esc.observe(140, true)); // held, not rising edge
        assert!(!esc.observe(180, false));
        // Slow second Escape (>550ms) does not stop
        assert!(!esc.observe(800, true));
        assert!(!esc.observe(840, false));
        // Rapid second tap within 550ms immediately triggers Stop
        assert!(esc.observe(1100, true));
        assert!(!esc.observe(1140, false));
        // Next single tap starts fresh window
        assert!(!esc.observe(1200, true));
    }
}
