#![cfg(target_os = "linux")]

//! X11 `XDamage` + `XFixes` event-driven visual settle and persistent shadow-buffer
//! cache for incremental `MIT-SHM` window captures.
//!
//! Uses a dedicated `RustConnection` isolated from `windows_linux::SHARED_X11` so
//! `XDamageNotify` polling never contends with or deadlocks normal X11 requests.
//! Gracefully disables itself when `DIVE_LINUX_NO_DAMAGE=1` or when the X server
//! lacks the `DAMAGE` / `XFIXES` extensions.

use crate::windows_linux::parse_window_id;
use kv_core::types::{
    event_settle_enabled, filter_and_union_dirty_rects, VisualSettleOutcome, WindowInfo,
    EVENT_SETTLE_MIN_DIRTY_AREA,
};
use std::collections::{HashMap, VecDeque};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::damage::{self, ConnectionExt as DamageExt};
use x11rb::protocol::xfixes::ConnectionExt as XFixesExt;
use x11rb::protocol::xproto::{ConnectionExt as XprotoExt, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const MAX_WATCHED_WINDOWS: usize = 16;
const SHADOW_MAX_AGE: Duration = Duration::from_secs(4);
/// Partial dirty-rect readback threshold (40% of window area); larger updates do one full grab.
const PARTIAL_DIRTY_AREA_PCT: u64 = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyState {
    Clean,
    Partial([i32; 4]), // window-local [x1, y1, x2, y2]
    Full,
}

impl DirtyState {
    fn merge_rect(&mut self, rect: [i32; 4]) {
        if rect[2] <= rect[0] || rect[3] <= rect[1] {
            return;
        }
        *self = match *self {
            DirtyState::Clean => DirtyState::Partial(rect),
            DirtyState::Partial(cur) => DirtyState::Partial([
                cur[0].min(rect[0]),
                cur[1].min(rect[1]),
                cur[2].max(rect[2]),
                cur[3].max(rect[3]),
            ]),
            DirtyState::Full => DirtyState::Full,
        };
    }
}

struct DamageSession {
    conn: RustConnection,
    root: Window,
    watched: HashMap<Window, damage::Damage>,
    watch_order: VecDeque<Window>,
    pending_dirty: HashMap<Window, DirtyState>,
    root_dirty_rects: Vec<[i32; 4]>,
    root_dirty_overflow: bool,
    watches: HashMap<u64, (Window, [i32; 4], Instant)>,
}

static DAMAGE_SESSION: OnceLock<Mutex<Option<DamageSession>>> = OnceLock::new();
static DAMAGE_DISABLED: AtomicBool = AtomicBool::new(false);
static NEXT_WATCH_TOKEN: AtomicU64 = AtomicU64::new(1);

pub fn damage_enabled() -> bool {
    !DAMAGE_DISABLED.load(Ordering::Relaxed)
        && std::env::var("DIVE_LINUX_NO_DAMAGE").as_deref() != Ok("1")
}

impl DamageSession {
    fn open() -> Option<Self> {
        let (conn, screen_num) = RustConnection::connect(None).ok()?;
        let root = conn.setup().roots[screen_num].root;
        conn.damage_query_version(1, 1).ok()?.reply().ok()?;
        conn.xfixes_query_version(4, 0).ok()?.reply().ok()?;
        let mut sess = Self {
            conn,
            root,
            watched: HashMap::new(),
            watch_order: VecDeque::new(),
            pending_dirty: HashMap::new(),
            root_dirty_rects: Vec::new(),
            root_dirty_overflow: false,
            watches: HashMap::new(),
        };
        let _ = sess.ensure_watched(root);
        Some(sess)
    }

    fn ensure_watched(&mut self, win: Window) -> bool {
        if self.watched.contains_key(&win) {
            return true;
        }
        // Evict oldest non-root watched window if cap reached.
        while self.watched.len() >= MAX_WATCHED_WINDOWS {
            if let Some(old) = self.watch_order.pop_front() {
                if old == self.root {
                    self.watch_order.push_back(old);
                    break;
                }
                if let Some(dmg) = self.watched.remove(&old) {
                    let _ = self.conn.damage_destroy(dmg);
                }
                self.pending_dirty.remove(&old);
            } else {
                break;
            }
        }
        let Ok(dmg) = self.conn.generate_id() else {
            return false;
        };
        if self
            .conn
            .damage_create(dmg, win, damage::ReportLevel::RAW_RECTANGLES)
            .ok()
            .and_then(|c| c.check().ok())
            .is_none()
        {
            return false;
        }
        self.watched.insert(win, dmg);
        if win != self.root {
            self.watch_order.push_back(win);
        }
        self.pending_dirty.insert(win, DirtyState::Full);
        true
    }

    fn clear_server_damage(&self, win: Window) {
        if let Some(&dmg) = self.watched.get(&win) {
            let _ = self.conn.damage_subtract(dmg, 0u32, 0u32);
        }
    }

    /// Drain all buffered X11 events, accumulating every damage rectangle into per-window
    /// shadow state and optionally returning rects belonging to `filter_win` (or overlapping
    /// `filter_root_rect` on `self.root` so non-composited subwindows like Firefox Gecko are
    /// always detected).
    fn drain_events(
        &mut self,
        filter_win: Option<Window>,
        filter_root_rect: Option<[i32; 4]>,
    ) -> Result<Vec<[i32; 4]>, ()> {
        let mut matched = Vec::new();
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(Event::DamageNotify(ev))) => {
                    let rect = [
                        ev.area.x as i32,
                        ev.area.y as i32,
                        ev.area.x as i32 + ev.area.width as i32,
                        ev.area.y as i32 + ev.area.height as i32,
                    ];
                    if ev.drawable == self.root {
                        if self.root_dirty_rects.len() < 256 {
                            self.root_dirty_rects.push(rect);
                        } else {
                            self.root_dirty_overflow = true;
                        }
                        if let Some(wr) = filter_root_rect {
                            let il = rect[0].max(wr[0]);
                            let it = rect[1].max(wr[1]);
                            let ir = rect[2].min(wr[2]);
                            let ib = rect[3].min(wr[3]);
                            if ir > il && ib > it {
                                matched.push([il - wr[0], it - wr[1], ir - wr[0], ib - wr[1]]);
                            }
                        } else if filter_win == Some(self.root) {
                            matched.push(rect);
                        }
                    } else {
                        self.pending_dirty
                            .entry(ev.drawable)
                            .or_insert(DirtyState::Clean)
                            .merge_rect(rect);
                        if filter_win == Some(ev.drawable) {
                            matched.push(rect);
                        }
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => return Ok(matched),
                Err(_) => return Err(()),
            }
        }
    }

    fn sync_and_drain(
        &mut self,
        filter_win: Option<Window>,
        filter_root_rect: Option<[i32; 4]>,
    ) -> Result<Vec<[i32; 4]>, ()> {
        self.conn
            .get_input_focus()
            .map_err(|_| ())?
            .reply()
            .map_err(|_| ())?;
        self.drain_events(filter_win, filter_root_rect)
    }

    fn take_dirty_for_window(
        &mut self,
        win: Window,
        root_rect: [i32; 4],
        use_composite: bool,
    ) -> DirtyState {
        if !self.ensure_watched(win) {
            return DirtyState::Full;
        }
        if self.sync_and_drain(None, None).is_err() {
            return DirtyState::Full;
        }
        self.clear_server_damage(win);
        let mut state = self
            .pending_dirty
            .insert(win, DirtyState::Clean)
            .unwrap_or(DirtyState::Full);
        if !use_composite {
            if self.root_dirty_overflow {
                state = DirtyState::Full;
            } else {
                let [wl, wt, wr, wb] = root_rect;
                for &rr in &self.root_dirty_rects {
                    let il = rr[0].max(wl);
                    let it = rr[1].max(wt);
                    let ir = rr[2].min(wr);
                    let ib = rr[3].min(wb);
                    if ir > il && ib > it {
                        state.merge_rect([il - wl, it - wt, ir - wl, ib - wt]);
                    }
                }
            }
            self.root_dirty_rects.clear();
            self.root_dirty_overflow = false;
            self.clear_server_damage(self.root);
        } else if self.root_dirty_rects.len() >= 128 || self.root_dirty_overflow {
            self.root_dirty_rects.clear();
            self.root_dirty_overflow = false;
            self.clear_server_damage(self.root);
        }
        state
    }
}

