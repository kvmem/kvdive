#![cfg(target_os = "linux")]

use crate::windows_linux::{
    collect_client_windows, focus_window_x11, is_protected_title, parse_window_id,
    window_rect_root, window_states, window_title, window_types, with_x11,
};
use anyhow::{anyhow, Result};
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{crop_imm, FilterType};
use image::RgbImage;
use kv_core::types::{CropCapture, OverlayWindow, Rect, ScreenCapture, WindowInfo};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

struct CachedScreen {
    captured_at: Instant,
    sw: i32,
    sh: i32,
    img: RgbImage,
}

static LAST_FULL_SCREEN: OnceLock<Mutex<Option<CachedScreen>>> = OnceLock::new();

fn mask_shift(mask: u32) -> u32 {
    if mask == 0 {
        0
    } else {
        mask.trailing_zeros()
    }
}

fn find_root_rgb_masks(conn: &RustConnection, screen_num: usize) -> (u32, u32, u32) {
    let screen = &conn.setup().roots[screen_num];
    let root_visual = screen.root_visual;
    for depth in &screen.allowed_depths {
        for vis in &depth.visuals {
            if vis.visual_id == root_visual {
                return (vis.red_mask, vis.green_mask, vis.blue_mask);
            }
        }
    }
    (0x00ff0000, 0x0000ff00, 0x000000ff)
}

