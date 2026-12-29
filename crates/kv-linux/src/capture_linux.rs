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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::composite::ConnectionExt as CompositeExt;
use x11rb::protocol::shm::{self, ConnectionExt as ShmExt};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

struct ShmCaptureBuf {
    conn_id: usize,
    seg: shm::Seg,
    ptr: *mut u8,
    cap: usize,
}

// Safety: ShmCaptureBuf is strictly guarded by a global Mutex and only read/written
// synchronously while holding that lock.
unsafe impl Send for ShmCaptureBuf {}

impl Drop for ShmCaptureBuf {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                let _ = libc::shmdt(self.ptr as *const libc::c_void);
            }
            self.ptr = std::ptr::null_mut();
        }
    }
}

static SHM_BUF: OnceLock<Mutex<Option<ShmCaptureBuf>>> = OnceLock::new();
static SHM_DISABLED: AtomicBool = AtomicBool::new(false);

fn ensure_shm_buf<'a>(
    guard: &'a mut Option<ShmCaptureBuf>,
    conn: &RustConnection,
    needed_bytes: usize,
) -> Option<&'a ShmCaptureBuf> {
    if SHM_DISABLED.load(Ordering::Relaxed)
        || std::env::var("DIVE_X11_NO_SHM").as_deref() == Ok("1")
    {
        return None;
    }
    let conn_id = conn as *const RustConnection as usize;
    let needs_realloc = match guard.as_ref() {
        Some(b) => b.conn_id != conn_id || b.cap < needed_bytes,
        None => true,
    };
    if needs_realloc {
        if let Some(old) = guard.take() {
            if old.conn_id == conn_id {
                let _ = conn.shm_detach(old.seg);
                let _ = conn.flush();
            }
            drop(old);
        }
        // Verify MIT-SHM extension once per connection/allocation.
        if conn
            .shm_query_version()
            .ok()
            .and_then(|c| c.reply().ok())
            .is_none()
        {
            SHM_DISABLED.store(true, Ordering::Relaxed);
            return None;
        }
        let cap = needed_bytes.max(1920 * 1080 * 4);
        let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, cap, libc::IPC_CREAT | 0o600) };
        if shmid < 0 {
            SHM_DISABLED.store(true, Ordering::Relaxed);
            return None;
        }
        let raw_ptr = unsafe { libc::shmat(shmid, std::ptr::null(), 0) };
        if raw_ptr == (-1isize as *mut libc::c_void) || raw_ptr.is_null() {
            unsafe {
                let _ = libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
            }
            SHM_DISABLED.store(true, Ordering::Relaxed);
            return None;
        }
        let Ok(seg) = conn.generate_id() else {
            unsafe {
                let _ = libc::shmdt(raw_ptr);
                let _ = libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
            }
            return None;
        };
        let attached = conn
            .shm_attach(seg, shmid as u32, false)
            .ok()
            .and_then(|c| c.check().ok())
            .is_some();
        // Immediately mark segment IPC_RMID after X server attaches so Linux kernel
        // auto-reclaims it on normal exit OR SIGKILL (zero SysV SHM leaks ever).
        unsafe {
            let _ = libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
        }
        if !attached {
            unsafe {
                let _ = libc::shmdt(raw_ptr);
            }
            SHM_DISABLED.store(true, Ordering::Relaxed);
            return None;
        }
        *guard = Some(ShmCaptureBuf {
            conn_id,
            seg,
            ptr: raw_ptr as *mut u8,
            cap,
        });
    }
    guard.as_ref()
}