fn with_damage_session<T>(f: impl FnOnce(&mut DamageSession) -> Option<T>) -> Option<T> {
    if !damage_enabled() {
        return None;
    }
    let cell = DAMAGE_SESSION.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().ok()?;
    if guard.is_none() {
        match DamageSession::open() {
            Some(sess) => *guard = Some(sess),
            None => {
                DAMAGE_DISABLED.store(true, Ordering::Relaxed);
                return None;
            }
        }
    }
    let sess = guard.as_mut()?;
    let res = f(sess);
    if res.is_none() && sess.conn.poll_for_event().is_err() {
        // Reconnect lazily on next call if X11 connection broke.
        *guard = None;
    }
    res
}

/// Arm `XDamage` watch on `target` **before** injecting input so fast 3–10 ms paints
/// stay queued in the dedicated X11 event socket until [`wait_for_visual_settle_sync`].
fn parse_target_bounds(target: Option<&WindowInfo>) -> [i32; 4] {
    if let Some(bs) = target.and_then(|w| w.bounds.as_deref()) {
        let nums: Vec<i32> = bs
            .split(',')
            .filter_map(|p| p.trim().parse::<i32>().ok())
            .collect();
        if nums.len() == 4 && nums[2] > nums[0] && nums[3] > nums[1] {
            return [nums[0], nums[1], nums[2], nums[3]];
        }
    }
    [0, 0, i32::MAX / 2, i32::MAX / 2]
}

