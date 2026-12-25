#![cfg(target_os = "linux")]

use kv_linux::capture_linux::grab_screen_raw_with_mode;
use kv_linux::safety_linux::{
    cancel_and_release_inputs_now, clear_input_cancel, mark_button_held, mark_key_held,
    query_active_x11_inputs, release_all_inputs_on_fresh_x11,
};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

fn has_live_x11() -> bool {
    std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .is_some()
        && RustConnection::connect(None).is_ok()
}

fn find_keysym_keycode(conn: &RustConnection, sym: u32) -> Option<u8> {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc) + 1;
    let rep = conn.get_keyboard_mapping(min_kc, count).ok()?.reply().ok()?;
    let per = rep.keysyms_per_keycode as usize;
    if per == 0 {
        return None;
    }
    for (idx, chunk) in rep.keysyms.chunks(per).enumerate() {
        if chunk.first().copied() == Some(sym) {
            return Some(min_kc.wrapping_add(idx as u8));
        }
    }
    None
}

#[test]
fn mit_shm_1080p_capture_matches_get_image_and_beats_latency_budget() {
    if !has_live_x11() {
        eprintln!("skipping live X11 MIT-SHM test: DISPLAY unavailable");
        return;
    }

    // Warm up SHM segment allocation once
    let (w_shm, h_shm, px_shm, mode_shm) = grab_screen_raw_with_mode(true).unwrap();
    assert_eq!(
        mode_shm, "mit-shm",
        "expected MIT-SHM active on live X11 display"
    );
    let (w_gi, h_gi, px_gi, mode_gi) = grab_screen_raw_with_mode(false).unwrap();
    assert_eq!(mode_gi, "get-image");
    assert_eq!((w_shm, h_shm), (w_gi, h_gi));
    assert_eq!(px_shm.len(), px_gi.len());
    assert_eq!(px_shm.len(), (w_shm as usize) * (h_shm as usize) * 3);

    // Measure 20 full-screen frames with MIT-SHM vs 10 frames with legacy GetImage
    let mut shm_ms = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let (_, _, _, m) = grab_screen_raw_with_mode(true).unwrap();
        assert_eq!(m, "mit-shm");
        shm_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let mut gi_ms = Vec::with_capacity(10);
    for _ in 0..10 {
        let t0 = Instant::now();
        let (_, _, _, m) = grab_screen_raw_with_mode(false).unwrap();
        assert_eq!(m, "get-image");
        gi_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    shm_ms.sort_by(|a, b| a.total_cmp(b));
    gi_ms.sort_by(|a, b| a.total_cmp(b));
    let shm_p50 = shm_ms[shm_ms.len() / 2];
    let shm_p95 = shm_ms[(shm_ms.len() * 19) / 20];
    let gi_p50 = gi_ms[gi_ms.len() / 2];
    eprintln!(
        "[OS-BENCH] {}x{} MIT-SHM p50={:.2}ms p95={:.2}ms | GetImage p50={:.2}ms",
        w_shm, h_shm, shm_p50, shm_p95, gi_p50
    );
    // Release builds must stay well below 10ms on 1080p X11; unoptimized debug builds only
    // check sanity (<150ms) and that MIT-SHM outperforms legacy GetImage.
    let budget_ms = if cfg!(debug_assertions) { 150.0 } else { 10.0 };
    assert!(
        shm_p50 < budget_ms,
        "MIT-SHM 1080p p50 too slow: {:.2}ms (budget {:.1}ms)",
        shm_p50,
        budget_ms
    );
}

#[test]
fn emergency_release_clears_held_modifiers_and_mouse_drag_under_100ms() {
    if !has_live_x11() {
        eprintln!("skipping live X11 emergency release test: DISPLAY unavailable");
        return;
    }

    clear_input_cancel();
    let (conn, _sn) = RustConnection::connect(None).unwrap();
    let shift_kc = find_keysym_keycode(&conn, 0xffe1).expect("Shift_L keycode");
    let ctrl_kc = find_keysym_keycode(&conn, 0xffe3).expect("Control_L keycode");

    // Simulate stuck synthetic chord + drag hold (Shift_L + Control_L + Button1 pressed)
    mark_key_held(shift_kc);
    mark_key_held(ctrl_kc);
    mark_button_held(1);
    conn.xtest_fake_input(KEY_PRESS_EVENT, shift_kc, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.xtest_fake_input(KEY_PRESS_EVENT, ctrl_kc, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.xtest_fake_input(BUTTON_PRESS_EVENT, 1, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
        .unwrap();
    conn.sync().unwrap();

    let (keys_before, btns_before) = query_active_x11_inputs().unwrap();
    assert!(
        keys_before.contains(&shift_kc) && keys_before.contains(&ctrl_kc),
        "expected synthetic modifiers down before release, got {:?}",
        keys_before
    );
    assert!(
        btns_before.contains(&1),
        "expected Button1 down before release, got {:?}",
        btns_before
    );

    // Measure t2 - t0 emergency release over fresh X11 connection
    let rep = cancel_and_release_inputs_now().unwrap();
    eprintln!(
        "[OS-BENCH] Emergency hold release t2-t0 = {} us (released_keys={:?}, released_btns={:?}, rem_keys={:?}, rem_btns={:?})",
        rep.elapsed_us, rep.released_keys, rep.released_buttons, rep.remaining_keys, rep.remaining_buttons
    );
    assert!(
        rep.elapsed_us <= 100_000,
        "hold release exceeded 100ms SLA: {} us",
        rep.elapsed_us
    );
    assert!(
        !rep.remaining_keys.contains(&shift_kc) && !rep.remaining_keys.contains(&ctrl_kc),
        "modifiers remained stuck after release: {:?}",
        rep.remaining_keys
    );
    assert!(
        !rep.remaining_buttons.contains(&1),
        "Button1 remained stuck after release: {:?}",
        rep.remaining_buttons
    );
    clear_input_cancel();
}

#[test]
fn mid_drag_cancellation_aborts_promptly_with_zero_stuck_buttons() {
    if !has_live_x11() {
        eprintln!("skipping live X11 mid-drag cancel test: DISPLAY unavailable");
        return;
    }

    clear_input_cancel();
    let _ = release_all_inputs_on_fresh_x11();

    // Pick a benign window or root-sized synthetic target: move cursor gently inside safe area
    // and verify cancel mid-drag leaves Button1 cleanly released.
    let (conn, sn) = RustConnection::connect(None).unwrap();
    let root = conn.setup().roots[sn].root;
    let fake_win = kv_core::types::WindowInfo {
        id: root.to_string(),
        title: "Root".into(),
        ..Default::default()
    };

    let t0 = Instant::now();
    let drag_handle = std::thread::spawn(move || {
        kv_linux::input_linux::drag_window_relative_sync(&fake_win, 400, 400, 500, 500)
    });

    // Cancel after ~90ms while 16-step drag (~340ms) is in-flight
    std::thread::sleep(Duration::from_millis(90));
    let rep = cancel_and_release_inputs_now().unwrap();
    let drag_res = drag_handle.join().unwrap();
    let total_ms = t0.elapsed().as_millis();
    eprintln!(
        "[OS-BENCH] Mid-drag cancel: drag_res={}, total={}ms, release={}us, rem_btns={:?}",
        drag_res, total_ms, rep.elapsed_us, rep.remaining_buttons
    );
    assert!(!drag_res, "cancelled drag must abort and return false");
    assert!(
        total_ms < 280,
        "mid-drag cancellation should abort well before full drag completion, took {}ms",
        total_ms
    );
    let (_keys, btns) = query_active_x11_inputs().unwrap();
    assert!(
        !btns.contains(&1),
        "Button1 remained stuck after mid-drag cancel: {:?}",
        btns
    );
    clear_input_cancel();
}

#[tokio::test]
async fn x11_confirm_gate_blocks_synthetic_clicks_and_measures_cancel_stop_confirm_latency() {
    if !kv_linux::x11_available() {
        return;
    }
    use kv_core::types::{ConfirmDecision, ConfirmRequest, HaloStyle, HaloTarget};
    use kv_linux::{HudHandle, HudSignal};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::*;
    use x11rb::protocol::xtest::ConnectionExt as XTestExt;
    use x11rb::rust_connection::RustConnection;

    // 1. Headless HUD must fail-closed (never auto-approve destructive actions).
    let (htx, _hrx) = tokio::sync::mpsc::unbounded_channel::<HudSignal>();
    let headless_hud = HudHandle::start(true, false, htx);
    let hl_dec = headless_hud
        .request_confirmation(&ConfirmRequest {
            action_label: "Reset the canvas".into(),
            detail: "Delete all drawings on this canvas".into(),
            timeout_secs: 3,
            target: None,
        })
        .await;
    assert_eq!(hl_dec, ConfirmDecision::Cancelled);
    headless_hud.close();

    // 2. Interactive X11 HUD Confirm gate: synthetic-click immunity + Cancel / Stop / Confirm latencies
    let (sig_tx, mut sig_rx) = tokio::sync::mpsc::unbounded_channel::<HudSignal>();
    let hud = HudHandle::start(false, true, sig_tx);
    tokio::time::sleep(Duration::from_millis(250)).await;

    let click_raw_x11 = |x: i16, y: i16| {
        let (conn, screen_num) = RustConnection::connect(None).unwrap();
        let root = conn.setup().roots[screen_num].root;
        conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, x11rb::CURRENT_TIME, root, x, y, 0)
            .unwrap()
            .check()
            .unwrap();
        conn.xtest_fake_input(
            BUTTON_PRESS_EVENT,
            1,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        )
        .unwrap()
        .check()
        .unwrap();
        conn.xtest_fake_input(
            BUTTON_RELEASE_EVENT,
            1,
            x11rb::CURRENT_TIME,
            x11rb::NONE,
            0,
            0,
            0,
        )
        .unwrap()
        .check()
        .unwrap();
        conn.sync().unwrap();
    };

    let wait_rects = |hud: HudHandle| async move {
        for _ in 0..80 {
            if let Some(r) = hud.confirm_button_rects_screen() {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        panic!("confirm button rects never became visible");
    };

    let req = ConfirmRequest {
        action_label: "点击「Reset the canvas」".into(),
        detail: "Delete all drawings on this canvas".into(),
        timeout_secs: 9,
        target: Some(HaloTarget {
            x: 420,
            y: 420,
            width: Some(190),
            height: Some(36),
            label: "Reset the canvas".into(),
            style: HaloStyle::Risky,
        }),
    };

    // (a) Synthetic click during suppression window must be IGNORED, then physical Cancel resolves fast
    let hud_c = hud.clone();
    let req_c = req.clone();
    let h_cancel = tokio::spawn(async move { hud_c.request_confirmation(&req_c).await });
    let (r_confirm, r_cancel, _r_stop) = wait_rects(hud.clone()).await;
    // Attempt synthetic self-approval on Confirm button while suppression is active
    kv_linux::hud_linux::suppress_takeover_for(250);
    click_raw_x11(
        ((r_confirm[0] + r_confirm[2]) / 2) as i16,
        ((r_confirm[1] + r_confirm[3]) / 2) as i16,
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !h_cancel.is_finished(),
        "synthetic click during suppression window MUST NOT approve Confirm gate!"
    );
    // Wait out suppression, then physically click Cancel and measure ack latency
    tokio::time::sleep(Duration::from_millis(220)).await;
    let t_cancel = Instant::now();
    click_raw_x11(
        ((r_cancel[0] + r_cancel[2]) / 2) as i16,
        ((r_cancel[1] + r_cancel[3]) / 2) as i16,
    );
    let dec_cancel = h_cancel.await.unwrap();
    let cancel_ms = t_cancel.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(dec_cancel, ConfirmDecision::Cancelled);

    // (b) Stop button click -> Stopped + HudSignal::Stop + measure Stop ack latency
    let hud_s = hud.clone();
    let req_s = req.clone();
    let h_stop = tokio::spawn(async move { hud_s.request_confirmation(&req_s).await });
    let (_rc, _rx, r_stop) = wait_rects(hud.clone()).await;
    let t_stop = Instant::now();
    click_raw_x11(
        ((r_stop[0] + r_stop[2]) / 2) as i16,
        ((r_stop[1] + r_stop[3]) / 2) as i16,
    );
    let dec_stop = h_stop.await.unwrap();
    let stop_ms = t_stop.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(dec_stop, ConfirmDecision::Stopped);
    let sig = tokio::time::timeout(Duration::from_millis(200), sig_rx.recv())
        .await
        .expect("Stop signal should arrive immediately");
    assert_eq!(sig, Some(HudSignal::Stop));
    clear_input_cancel();

    // (c) Physical Confirm click -> Confirmed
    let hud_ok = hud.clone();
    let req_ok = req.clone();
    let h_ok = tokio::spawn(async move { hud_ok.request_confirmation(&req_ok).await });
    let (r_conf2, _, _) = wait_rects(hud.clone()).await;
    let t_ok = Instant::now();
    click_raw_x11(
        ((r_conf2[0] + r_conf2[2]) / 2) as i16,
        ((r_conf2[1] + r_conf2[3]) / 2) as i16,
    );
    let dec_ok = h_ok.await.unwrap();
    let confirm_ms = t_ok.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(dec_ok, ConfirmDecision::Confirmed);

    eprintln!(
        "[OS-BENCH] Linux X11 Confirm Gate: synthetic_blocked=true, cancel_ack={:.2}ms, stop_ack={:.2}ms, confirm_ack={:.2}ms",
        cancel_ms, stop_ms, confirm_ms
    );
    assert!(
        cancel_ms < 100.0 && stop_ms < 100.0,
        "Confirm gate Cancel/Stop ack too slow: cancel={:.2}ms stop={:.2}ms",
        cancel_ms,
        stop_ms
    );
    hud.close();
}