fn unpack_x11_pixels_to_rgb(
    conn: &RustConnection,
    screen_num: usize,
    data: &[u8],
    w: i32,
    h: i32,
) -> Result<RgbImage> {
    let (rm, gm, bm) = find_root_rgb_masks(conn, screen_num);
    let expected_4 = (w as usize) * (h as usize) * 4;
    let expected_3 = (w as usize) * (h as usize) * 3;
    let mut rgb = vec![0u8; expected_3];
    #[allow(clippy::chunks_exact_to_as_chunks)]
    if data.len() >= expected_4 {
        if rm == 0x00ff_0000 && gm == 0x0000_ff00 && bm == 0x0000_00ff {
            // Fast auto-vectorizable path for standard 32bpp little-endian X11 BGRX/BGRA framebuffers.
            for (dst, px) in rgb
                .chunks_exact_mut(3)
                .zip(data[..expected_4].chunks_exact(4))
            {
                dst[0] = px[2];
                dst[1] = px[1];
                dst[2] = px[0];
            }
        } else {
            let (rs, gs, bs) = (mask_shift(rm), mask_shift(gm), mask_shift(bm));
            for (dst, px) in rgb
                .chunks_exact_mut(3)
                .zip(data[..expected_4].chunks_exact(4))
            {
                let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                dst[0] = ((v & rm) >> rs) as u8;
                dst[1] = ((v & gm) >> gs) as u8;
                dst[2] = ((v & bm) >> bs) as u8;
            }
        }
    } else if data.len() >= expected_3 {
        for (dst, px) in rgb
            .chunks_exact_mut(3)
            .zip(data[..expected_3].chunks_exact(3))
        {
            dst[0] = px[2];
            dst[1] = px[1];
            dst[2] = px[0];
        }
    } else {
        return Err(anyhow!(
            "Unexpected X11 capture byte count {} for {}x{}",
            data.len(),
            w,
            h
        ));
    }
    RgbImage::from_raw(w as u32, h as u32, rgb).ok_or_else(|| anyhow!("Failed to build RgbImage"))
}