pub fn begin_visual_watch_sync(target: Option<&WindowInfo>) -> Option<u64> {
    if !event_settle_enabled() || !damage_enabled() {
        return None;
    }
    let parsed_win = target.and_then(|w| parse_window_id(&w.id));
    let root_rect = parse_target_bounds(target);
    with_damage_session(|sess| {
        let win = parsed_win.unwrap_or(sess.root);
        if !sess.ensure_watched(win) {
            return None;
        }
        sess.sync_and_drain(None, None).ok()?;
        let tok = NEXT_WATCH_TOKEN.fetch_add(1, Ordering::Relaxed);
        if sess.watches.len() > 32 {
            sess.watches.clear();
        }
        sess.watches.insert(tok, (win, root_rect, Instant::now()));
        Some(tok)
    })
}

/// Wait for `target` to finish painting using `XDamageNotify` + `libc::poll` (zero busy-wait).
/// All drained damage rects are also merged into the shadow cache so the next capture can use
/// partial `MIT-SHM` dirty-rect readback without missing any pixels.
pub fn wait_for_visual_settle_sync(
    target: Option<&WindowInfo>,
    watch_token: u64,
    quiet_ms: u64,
    max_wait_ms: u64,
    no_change_timeout_ms: u64,
) -> Option<VisualSettleOutcome> {
    if !event_settle_enabled() || !damage_enabled() {
        return None;
    }
    let parsed_win = target.and_then(|w| parse_window_id(&w.id));
    let cell = DAMAGE_SESSION.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().ok()?;
    let sess = guard.as_mut()?;

    let (target_win, target_root_rect, _armed_at) = sess
        .watches
        .remove(&watch_token)
        .unwrap_or_else(|| (parsed_win.unwrap_or(sess.root), parse_target_bounds(target), Instant::now()));
    if !sess.ensure_watched(target_win) {
        return None;
    }

    // Anchor settle deadlines to `wait_start` (immediately AFTER input completes)
    // so multi-step drags/typing never starve the post-input paint-detection window.
    let wait_start = Instant::now();
    let max_deadline = wait_start + Duration::from_millis(max_wait_ms.max(quiet_ms));
    let no_change_deadline = wait_start + Duration::from_millis(no_change_timeout_ms.max(1));
    let quiet_dur = Duration::from_millis(quiet_ms.max(1));
    let fd = sess.conn.stream().as_raw_fd();

    let mut first_change_at: Option<Instant> = None;
    let mut last_change_at: Option<Instant> = None;
    let mut change_events: u32 = 0;

    let clip = [0, 0, i32::MAX / 2, i32::MAX / 2];

    loop {
        let Ok(rects) = sess.drain_events(Some(target_win), Some(target_root_rect)) else {
            *guard = None;
            return None;
        };
        if !rects.is_empty()
            && filter_and_union_dirty_rects(&rects, clip, None, EVENT_SETTLE_MIN_DIRTY_AREA)
                .is_some()
        {
            let now = Instant::now();
            if first_change_at.is_none() {
                first_change_at = Some(now);
            }
            last_change_at = Some(now);
            change_events = change_events.saturating_add(1);
        }

        let now = Instant::now();
        let next_deadline = match (first_change_at, last_change_at) {
            (Some(t_first), Some(t_last)) => {
                if now >= max_deadline {
                    tracing::debug!(target: "kv_linux::damage", target_win, elapsed_ms = now.saturating_duration_since(wait_start).as_millis() as u64, change_events, "XDamage settle=Capped");
                    return Some(VisualSettleOutcome::Capped {
                        first_change_ms: t_first.saturating_duration_since(wait_start).as_millis() as u64,
                        elapsed_ms: now.saturating_duration_since(wait_start).as_millis() as u64,
                        change_events,
                    });
                }
                let quiet_done = t_last + quiet_dur;
                if now >= quiet_done {
                    tracing::debug!(target: "kv_linux::damage", target_win, first_change_ms = t_first.saturating_duration_since(wait_start).as_millis() as u64, settled_ms = now.saturating_duration_since(wait_start).as_millis() as u64, change_events, "XDamage settle=Settled");
                    return Some(VisualSettleOutcome::Settled {
                        first_change_ms: t_first.saturating_duration_since(wait_start).as_millis() as u64,
                        settled_ms: now.saturating_duration_since(wait_start).as_millis() as u64,
                        change_events,
                    });
                }
                quiet_done.min(max_deadline)
            }
            _ => {
                if now >= no_change_deadline {
                    tracing::debug!(target: "kv_linux::damage", target_win, elapsed_ms = now.saturating_duration_since(wait_start).as_millis() as u64, root_dirty = sess.root_dirty_rects.len(), "XDamage settle=NoChange");
                    return Some(VisualSettleOutcome::NoChange {
                        elapsed_ms: now.saturating_duration_since(wait_start).as_millis() as u64,
                    });
                }
                no_change_deadline
            }
        };

        let rem_ms = next_deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, 50) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let _ = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
    }
}

