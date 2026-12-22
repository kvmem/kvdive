use kv_core::types::{HaloTarget, HudEvent};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudSignal {
    Stop,
    Mute,
    Takeover,
}

static SUPPRESS_TAKEOVER_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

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

#[cfg(target_os = "linux")]
mod x11_hud {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};
    use x11rb::connection::Connection;
    use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt};
    use x11rb::protocol::xproto::*;
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as WrapperExt;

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

    enum HudCmd {
        State(HudEvent),
        Halo(HaloTarget),
        Close,
    }

    #[derive(Clone)]
    pub struct HudHandle {
        tx: Option<mpsc::Sender<HudCmd>>,
        acting: Arc<AtomicBool>,
    }

    fn state_color(state: &str) -> u32 {
        match state {
            "ready" => 0x10B981,        // emerald
            "listening" => 0x38BDF8,    // sky
            "preview" => 0x60A5FA,      // blue
            "transcribing" => 0xA78BFA, // violet
            "acting" => 0xF59E0B,       // amber
            "takeover" | "muted" => 0x64748B,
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

    fn draw_pill(conn: &RustConnection, win: Window, gc: Gcontext, w: u16, h: u16, accent: u32) {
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

    impl HudHandle {
        pub fn start(headless: bool, takeover: bool, sig_tx: UnboundedSender<HudSignal>) -> Self {
            let (tx, rx) = mpsc::channel::<HudCmd>();
            let acting = Arc::new(AtomicBool::new(false));
            let acting_bg = acting.clone();

            let spawned = std::thread::Builder::new()
                .name("kv-linux-hud".into())
                .spawn(move || {
                    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
                        while let Ok(cmd) = rx.recv() {
                            if matches!(cmd, HudCmd::Close) {
                                break;
                            }
                        }
                        return;
                    };
                    let screen = &conn.setup().roots[screen_num];
                    let root = screen.root;
                    let sw = screen.width_in_pixels as i32;

                    // Global Alt+Shift+S (Stop) and Alt+Shift+M (Mute) grabs
                    let kc_s = find_keycode(&conn, b's' as u32);
                    let kc_m = find_keycode(&conn, b'm' as u32);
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
                    let _ = conn.flush();

                    // Optional floating override-redirect pill HUD (never steals focus)
                    let pill_w: u16 = 220;
                    let pill_h: u16 = 14;
                    let mut hud_win: Option<(Window, Gcontext)> = None;
                    let mut cur_accent = state_color("ready");
                    if !headless {
                        if let (Ok(win), Ok(gc)) = (conn.generate_id(), conn.generate_id()) {
                            let x = (sw - pill_w as i32 - 16).max(0) as i16;
                            let y = 10i16;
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
                                draw_pill(&conn, win, gc, pill_w, pill_h, cur_accent);
                                hud_win = Some((win, gc));
                            }
                        }
                    }

                    let mut halo_win: Option<(Window, Instant)> = None;
                    let mut last_takeover = Instant::now() - Duration::from_secs(5);
                    let mut last_poll = Instant::now();

                    loop {
                        let mut should_close = false;
                        while let Ok(cmd) = rx.try_recv() {
                            match cmd {
                                HudCmd::Close => {
                                    should_close = true;
                                    break;
                                }
                                HudCmd::State(ev) => {
                                    acting_bg.store(ev.state == "acting", Ordering::SeqCst);
                                    cur_accent = state_color(&ev.state);
                                    if let Some((w, gc)) = hud_win {
                                        draw_pill(&conn, w, gc, pill_w, pill_h, cur_accent);
                                    }
                                    tracing::debug!(
                                        "hud [{}] {}: {}",
                                        ev.state,
                                        ev.label,
                                        ev.detail
                                    );
                                }
                                HudCmd::Halo(h) => {
                                    if !headless {
                                        if let Some((old, _)) = halo_win.take() {
                                            let _ = conn.destroy_window(old);
                                        }
                                        if let Ok(hw) = conn.generate_id() {
                                            let sz = 36u16;
                                            let t = 3u16;
                                            let hx = (h.x - (sz as i32 / 2)).max(0) as i16;
                                            let hy = (h.y - (sz as i32 / 2)).max(0) as i16;
                                            let aux = CreateWindowAux::new()
                                                .override_redirect(1)
                                                .background_pixel(0x10B981);
                                            if conn
                                                .create_window(
                                                    x11rb::COPY_FROM_PARENT as u8,
                                                    hw,
                                                    root,
                                                    hx,
                                                    hy,
                                                    sz,
                                                    sz,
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
                                                        width: sz,
                                                        height: t,
                                                    },
                                                    Rectangle {
                                                        x: 0,
                                                        y: (sz - t) as i16,
                                                        width: sz,
                                                        height: t,
                                                    },
                                                    Rectangle {
                                                        x: 0,
                                                        y: t as i16,
                                                        width: t,
                                                        height: sz - 2 * t,
                                                    },
                                                    Rectangle {
                                                        x: (sz - t) as i16,
                                                        y: t as i16,
                                                        width: t,
                                                        height: sz - 2 * t,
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
                                                halo_win = Some((
                                                    hw,
                                                    Instant::now() + Duration::from_millis(260),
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
                                        let _ = sig_tx.send(HudSignal::Stop);
                                    } else if Some(kp.detail) == kc_m {
                                        let _ = sig_tx.send(HudSignal::Mute);
                                    }
                                }
                                Event::Expose(_) => {
                                    if let Some((w, gc)) = hud_win {
                                        draw_pill(&conn, w, gc, pill_w, pill_h, cur_accent);
                                    }
                                }
                                _ => {}
                            }
                        }

                        // Manual click/scroll takeover detection while acting
                        if takeover
                            && acting_bg.load(Ordering::SeqCst)
                            && last_poll.elapsed() >= Duration::from_millis(45)
                        {
                            last_poll = Instant::now();
                            if now_ms() > SUPPRESS_TAKEOVER_UNTIL_MS.load(Ordering::SeqCst)
                                && last_takeover.elapsed() >= Duration::from_millis(600)
                            {
                                if let Ok(c) = conn.query_pointer(root) {
                                    if let Ok(rep) = c.reply() {
                                        let pressed = rep.mask.contains(KeyButMask::BUTTON1)
                                            || rep.mask.contains(KeyButMask::BUTTON3)
                                            || rep.mask.contains(KeyButMask::BUTTON4)
                                            || rep.mask.contains(KeyButMask::BUTTON5);
                                        if pressed {
                                            last_takeover = Instant::now();
                                            let _ = sig_tx.send(HudSignal::Takeover);
                                        }
                                    }
                                }
                            }
                        }

                        std::thread::sleep(Duration::from_millis(20));
                    }

                    if let Some((hw, _)) = halo_win.take() {
                        let _ = conn.destroy_window(hw);
                    }
                    if let Some((w, gc)) = hud_win.take() {
                        let _ = conn.free_gc(gc);
                        let _ = conn.destroy_window(w);
                    }
                    for kc in [kc_s, kc_m].into_iter().flatten() {
                        for lv in lock_variants {
                            let _ = conn.ungrab_key(kc, root, base_mod | lv);
                        }
                    }
                    let _ = conn.flush();
                });

            Self {
                tx: if spawned.is_ok() { Some(tx) } else { None },
                acting,
            }
        }

        pub fn update(&self, ev: &HudEvent) {
            self.acting.store(ev.state == "acting", Ordering::SeqCst);
            if let Some(tx) = &self.tx {
                let _ = tx.send(HudCmd::State(ev.clone()));
            }
        }

        pub fn emit_halo(&self, halo: &HaloTarget) {
            if let Some(tx) = &self.tx {
                let _ = tx.send(HudCmd::Halo(halo.clone()));
            }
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
        pub fn emit_halo(&self, _halo: &HaloTarget) {}
        pub fn close(&self) {}
    }
}

#[cfg(not(target_os = "linux"))]
pub use stub_hud::HudHandle;
#[cfg(target_os = "linux")]
pub use x11_hud::HudHandle;