fn grab_region_rgb(
    conn: &RustConnection,
    screen_num: usize,
    root: Window,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> Result<RgbImage> {
    if w <= 0 || h <= 0 {
        return Err(anyhow!("Invalid X11 capture region {}x{}", w, h));
    }
    let reply = conn
        .get_image(
            x11rb::protocol::xproto::ImageFormat::Z_PIXMAP,
            root,
            x as i16,
            y as i16,
            w as u16,
            h as u16,
            !0u32,
        )?
        .reply()?;
    let (rm, gm, bm) = find_root_rgb_masks(conn, screen_num);
    let (rs, gs, bs) = (mask_shift(rm), mask_shift(gm), mask_shift(bm));
    let expected_4 = (w as usize) * (h as usize) * 4;
    let expected_3 = (w as usize) * (h as usize) * 3;
    let mut rgb = Vec::with_capacity(expected_3);
    #[allow(clippy::chunks_exact_to_as_chunks)]
    if reply.data.len() >= expected_4 {
        for px in reply.data[..expected_4].chunks_exact(4) {
            let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
            rgb.push(((v & rm) >> rs) as u8);
            rgb.push(((v & gm) >> gs) as u8);
            rgb.push(((v & bm) >> bs) as u8);
        }
    } else if reply.data.len() >= expected_3 {
        for px in reply.data[..expected_3].chunks_exact(3) {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
    } else {
        return Err(anyhow!(
            "Unexpected X11 GetImage byte count {} for {}x{}",
            reply.data.len(),
            w,
            h
        ));
    }
    RgbImage::from_raw(w as u32, h as u32, rgb).ok_or_else(|| anyhow!("Failed to build RgbImage"))
}

#[allow(clippy::too_many_arguments)]
pub fn sample_region_luma(
    conn: &RustConnection,
    screen_num: usize,
    root: Window,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    gw: u32,
    gh: u32,
) -> Option<Vec<u8>> {
    let img = grab_region_rgb(conn, screen_num, root, x, y, w, h).ok()?;
    let small = image::imageops::resize(&img, gw, gh, FilterType::Triangle);
    let mut out = Vec::with_capacity((gw * gh) as usize);
    for p in small.pixels() {
        let luma = ((77u32 * p[0] as u32 + 150u32 * p[1] as u32 + 29u32 * p[2] as u32) >> 8) as u8;
        out.push(luma);
    }
    Some(out)
}

pub fn capture_grid_48x32_b64(
    conn: &RustConnection,
    screen_num: usize,
    root: Window,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> Option<String> {
    let luma = sample_region_luma(conn, screen_num, root, x, y, w, h, 48, 32)?;
    Some(base64::engine::general_purpose::STANDARD.encode(luma))
}

fn encode_jpeg_data_url(img: RgbImage, max_edge: u32, quality: u8) -> Result<String> {
    let (w, h) = img.dimensions();
    let final_img = if max_edge > 0 && w.max(h) > max_edge {
        let scale = max_edge as f64 / w.max(h) as f64;
        let nw = ((w as f64 * scale).round() as u32).max(1);
        let nh = ((h as f64 * scale).round() as u32).max(1);
        image::imageops::resize(&img, nw, nh, FilterType::Triangle)
    } else {
        img
    };
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode_image(&final_img)?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    ))
}

pub fn capture_window_sync(target: &WindowInfo, max_edge: u32) -> Result<String> {
    let win = parse_window_id(&target.id).ok_or_else(|| anyhow!("Invalid X11 window id"))?;
    let img = with_x11(|conn, screen_num, root, sw, sh, atoms| {
        let _ = focus_window_x11(conn, atoms, root, win);
        let r =
            window_rect_root(conn, root, win).ok_or_else(|| anyhow!("Window geometry failed"))?;
        let l = r.left.max(0);
        let t = r.top.max(0);
        let rr = r.right.min(sw);
        let bb = r.bottom.min(sh);
        grab_region_rgb(conn, screen_num, root, l, t, rr - l, bb - t)
    })?;
    encode_jpeg_data_url(img, max_edge, 85)
}

pub fn capture_window_region_sync(
    target: &WindowInfo,
    region_norm: [i32; 4],
    max_edge: u32,
) -> Result<String> {
    let win = parse_window_id(&target.id).ok_or_else(|| anyhow!("Invalid X11 window id"))?;
    let img = with_x11(|conn, screen_num, root, sw, sh, atoms| {
        let _ = focus_window_x11(conn, atoms, root, win);
        let r =
            window_rect_root(conn, root, win).ok_or_else(|| anyhow!("Window geometry failed"))?;
        let l = r.left.max(0);
        let t = r.top.max(0);
        let rr = r.right.min(sw);
        let bb = r.bottom.min(sh);
        let ww = (rr - l).max(1) as f64;
        let wh = (bb - t).max(1) as f64;
        let rx1 = region_norm[0].clamp(0, 980);
        let ry1 = region_norm[1].clamp(0, 980);
        let rx2 = region_norm[2].clamp(rx1 + 20, 1000);
        let ry2 = region_norm[3].clamp(ry1 + 20, 1000);
        let cl = (l + (ww * rx1 as f64 / 1000.0).floor() as i32).clamp(0, sw - 1);
        let ct = (t + (wh * ry1 as f64 / 1000.0).floor() as i32).clamp(0, sh - 1);
        let cr = (l + (ww * rx2 as f64 / 1000.0).ceil() as i32).clamp(cl + 16, sw);
        let cb = (t + (wh * ry2 as f64 / 1000.0).ceil() as i32).clamp(ct + 16, sh);
        grab_region_rgb(conn, screen_num, root, cl, ct, cr - cl, cb - ct)
    })?;
    encode_jpeg_data_url(img, max_edge, 90)
}

pub fn capture_screen_sync(max_edge: u32) -> Result<ScreenCapture> {
    let (sw, sh, img, protected, overlays) = with_x11(|conn, screen_num, root, sw, sh, atoms| {
        let img = grab_region_rgb(conn, screen_num, root, 0, 0, sw, sh)?;
        let mut protected = Vec::new();
        let mut overlays = Vec::new();
        for w in collect_client_windows(conn, atoms, root) {
            let title = window_title(conn, atoms, w);
            let Some(r) = window_rect_root(conn, root, w) else {
                continue;
            };
            if is_protected_title(&title) {
                protected.push([r.left, r.top, r.right, r.bottom]);
                continue;
            }
            let states = window_states(conn, atoms, w);
            let types = window_types(conn, atoms, w);
            let is_non_popup_shell = types.iter().any(|t| {
                *t == atoms.net_wm_window_type_desktop
                    || *t == atoms.net_wm_window_type_dock
                    || *t == atoms.net_wm_window_type_toolbar
                    || *t == atoms.net_wm_window_type_menu
                    || *t == atoms.net_wm_window_type_dropdown_menu
                    || *t == atoms.net_wm_window_type_popup_menu
                    || *t == atoms.net_wm_window_type_tooltip
                    || *t == atoms.net_wm_window_type_splash
            }) || (states.contains(&atoms.net_wm_state_skip_taskbar)
                && title.trim().is_empty());
            if is_non_popup_shell
                && states.contains(&atoms.net_wm_state_above)
                && !states.contains(&atoms.net_wm_state_hidden)
                && r.width() >= 40
                && r.height() >= 30
                && r.width() < (sw * 3) / 4
                && r.height() < (sh * 3) / 4
            {
                // Protect small always-on-top system/remote-desktop control bars from accidental
                // desktop_overlay clicks (e.g. clicking a session Disconnect button when no ad exists).
                protected.push([r.left, r.top, r.right, r.bottom]);
            } else if !is_non_popup_shell
                && states.contains(&atoms.net_wm_state_above)
                && !states.contains(&atoms.net_wm_state_hidden)
                && r.width() >= 40
                && r.height() >= 30
            {
                overlays.push(OverlayWindow {
                    id: w.to_string(),
                    title,
                    bounds: [r.left, r.top, r.right, r.bottom],
                });
            }
        }
        Ok((sw, sh, img, protected, overlays))
    })?;
    // Cache the native-resolution full-screen capture briefly so an immediate
    // coarse -> refine `crop_screen_sync` reuses in-memory pixels with zero X11 grab.
    {
        let cache = LAST_FULL_SCREEN.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = cache.lock() {
            *guard = Some(CachedScreen {
                captured_at: Instant::now(),
                sw,
                sh,
                img: img.clone(),
            });
        }
    }
    let image_data_url = encode_jpeg_data_url(img, max_edge, 85)?;
    Ok(ScreenCapture {
        screen: Rect {
            left: 0,
            top: 0,
            right: sw,
            bottom: sh,
        },
        protected,
        overlays,
        image_data_url,
    })
}

pub fn crop_screen_sync(x: i32, y: i32, size: u32) -> Result<CropCapture> {
    let sz = (size as i32).max(64);
    let half = sz / 2;
    let cached_crop = {
        let cache = LAST_FULL_SCREEN.get_or_init(|| Mutex::new(None));
        cache.lock().ok().and_then(|guard| {
            let cs = guard.as_ref()?;
            if cs.captured_at.elapsed() > Duration::from_millis(150) {
                return None;
            }
            let cl = (x - half).min(cs.sw - sz).max(0);
            let ct = (y - half).min(cs.sh - sz).max(0);
            let cw = sz.min(cs.sw - cl).max(1);
            let ch = sz.min(cs.sh - ct).max(1);
            let sub = crop_imm(&cs.img, cl as u32, ct as u32, cw as u32, ch as u32).to_image();
            Some(([cl, ct, cl + cw, ct + ch], sub))
        })
    };
    let (crop_bounds, img) = if let Some(pair) = cached_crop {
        pair
    } else {
        with_x11(|conn, screen_num, root, sw, sh, _atoms| {
            let cl = (x - half).min(sw - sz).max(0);
            let ct = (y - half).min(sh - sz).max(0);
            let cw = sz.min(sw - cl);
            let ch = sz.min(sh - ct);
            let sub = grab_region_rgb(conn, screen_num, root, cl, ct, cw, ch)?;
            Ok(([cl, ct, cl + cw, ct + ch], sub))
        })?
    };
    let image_data_url = encode_jpeg_data_url(img, 0, 92)?;
    Ok(CropCapture {
        crop_bounds,
        image_data_url,
    })
}