/// Persistent raw 32-bpp shadow framebuffer for one window, updated incrementally via
/// `XDamage` dirty bounding boxes and `MIT-SHM` partial grabs.
pub struct ShadowFrame {
    win: Window,
    root_rect: [i32; 4],
    width: u32,
    height: u32,
    use_composite: bool,
    masks: (u32, u32, u32),
    raw_bgra: Vec<u8>,
    updated_at: Instant,
    cached_rgb: Option<(u32, u32, u32, Vec<u8>)>, // (max_edge, w, h, rgb)
    cached_gray: Option<(u32, u32, u32, Vec<u8>)>, // (max_edge, w, h, gray)
}

static SHADOW_FRAME: OnceLock<Mutex<Option<ShadowFrame>>> = OnceLock::new();

pub fn invalidate_shadow_cache() {
    if let Some(cell) = SHADOW_FRAME.get() {
        if let Ok(mut g) = cell.lock() {
            *g = None;
        }
    }
}

/// Execute `consume` against an up-to-date raw 32-bpp shadow framebuffer for `win`.
///
/// Lock order is strictly `SHADOW_FRAME -> DAMAGE_SESSION` (released before calling
/// `grab_subrect`, which acquires `SHARED_X11`) so deadlocks are structurally impossible.
#[allow(clippy::too_many_arguments)]
pub fn with_window_shadow_bgra<T, G, C>(
    win: Window,
    root_rect: [i32; 4],
    use_composite: bool,
    masks: (u32, u32, u32),
    mut grab_subrect: G,
    consume: C,
) -> Option<T>
where
    G: FnMut(i32, i32, i32, i32) -> Option<Vec<u8>>,
    C: FnOnce(&mut ShadowFrame, bool) -> T,
{
    if !damage_enabled() {
        return None;
    }
    let w = (root_rect[2] - root_rect[0]).max(0) as u32;
    let h = (root_rect[3] - root_rect[1]).max(0) as u32;
    if w == 0 || h == 0 {
        return None;
    }
    let expected_bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;

    let cell = SHADOW_FRAME.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().ok()?;

    let dirty = with_damage_session(|sess| {
        Some(sess.take_dirty_for_window(win, root_rect, use_composite))
    })?;

    let matches_existing = guard.as_ref().is_some_and(|sf| {
        sf.win == win
            && sf.root_rect == root_rect
            && sf.width == w
            && sf.height == h
            && sf.use_composite == use_composite
            && sf.masks == masks
            && sf.raw_bgra.len() == expected_bytes
            && sf.updated_at.elapsed() <= SHADOW_MAX_AGE
    });

    if matches_existing {
        let sf = guard.as_mut()?;
        match dirty {
            DirtyState::Clean => {
                return Some(consume(sf, false));
            }
            DirtyState::Partial([x1, y1, x2, y2]) => {
                let cx1 = x1.clamp(0, w as i32);
                let cy1 = y1.clamp(0, h as i32);
                let cx2 = x2.clamp(cx1, w as i32);
                let cy2 = y2.clamp(cy1, h as i32);
                let dw = (cx2 - cx1) as u64;
                let dh = (cy2 - cy1) as u64;
                let total_px = (w as u64) * (h as u64);
                if dw == 0 || dh == 0 {
                    return Some(consume(sf, false));
                }
                if dw * dh * 100 <= total_px * PARTIAL_DIRTY_AREA_PCT {
                    if let Some(patch) = grab_subrect(cx1, cy1, dw as i32, dh as i32) {
                        let patch_stride = (dw as usize) * 4;
                        let dst_stride = (w as usize) * 4;
                        if patch.len() >= patch_stride * (dh as usize) {
                            for row in 0..(dh as usize) {
                                let dst_off =
                                    ((cy1 as usize) + row) * dst_stride + (cx1 as usize) * 4;
                                let src_off = row * patch_stride;
                                sf.raw_bgra[dst_off..dst_off + patch_stride]
                                    .copy_from_slice(&patch[src_off..src_off + patch_stride]);
                            }
                            sf.updated_at = Instant::now();
                            sf.cached_rgb = None;
                            sf.cached_gray = None;
                            return Some(consume(sf, true));
                        }
                    }
                }
            }
            DirtyState::Full => {}
        }
    }

    // Full shadow refresh
    let full = grab_subrect(0, 0, w as i32, h as i32)?;
    if full.len() < expected_bytes {
        return None;
    }
    let mut raw_bgra = full;
    raw_bgra.truncate(expected_bytes);
    *guard = Some(ShadowFrame {
        win,
        root_rect,
        width: w,
        height: h,
        use_composite,
        masks,
        raw_bgra,
        updated_at: Instant::now(),
        cached_rgb: None,
        cached_gray: None,
    });
    let sf = guard.as_mut()?;
    Some(consume(sf, true))
}