fn grab_region_rgb_shm(
    conn: &RustConnection,
    screen_num: usize,
    root: Window,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> Option<RgbImage> {
    let needed = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let cell = SHM_BUF.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().ok()?;
    let buf = ensure_shm_buf(&mut guard, conn, needed)?;
    let rep = conn
        .shm_get_image(
            root,
            x as i16,
            y as i16,
            w as u16,
            h as u16,
            !0u32,
            ImageFormat::Z_PIXMAP.into(),
            buf.seg,
            0,
        )
        .ok()?
        .reply()
        .ok()?;
    let byte_len = (rep.size as usize).min(buf.cap);
    if byte_len < (w as usize) * (h as usize) * 3 {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(buf.ptr, byte_len) };
    unpack_x11_pixels_to_rgb(conn, screen_num, slice, w, h).ok()
}

fn grab_region_rgb_get_image(
    conn: &RustConnection,
    screen_num: usize,
    root: Window,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> Result<RgbImage> {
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
    unpack_x11_pixels_to_rgb(conn, screen_num, &reply.data, w, h)
}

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

fn grab_region_gray_scaled_shm(
    conn: &RustConnection,
    screen_num: usize,
    root: Window,
    rect: [i32; 4],
    max_edge: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let [x, y, w, h] = rect;
    let needed = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let cell = SHM_BUF.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().ok()?;
    let buf = ensure_shm_buf(&mut guard, conn, needed)?;
    let rep = conn
        .shm_get_image(
            root,
            x as i16,
            y as i16,
            w as u16,
            h as u16,
            !0u32,
            ImageFormat::Z_PIXMAP.into(),
            buf.seg,
            0,
        )
        .ok()?
        .reply()
        .ok()?;
    let byte_len = (rep.size as usize).min(buf.cap);
    if byte_len < (w as usize) * (h as usize) * 3 {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(buf.ptr, byte_len) };
    let masks = find_root_rgb_masks(conn, screen_num);
    crate::unpack_x11_pixels_to_gray_downscaled(slice, w as u32, h as u32, max_edge, masks)
}

fn grab_region_gray_scaled(
    conn: &RustConnection,
    screen_num: usize,
    root: Window,
    rect: [i32; 4],
    max_edge: u32,
) -> Result<(u32, u32, Vec<u8>)> {
    let [x, y, w, h] = rect;
    if w <= 0 || h <= 0 {
        return Err(anyhow!("Invalid X11 capture region {}x{}", w, h));
    }
    if let Some(gray) = grab_region_gray_scaled_shm(conn, screen_num, root, rect, max_edge) {
        return Ok(gray);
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
    let masks = find_root_rgb_masks(conn, screen_num);
    crate::unpack_x11_pixels_to_gray_downscaled(&reply.data, w as u32, h as u32, max_edge, masks)
        .ok_or_else(|| anyhow!("Unexpected X11 grayscale capture size {}x{}", w, h))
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
    if let Some(img) = grab_region_rgb_shm(conn, screen_num, root, x, y, w, h) {
        return Ok(img);
    }
    grab_region_rgb_get_image(conn, screen_num, root, x, y, w, h)
}

/// Capture raw RGB full-screen pixels and report which X11 transport (`"mit-shm"` or `"get-image"`)
/// was used. Exposed for OS-level performance & pixel-equivalence benchmarks.
pub fn grab_screen_raw_with_mode(prefer_shm: bool) -> Result<(i32, i32, Vec<u8>, &'static str)> {
    with_x11(|conn, screen_num, root, sw, sh, _atoms| {
        if prefer_shm {
            if let Some(img) = grab_region_rgb_shm(conn, screen_num, root, 0, 0, sw, sh) {
                return Ok((sw, sh, img.into_raw(), "mit-shm"));
            }
        }
        let img = grab_region_rgb_get_image(conn, screen_num, root, 0, 0, sw, sh)?;
        Ok((sw, sh, img.into_raw(), "get-image"))
    })
}

pub fn capture_region_sync(x: i32, y: i32, w: i32, h: i32) -> Result<([i32; 4], String)> {
    let (bounds, img) = with_x11(|conn, screen_num, root, sw, sh, _atoms| {
        let l = x.clamp(0, (sw - 1).max(0));
        let t = y.clamp(0, (sh - 1).max(0));
        let rw = w.max(16).min((sw - l).max(1));
        let rh = h.max(16).min((sh - t).max(1));
        let img = grab_region_rgb(conn, screen_num, root, l, t, rw, rh)?;
        Ok(([l, t, l + rw, t + rh], img))
    })?;
    let url = encode_jpeg_data_url(&img, 0, 92)?;
    Ok((bounds, url))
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

fn encode_jpeg_data_url(img: &RgbImage, max_edge: u32, quality: u8) -> Result<String> {
    let (w, h) = img.dimensions();
    let resized;
    let final_img: &RgbImage = if max_edge > 0 && w.max(h) > max_edge {
        let scale = max_edge as f64 / w.max(h) as f64;
        let nw = ((w as f64 * scale).round() as u32).max(1);
        let nh = ((h as f64 * scale).round() as u32).max(1);
        resized = image::imageops::resize(img, nw, nh, FilterType::Triangle);
        &resized
    } else {
        img
    };
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode_image(final_img)?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    ))
}

/// Try capturing a sub-rectangle directly from the window's XComposite offscreen pixmap.
/// Under compositing WMs (GNOME Mutter, KWin, picom) this captures ONLY the target window's
/// own surface, automatically excluding any overlapping always-on-top HUD overlays.
fn grab_window_composite_rgb(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    rel_x: i32,
    rel_y: i32,
    w: i32,
    h: i32,
) -> Option<RgbImage> {
    if rel_x < 0 || rel_y < 0 || w <= 0 || h <= 0 {
        return None;
    }
    let pixmap = conn.generate_id().ok()?;
    if conn.composite_name_window_pixmap(win, pixmap).is_err() {
        return None;
    }
    let res = (|| -> Option<RgbImage> {
        let geom = conn.get_geometry(pixmap).ok()?.reply().ok()?;
        if (geom.width as i32) < rel_x + w || (geom.height as i32) < rel_y + h {
            return None;
        }
        grab_region_rgb(conn, screen_num, pixmap, rel_x, rel_y, w, h).ok()
    })();
    let _ = conn.free_pixmap(pixmap);
    res
}

fn grab_drawable_raw_bgra(
    conn: &RustConnection,
    drawable: Window,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> Option<Vec<u8>> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let cell = SHM_BUF.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        if let Some(buf) = ensure_shm_buf(&mut guard, conn, expected) {
            if let Ok(cookie) = conn.shm_get_image(
                drawable,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                !0u32,
                ImageFormat::Z_PIXMAP.into(),
                buf.seg,
                0,
            ) {
                if let Ok(rep) = cookie.reply() {
                    let byte_len = (rep.size as usize).min(buf.cap);
                    if byte_len >= expected {
                        let slice = unsafe { std::slice::from_raw_parts(buf.ptr, expected) };
                        return Some(slice.to_vec());
                    }
                }
            }
        }
    }
    let reply = conn
        .get_image(
            x11rb::protocol::xproto::ImageFormat::Z_PIXMAP,
            drawable,
            x as i16,
            y as i16,
            w as u16,
            h as u16,
            !0u32,
        )
        .ok()?
        .reply()
        .ok()?;
    if reply.data.len() >= expected {
        Some(reply.data[..expected].to_vec())
    } else {
        None
    }
}

fn unpack_raw_bgra_to_rgb_resized(
    raw: &[u8],
    w: u32,
    h: u32,
    masks: (u32, u32, u32),
    max_edge: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let expected_4 = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if raw.len() < expected_4 {
        return None;
    }
    let (rm, gm, bm) = masks;
    let mut rgb = vec![0u8; (w as usize) * (h as usize) * 3];
    #[allow(clippy::chunks_exact_to_as_chunks)]
    if rm == 0x00ff_0000 && gm == 0x0000_ff00 && bm == 0x0000_00ff {
        for (dst, src) in rgb.chunks_exact_mut(3).zip(raw.chunks_exact(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
        }
    } else {
        let rs = mask_shift(rm);
        let gs = mask_shift(gm);
        let bs = mask_shift(bm);
        for (dst, src) in rgb.chunks_exact_mut(3).zip(raw.chunks_exact(4)) {
            let px = u32::from_ne_bytes([src[0], src[1], src[2], src[3]]);
            dst[0] = ((px & rm) >> rs) as u8;
            dst[1] = ((px & gm) >> gs) as u8;
            dst[2] = ((px & bm) >> bs) as u8;
        }
    }
    let img = RgbImage::from_raw(w, h, rgb)?;
    if max_edge > 0 && w.max(h) > max_edge {
        let scale = max_edge as f64 / w.max(h) as f64;
        let nw = ((w as f64 * scale).round() as u32).max(1);
        let nh = ((h as f64 * scale).round() as u32).max(1);
        let resized = image::imageops::resize(&img, nw, nh, FilterType::Triangle);
        Some((nw, nh, resized.into_raw()))
    } else {
        Some((w, h, img.into_raw()))
    }
}

struct WindowCaptureGeom {
    root_rect: [i32; 4],
    comp_off_x: i32,
    comp_off_y: i32,
    use_composite: bool,
    masks: (u32, u32, u32),
}

fn probe_window_capture_geom(win: Window, focus_first: bool) -> Result<WindowCaptureGeom> {
    with_x11(|conn, screen_num, root, sw, sh, atoms| {
        if focus_first {
            let _ = focus_window_x11(conn, atoms, root, win);
        }
        let r =
            window_rect_root(conn, root, win).ok_or_else(|| anyhow!("Window geometry failed"))?;
        let l = r.left.max(0);
        let t = r.top.max(0);
        let rr = r.right.min(sw);
        let bb = r.bottom.min(sh);
        if rr <= l || bb <= t {
            return Err(anyhow!("Window outside screen bounds"));
        }
        let comp_off_x = l - r.left;
        let comp_off_y = t - r.top;
        let mut use_composite = false;
        if comp_off_x >= 0 && comp_off_y >= 0 {
            if let Ok(pixmap) = conn.generate_id() {
                if conn.composite_name_window_pixmap(win, pixmap).is_ok() {
                    if let Ok(Ok(geom)) = conn.get_geometry(pixmap).map(|c| c.reply()) {
                        if (geom.width as i32) >= comp_off_x + (rr - l)
                            && (geom.height as i32) >= comp_off_y + (bb - t)
                        {
                            use_composite = true;
                        }
                    }
                    let _ = conn.free_pixmap(pixmap);
                }
            }
        }
        let masks = find_root_rgb_masks(conn, screen_num);
        Ok(WindowCaptureGeom {
            root_rect: [l, t, rr, bb],
            comp_off_x,
            comp_off_y,
            use_composite,
            masks,
        })
    })
}

fn grab_window_subrect_raw_bgra(
    win: Window,
    geom: &WindowCaptureGeom,
    dx: i32,
    dy: i32,
    dw: i32,
    dh: i32,
) -> Option<Vec<u8>> {
    with_x11(|conn, _screen_num, root, _sw, _sh, _atoms| {
        if geom.use_composite {
            if let Ok(pixmap) = conn.generate_id() {
                if conn.composite_name_window_pixmap(win, pixmap).is_ok() {
                    let res = grab_drawable_raw_bgra(
                        conn,
                        pixmap,
                        geom.comp_off_x + dx,
                        geom.comp_off_y + dy,
                        dw,
                        dh,
                    );
                    let _ = conn.free_pixmap(pixmap);
                    if let Some(buf) = res {
                        return Ok(buf);
                    }
                }
            }
        }
        grab_drawable_raw_bgra(
            conn,
            root,
            geom.root_rect[0] + dx,
            geom.root_rect[1] + dy,
            dw,
            dh,
        )
        .ok_or_else(|| anyhow!("raw BGRA grab failed"))
    })
    .ok()
}

fn grab_window_rgb_resized(target: &WindowInfo, max_edge: u32) -> Result<RgbImage> {
    let win = parse_window_id(&target.id).ok_or_else(|| anyhow!("Invalid X11 window id"))?;
    if crate::damage_linux::damage_enabled() {
        if let Ok(geom) = probe_window_capture_geom(win, true) {
            if let Some(Some((rw, rh, raw_rgb))) = crate::damage_linux::with_window_shadow_bgra(
                win,
                geom.root_rect,
                geom.use_composite,
                geom.masks,
                |dx, dy, dw, dh| grab_window_subrect_raw_bgra(win, &geom, dx, dy, dw, dh),
                |sf, _mutated| {
                    crate::damage_linux::shadow_get_or_build_rgb(
                        sf,
                        max_edge,
                        unpack_raw_bgra_to_rgb_resized,
                    )
                },
            ) {
                if let Some(img) = RgbImage::from_raw(rw, rh, raw_rgb) {
                    return Ok(img);
                }
            }
        }
    }
    let img = with_x11(|conn, screen_num, root, sw, sh, atoms| {
        let _ = focus_window_x11(conn, atoms, root, win);
        let r =
            window_rect_root(conn, root, win).ok_or_else(|| anyhow!("Window geometry failed"))?;
        let l = r.left.max(0);
        let t = r.top.max(0);
        let rr = r.right.min(sw);
        let bb = r.bottom.min(sh);
        if let Some(comp_img) =
            grab_window_composite_rgb(conn, screen_num, win, l - r.left, t - r.top, rr - l, bb - t)
        {
            return Ok(comp_img);
        }
        grab_region_rgb(conn, screen_num, root, l, t, rr - l, bb - t)
    })?;
    let (w, h) = img.dimensions();
    if max_edge > 0 && w.max(h) > max_edge {
        let scale = max_edge as f64 / w.max(h) as f64;
        let nw = ((w as f64 * scale).round() as u32).max(1);
        let nh = ((h as f64 * scale).round() as u32).max(1);
        Ok(image::imageops::resize(&img, nw, nh, FilterType::Triangle))
    } else {
        Ok(img)
    }
}

pub fn capture_window_sync(target: &WindowInfo, max_edge: u32) -> Result<String> {
    let img = grab_window_rgb_resized(target, max_edge)?;
    encode_jpeg_data_url(&img, 0, 85)
}

/// Capture `target` directly as a downscaled 24-bit RGB buffer `(width, height, rgb_bytes)`
/// so downstream ruler/SoM annotation encodes JPEG once without a lossy decode+re-encode loop.
pub fn capture_window_rgb_sync(target: &WindowInfo, max_edge: u32) -> Result<(u32, u32, Vec<u8>)> {
    let img = grab_window_rgb_resized(target, max_edge)?;
    let (w, h) = img.dimensions();
    Ok((w, h, img.into_raw()))
}

/// Try capturing a downscaled grayscale sub-rectangle directly from the window's XComposite
/// offscreen pixmap via X11 MIT-SHM, automatically excluding overlapping HUD overlays.
fn grab_window_composite_gray_scaled(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    rect: [i32; 4],
    max_edge: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let [rel_x, rel_y, w, h] = rect;
    if rel_x < 0 || rel_y < 0 || w <= 0 || h <= 0 {
        return None;
    }
    let pixmap = conn.generate_id().ok()?;
    if conn.composite_name_window_pixmap(win, pixmap).is_err() {
        return None;
    }
    let res = (|| -> Option<(u32, u32, Vec<u8>)> {
        let geom = conn.get_geometry(pixmap).ok()?.reply().ok()?;
        if (geom.width as i32) < rel_x + w || (geom.height as i32) < rel_y + h {
            return None;
        }
        grab_region_gray_scaled(conn, screen_num, pixmap, rect, max_edge).ok()
    })();
    let _ = conn.free_pixmap(pixmap);
    res
}

/// Capture `target` directly as a downscaled 8-bit BT.601 grayscale buffer via X11 MIT-SHM,
/// skipping RGB allocation, JPEG encoding, base64, JPEG decoding, and redundant focus requests.
pub fn capture_window_gray_sync(
    target: &WindowInfo,
    max_edge: u32,
) -> Result<(u32, u32, Vec<u8>)> {
    let win = parse_window_id(&target.id).ok_or_else(|| anyhow!("Invalid X11 window id"))?;
    if crate::damage_linux::damage_enabled() {
        if let Ok(geom) = probe_window_capture_geom(win, false) {
            if let Some(Some((dw, dh, gray))) = crate::damage_linux::with_window_shadow_bgra(
                win,
                geom.root_rect,
                geom.use_composite,
                geom.masks,
                |dx, dy, dw, dh| grab_window_subrect_raw_bgra(win, &geom, dx, dy, dw, dh),
                |sf, _mutated| {
                    crate::damage_linux::shadow_get_or_build_gray(
                        sf,
                        max_edge,
                        |raw, w, h, masks, me| {
                            crate::unpack_x11_pixels_to_gray_downscaled(raw, w, h, me, masks)
                        },
                    )
                },
            ) {
                if dw >= 32 && dh >= 32 {
                    return Ok((dw, dh, gray));
                }
            }
        }
    }
    let (dw, dh, gray) = with_x11(|conn, screen_num, root, sw, sh, _atoms| {
        let r =
            window_rect_root(conn, root, win).ok_or_else(|| anyhow!("Window geometry failed"))?;
        let l = r.left.max(0);
        let t = r.top.max(0);
        let rr = r.right.min(sw);
        let bb = r.bottom.min(sh);
        if let Some(comp_gray) = grab_window_composite_gray_scaled(
            conn,
            screen_num,
            win,
            [l - r.left, t - r.top, rr - l, bb - t],
            max_edge,
        ) {
            return Ok(comp_gray);
        }
        grab_region_gray_scaled(conn, screen_num, root, [l, t, rr - l, bb - t], max_edge)
    })?;
    if dw < 32 || dh < 32 {
        return Err(anyhow!(
            "Window too small for grayscale capture: {}x{}",
            dw,
            dh
        ));
    }
    Ok((dw, dh, gray))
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
        if let Some(comp_img) = grab_window_composite_rgb(
            conn,
            screen_num,
            win,
            cl - r.left,
            ct - r.top,
            cr - cl,
            cb - ct,
        ) {
            return Ok(comp_img);
        }
        grab_region_rgb(conn, screen_num, root, cl, ct, cr - cl, cb - ct)
    })?;
    encode_jpeg_data_url(&img, max_edge, 90)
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
    // Encode from borrowed native buffer, then move native pixels into the brief crop cache
    // with zero full-screen RgbImage clone.
    let image_data_url = encode_jpeg_data_url(&img, max_edge, 85)?;
    {
        let cache = LAST_FULL_SCREEN.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = cache.lock() {
            *guard = Some(CachedScreen {
                captured_at: Instant::now(),
                sw,
                sh,
                img,
            });
        }
    }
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
    let image_data_url = encode_jpeg_data_url(&img, 0, 92)?;
    Ok(CropCapture {
        crop_bounds,
        image_data_url,
    })
}