/// Helper to read or populate the cached resized RGB buffer on [`ShadowFrame`].
pub fn shadow_get_or_build_rgb<F>(
    sf: &mut ShadowFrame,
    max_edge: u32,
    build: F,
) -> Option<(u32, u32, Vec<u8>)>
where
    F: FnOnce(&[u8], u32, u32, (u32, u32, u32), u32) -> Option<(u32, u32, Vec<u8>)>,
{
    if let Some((me, rw, rh, ref buf)) = sf.cached_rgb {
        if me == max_edge {
            return Some((rw, rh, buf.clone()));
        }
    }
    let built = build(&sf.raw_bgra, sf.width, sf.height, sf.masks, max_edge)?;
    sf.cached_rgb = Some((max_edge, built.0, built.1, built.2.clone()));
    Some(built)
}

/// Helper to read or populate the cached downscaled BT.601 grayscale buffer on [`ShadowFrame`].
pub fn shadow_get_or_build_gray<F>(
    sf: &mut ShadowFrame,
    max_edge: u32,
    build: F,
) -> Option<(u32, u32, Vec<u8>)>
where
    F: FnOnce(&[u8], u32, u32, (u32, u32, u32), u32) -> Option<(u32, u32, Vec<u8>)>,
{
    if let Some((me, gw, gh, ref buf)) = sf.cached_gray {
        if me == max_edge {
            return Some((gw, gh, buf.clone()));
        }
    }
    let built = build(&sf.raw_bgra, sf.width, sf.height, sf.masks, max_edge)?;
    sf.cached_gray = Some((max_edge, built.0, built.1, built.2.clone()));
    Some(built)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_state_merges_rectangles_and_preserves_full() {
        let mut st = DirtyState::Clean;
        st.merge_rect([10, 20, 50, 60]);
        assert_eq!(st, DirtyState::Partial([10, 20, 50, 60]));
        st.merge_rect([40, 10, 90, 80]);
        assert_eq!(st, DirtyState::Partial([10, 10, 90, 80]));
        st = DirtyState::Full;
        st.merge_rect([1, 1, 2, 2]);
        assert_eq!(st, DirtyState::Full);
    }
}
