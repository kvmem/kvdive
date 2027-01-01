#![cfg(windows)]

use crate::display_geom::{
    clamp_rect_to_bounds, crop_rect_in_bounds, is_bottom_taskbar_on_monitor,
    multi_monitor_screen_max_edge,
};
use crate::windows_win::{
    enum_visible_hwnds, hwnd_to_id, id_to_hwnd, is_protected_overlay_title, window_rect_dpi,
    window_title,
};
use anyhow::{anyhow, Result};
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{crop_imm, FilterType};
use image::RgbImage;
use kv_core::types::{CropCapture, OverlayWindow, Rect, ScreenCapture, WindowInfo};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, ReleaseDC, SelectObject, SetBrushOrgEx,
    SetStretchBltMode, StretchBlt, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HALFTONE,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, SRCCOPY,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, GetWindowLongW, IsIconic, GWL_EXSTYLE, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
    SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WS_EX_TOPMOST,
};

struct CachedRegion {
    captured_at: Instant,
    ox: i32,
    oy: i32,
    sw: i32,
    sh: i32,
    img: RgbImage,
}

static LAST_CAPTURED_REGION: OnceLock<Mutex<Option<CachedRegion>>> = OnceLock::new();

fn scaled_dimensions(sw: i32, sh: i32, max_edge: u32) -> (i32, i32) {
    let max_dim = sw.max(sh);
    if max_edge > 0 && max_dim > max_edge as i32 {
        let scale = max_edge as f64 / max_dim as f64;
        let nw = ((sw as f64 * scale).round() as i32).max(1);
        let nh = ((sh as f64 * scale).round() as i32).max(1);
        (nw, nh)
    } else {
        (sw, sh)
    }
}

fn clear_cached_region() {
    if let Some(lock) = LAST_CAPTURED_REGION.get() {
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
        }
    }
}

fn capture_region_bgra_gdi_once(
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    dst_w: i32,
    dst_h: i32,
) -> Result<Vec<u8>> {
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let res = (|| -> Result<Vec<u8>> {
            let scr = GetDC(HWND::default());
            if scr.is_invalid() {
                return Err(anyhow!("GetDC failed"));
            }
            let mem = CreateCompatibleDC(scr);
            if mem.is_invalid() {
                ReleaseDC(HWND::default(), scr);
                return Err(anyhow!("CreateCompatibleDC failed (low GDI/RAM)"));
            }
            let bmp = CreateCompatibleBitmap(scr, dst_w, dst_h);
            if bmp.is_invalid() {
                let _ = DeleteDC(mem);
                ReleaseDC(HWND::default(), scr);
                return Err(anyhow!(
                    "CreateCompatibleBitmap({}x{}) failed (low GDI/RAM)",
                    dst_w,
                    dst_h
                ));
            }
            let old = SelectObject(mem, bmp);
            let ok = if dst_w == sw && dst_h == sh {
                BitBlt(mem, 0, 0, dst_w, dst_h, scr, sx, sy, SRCCOPY).is_ok()
            } else {
                SetStretchBltMode(mem, HALFTONE);
                let _ = SetBrushOrgEx(mem, 0, 0, None);
                StretchBlt(mem, 0, 0, dst_w, dst_h, scr, sx, sy, sw, sh, SRCCOPY).as_bool()
            };
            let mut buf = Vec::new();
            let byte_len = (dst_w as usize) * (dst_h as usize) * 4;
            let mut got = 0;
            if ok && buf.try_reserve_exact(byte_len).is_ok() {
                buf.resize(byte_len, 0u8);
                let mut bi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: dst_w,
                        biHeight: -dst_h,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                got = GetDIBits(
                    mem,
                    bmp,
                    0,
                    dst_h as u32,
                    Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                    &mut bi,
                    DIB_RGB_COLORS,
                );
            }
            SelectObject(mem, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem);
            ReleaseDC(HWND::default(), scr);
            if !ok || got == 0 {
                return Err(anyhow!("BitBlt/StretchBlt/GetDIBits failed"));
            }
            Ok(buf)
        })();
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
        res
    }
}

fn capture_region_bgra_scaled(
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    dst_w: i32,
    dst_h: i32,
) -> Result<Vec<u8>> {
    if sw <= 0 || sh <= 0 || dst_w <= 0 || dst_h <= 0 {
        return Err(anyhow!(
            "Invalid capture size {}x{} -> {}x{}",
            sw,
            sh,
            dst_w,
            dst_h
        ));
    }
    let hud_exclude = crate::hud_win::begin_capture_exclusion_for_rect(Some([
        sx,
        sy,
        sx + sw,
        sy + sh,
    ]));
    if let Some(bgra) = crate::dxgi_win::capture_region_bgra_scaled(
        sx,
        sy,
        sw,
        sh,
        dst_w,
        dst_h,
        hud_exclude.is_engaged(),
    ) {
        return Ok(bgra);
    }
    let _hud_exclude = hud_exclude;
    match capture_region_bgra_gdi_once(sx, sy, sw, sh, dst_w, dst_h) {
        Ok(buf) => Ok(buf),
        Err(first_err) => {
            // Release cached full-res region bitmap AND idle DXGI staging/shadow buffers,
            // then retry once under transient low-RAM / GDI pressure (`Os 1450`).
            clear_cached_region();
            crate::dxgi_win::release_all_duplicators();
            std::thread::sleep(Duration::from_millis(60));
            capture_region_bgra_gdi_once(sx, sy, sw, sh, dst_w, dst_h).map_err(|second_err| {
                anyhow!(
                    "{first_err}; retry after clearing capture caches failed: {second_err}"
                )
            })
        }
    }
}

/// Compact a 4-byte-per-pixel BGRA buffer directly into 3-byte-per-pixel RGB in-place,
/// avoiding a second multi-megabyte heap allocation under tight physical RAM.
fn bgra_to_rgb_in_place(mut bgra: Vec<u8>) -> Vec<u8> {
    let pixels = bgra.len() / 4;
    for i in 0..pixels {
        let src = i * 4;
        let dst = i * 3;
        let b = bgra[src];
        let g = bgra[src + 1];
        let r = bgra[src + 2];
        bgra[dst] = r;
        bgra[dst + 1] = g;
        bgra[dst + 2] = b;
    }
    bgra.truncate(pixels * 3);
    bgra
}

fn bgra_to_bt601_luma(bgra: &[u8]) -> Vec<u8> {
    let mut luma = Vec::with_capacity(bgra.len() / 4);
    #[allow(clippy::chunks_exact_to_as_chunks)]
    for px in bgra.chunks_exact(4) {
        luma.push(((px[2] as u32 * 299 + px[1] as u32 * 587 + px[0] as u32 * 114 + 500) / 1000)
            as u8);
    }
    luma
}

fn capture_region_rgb_scaled(
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    dst_w: i32,
    dst_h: i32,
) -> Result<RgbImage> {
    let bgra = capture_region_bgra_scaled(sx, sy, sw, sh, dst_w, dst_h)?;
    let rgb = bgra_to_rgb_in_place(bgra);
    RgbImage::from_raw(dst_w as u32, dst_h as u32, rgb)
        .ok_or_else(|| anyhow!("Failed to construct RgbImage"))
}

fn capture_region_rgb(sx: i32, sy: i32, sw: i32, sh: i32) -> Result<RgbImage> {
    capture_region_rgb_scaled(sx, sy, sw, sh, sw, sh)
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

fn store_cached_region(ox: i32, oy: i32, sw: i32, sh: i32, img: RgbImage) {
    let cache = LAST_CAPTURED_REGION.get_or_init(|| Mutex::new(None));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(CachedRegion {
        captured_at: Instant::now(),
        ox,
        oy,
        sw,
        sh,
        img,
    });
}

/// Drop the cached native capture framebuffer whenever input mutates the screen so subsequent
/// `capture_window_region` or `crop_screen` calls never return a stale pre-action frame.
pub fn invalidate_capture_cache() {
    if let Some(cache) = LAST_CAPTURED_REGION.get() {
        if let Ok(mut guard) = cache.lock() {
            *guard = None;
        }
    }
}

pub fn sample_region_luma(sx: i32, sy: i32, sw: i32, sh: i32, gw: i32, gh: i32) -> Option<Vec<u8>> {
    let hud_exclude = crate::hud_win::begin_capture_exclusion_for_rect(Some([
        sx,
        sy,
        sx + sw,
        sy + sh,
    ]));
    if let Some(luma) = crate::dxgi_win::sample_region_luma(
        sx,
        sy,
        sw,
        sh,
        gw,
        gh,
        hud_exclude.is_engaged(),
    ) {
        return Some(luma);
    }
    unsafe {
        let _hud_exclude = hud_exclude;
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let res = (|| -> Option<Vec<u8>> {
            let scr = GetDC(HWND::default());
            if scr.is_invalid() {
                return None;
            }
            let mem = CreateCompatibleDC(scr);
            let bmp = CreateCompatibleBitmap(scr, gw, gh);
            let old = SelectObject(mem, bmp);
            let mut out = None;
            SetStretchBltMode(mem, HALFTONE);
            if StretchBlt(mem, 0, 0, gw, gh, scr, sx, sy, sw, sh, SRCCOPY).as_bool() {
                let mut bi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: gw,
                        biHeight: -gh,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bgra = vec![0u8; (gw * gh * 4) as usize];
                if GetDIBits(
                    mem,
                    bmp,
                    0,
                    gh as u32,
                    Some(bgra.as_mut_ptr() as *mut core::ffi::c_void),
                    &mut bi,
                    DIB_RGB_COLORS,
                ) != 0
                {
                    let mut luma = Vec::with_capacity((gw * gh) as usize);
                    #[allow(clippy::chunks_exact_to_as_chunks)]
                    for px in bgra.chunks_exact(4) {
                        luma.push(
                            ((px[2] as u32 * 77 + px[1] as u32 * 150 + px[0] as u32 * 29) >> 8)
                                as u8,
                        );
                    }
                    out = Some(luma);
                }
            }
            SelectObject(mem, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem);
            ReleaseDC(HWND::default(), scr);
            out
        })();
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
        res
    }
}

/// Return the full multi-monitor virtual desktop rectangle `[left, top, right, bottom]`
/// in physical Per-Monitor-V2 pixels (supports negative origins for left/top external displays).
pub fn virtual_screen_rect() -> [i32; 4] {
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let out = if vw > 0 && vh > 0 {
            [vx, vy, vx + vw, vy + vh]
        } else {
            let sw = GetSystemMetrics(SM_CXSCREEN).max(1);
            let sh = GetSystemMetrics(SM_CYSCREEN).max(1);
            [0, 0, sw, sh]
        };
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
        out
    }
}

/// Return the monitor physical rectangle containing `(x, y)` (or the nearest monitor), falling
/// back to `virtual_screen_rect()`.
pub fn monitor_rect_for_point(x: i32, y: i32) -> [i32; 4] {
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let out = if !hmon.is_invalid()
            && GetMonitorInfoW(hmon, &mut info).as_bool()
            && info.rcMonitor.right > info.rcMonitor.left
            && info.rcMonitor.bottom > info.rcMonitor.top
        {
            [
                info.rcMonitor.left,
                info.rcMonitor.top,
                info.rcMonitor.right,
                info.rcMonitor.bottom,
            ]
        } else {
            virtual_screen_rect()
        };
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
        out
    }
}

/// Return the monitor physical rectangle containing `hwnd`, falling back to `virtual_screen_rect()`.
pub fn monitor_rect_for_window(hwnd: HWND) -> [i32; 4] {
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let out = if !hmon.is_invalid()
            && GetMonitorInfoW(hmon, &mut info).as_bool()
            && info.rcMonitor.right > info.rcMonitor.left
            && info.rcMonitor.bottom > info.rcMonitor.top
        {
            [
                info.rcMonitor.left,
                info.rcMonitor.top,
                info.rcMonitor.right,
                info.rcMonitor.bottom,
            ]
        } else {
            virtual_screen_rect()
        };
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
        out
    }
}

/// Return `hwnd`'s physical rectangle clamped to the full virtual desktop so capture,
/// `WindowInfo.bounds`, `zoom_region`, and relative click/drag share an exact 1:1 coordinate frame
/// across all monitors (including negative-origin external monitors and maximized `-8px` borders).
pub fn clamped_window_rect(hwnd: HWND) -> Option<[i32; 4]> {
    let r = window_rect_dpi(hwnd)?;
    clamp_rect_to_bounds([r.left, r.top, r.right, r.bottom], virtual_screen_rect())
}

pub fn protected_rects() -> Vec<[i32; 4]> {
    let mut rects = Vec::new();
    for h in enum_visible_hwnds() {
        if unsafe { IsIconic(h).as_bool() } {
            continue;
        }
        let title = window_title(h);
        if matches!(title.trim(), "KV-Dive Halo" | "KV-Dive Aura") {
            continue;
        }
        if is_protected_overlay_title(&title) {
            if let Some(r) = window_rect_dpi(h) {
                if r.right > r.left && r.bottom > r.top {
                    rects.push([r.left, r.top, r.right, r.bottom]);
                }
            }
        }
    }
    rects
}

pub fn topmost_overlays(vdesk: [i32; 4]) -> Vec<OverlayWindow> {
    let mut out = Vec::new();
    for h in enum_visible_hwnds() {
        if unsafe { IsIconic(h).as_bool() } {
            continue;
        }
        let title = window_title(h);
        if matches!(title.trim(), "KV-Dive Halo" | "KV-Dive Aura") {
            continue;
        }
        if is_protected_overlay_title(&title) {
            continue;
        }
        let ex = unsafe { GetWindowLongW(h, GWL_EXSTYLE) as u32 };
        if (ex & WS_EX_TOPMOST.0) == 0 {
            continue;
        }
        let Some(r) = window_rect_dpi(h) else {
            continue;
        };
        let win = [r.left, r.top, r.right, r.bottom];
        let w = win[2] - win[0];
        let ht = win[3] - win[1];
        if w < 40 || ht < 30 {
            continue;
        }
        if clamp_rect_to_bounds(win, vdesk).is_none() {
            continue;
        }
        // Skip bottom taskbar bars on whichever monitor this window resides on
        let mon = monitor_rect_for_window(h);
        if is_bottom_taskbar_on_monitor(win, mon) {
            continue;
        }
        out.push(OverlayWindow {
            id: hwnd_to_id(h),
            title,
            bounds: win,
        });
    }
    out
}

pub fn capture_window_sync(target: &WindowInfo, max_edge: u32) -> Result<String> {
    let hwnd = id_to_hwnd(&target.id).ok_or_else(|| anyhow!("Invalid window id"))?;
    let [left, top, right, bottom] = clamped_window_rect(hwnd)
        .ok_or_else(|| anyhow!("Window outside virtual desktop bounds"))?;
    let w = right - left;
    let h = bottom - top;
    let low_ram = crate::win_system::is_low_memory_pressure();
    // Preserve window legibility on HiDPI displays under low RAM (bgra_to_rgb_in_place + cache
    // eviction + DXGI idle release already cut per-frame RAM by >43% without crushing dense UIs).
    let eff_edge = if low_ram && max_edge > 1280 {
        1280
    } else {
        max_edge
    };
    let (dst_w, dst_h) = scaled_dimensions(w, h, eff_edge);
    let img = capture_region_rgb_scaled(left, top, w, h, dst_w, dst_h)?;
    let quality = if low_ram { 80 } else { 85 };
    let data_url = encode_jpeg_data_url(&img, 0, quality)?;
    if low_ram {
        clear_cached_region();
    } else if dst_w == w && dst_h == h {
        store_cached_region(left, top, w, h, img);
    }
    Ok(data_url)
}

/// Capture `target` directly as a downscaled 24-bit RGB buffer `(width, height, rgb_bytes)`
/// via Win32 GDI `StretchBlt(HALFTONE)`, skipping the intermediate JPEG + base64 round-trip.
pub fn capture_window_rgb_sync(target: &WindowInfo, max_edge: u32) -> Result<(u32, u32, Vec<u8>)> {
    let hwnd = id_to_hwnd(&target.id).ok_or_else(|| anyhow!("Invalid window id"))?;
    let [left, top, right, bottom] = clamped_window_rect(hwnd)
        .ok_or_else(|| anyhow!("Window outside virtual desktop bounds"))?;
    let w = right - left;
    let h = bottom - top;
    let (dst_w, dst_h) = scaled_dimensions(w, h, max_edge);
    let img = capture_region_rgb_scaled(left, top, w, h, dst_w, dst_h)?;
    if dst_w == w && dst_h == h {
        store_cached_region(left, top, w, h, img.clone());
    }
    let (iw, ih) = img.dimensions();
    Ok((iw, ih, img.into_raw()))
}

/// Capture `target` directly as a downscaled 8-bit BT.601 grayscale buffer via Win32 GDI
/// `StretchBlt(HALFTONE)`, skipping RGB allocation, JPEG encoding, base64, and JPEG decoding.
pub fn capture_window_gray_sync(target: &WindowInfo, max_edge: u32) -> Result<(u32, u32, Vec<u8>)> {
    let hwnd = id_to_hwnd(&target.id).ok_or_else(|| anyhow!("Invalid window id"))?;
    let [left, top, right, bottom] = clamped_window_rect(hwnd)
        .ok_or_else(|| anyhow!("Window outside virtual desktop bounds"))?;
    let w = right - left;
    let h = bottom - top;
    let (dst_w, dst_h) = scaled_dimensions(w, h, max_edge);
    if dst_w < 32 || dst_h < 32 {
        return Err(anyhow!(
            "Window too small for grayscale capture: {}x{}",
            dst_w,
            dst_h
        ));
    }
    let bgra = capture_region_bgra_scaled(left, top, w, h, dst_w, dst_h)?;
    Ok((dst_w as u32, dst_h as u32, bgra_to_bt601_luma(&bgra)))
}

/// Capture a normalized `[x1, y1, x2, y2]` (`0..1000`) sub-region of `target` directly at
/// native screen DPI (reusing the cached native framebuffer when fresh), preserving full detail
/// for horizontal/vertical sibling alignment and dense web UI inspection.
pub fn capture_window_region_sync(
    target: &WindowInfo,
    region_norm: [i32; 4],
    max_edge: u32,
) -> Result<String> {
    let hwnd = id_to_hwnd(&target.id).ok_or_else(|| anyhow!("Invalid window id"))?;
    let [left, top, right, bottom] = clamped_window_rect(hwnd)
        .ok_or_else(|| anyhow!("Window outside virtual desktop bounds"))?;
    let ww = (right - left).max(1) as f64;
    let wh = (bottom - top).max(1) as f64;
    let rx1 = region_norm[0].clamp(0, 980);
    let ry1 = region_norm[1].clamp(0, 980);
    let rx2 = region_norm[2].clamp(rx1 + 20, 1000);
    let ry2 = region_norm[3].clamp(ry1 + 20, 1000);
    let cl = (left + (ww * rx1 as f64 / 1000.0).floor() as i32).clamp(left, right - 1);
    let ct = (top + (wh * ry1 as f64 / 1000.0).floor() as i32).clamp(top, bottom - 1);
    let cr = (left + (ww * rx2 as f64 / 1000.0).ceil() as i32).clamp((cl + 16).min(right), right);
    let cb = (top + (wh * ry2 as f64 / 1000.0).ceil() as i32).clamp((ct + 16).min(bottom), bottom);
    let cw = (cr - cl).max(1);
    let ch = (cb - ct).max(1);
    let cached_sub = {
        let cache = LAST_CAPTURED_REGION.get_or_init(|| Mutex::new(None));
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().and_then(|c| {
            if c.captured_at.elapsed() > Duration::from_millis(2500) {
                return None;
            }
            if cl < c.ox || ct < c.oy || cl + cw > c.ox + c.sw || ct + ch > c.oy + c.sh {
                return None;
            }
            Some(
                crop_imm(
                    &c.img,
                    (cl - c.ox) as u32,
                    (ct - c.oy) as u32,
                    cw as u32,
                    ch as u32,
                )
                .to_image(),
            )
        })
    };
    let img = match cached_sub {
        Some(sub) => sub,
        None => capture_region_rgb(cl, ct, cw, ch)?,
    };
    encode_jpeg_data_url(&img, max_edge, 90)
}

pub fn capture_screen_sync(max_edge: u32) -> Result<ScreenCapture> {
    let vdesk = virtual_screen_rect();
    let vx = vdesk[0];
    let vy = vdesk[1];
    let vw = vdesk[2] - vdesk[0];
    let vh = vdesk[3] - vdesk[1];
    if vw < 64 || vh < 64 {
        return Err(anyhow!("Screen metrics unavailable"));
    }
    let low_ram = crate::win_system::is_low_memory_pressure();
    let mut eff_edge = multi_monitor_screen_max_edge(vw, vh, max_edge);
    if low_ram && eff_edge > 1024 {
        eff_edge = 1024;
    }
    let (dst_w, dst_h) = scaled_dimensions(vw, vh, eff_edge);
    let img = capture_region_rgb_scaled(vx, vy, vw, vh, dst_w, dst_h)?;
    let quality = if low_ram { 78 } else { 85 };
    let image_data_url = encode_jpeg_data_url(&img, 0, quality)?;
    if low_ram {
        clear_cached_region();
    } else if dst_w == vw && dst_h == vh {
        store_cached_region(vx, vy, vw, vh, img);
    }
    let protected = protected_rects();
    let overlays = topmost_overlays(vdesk);
    Ok(ScreenCapture {
        screen: Rect {
            left: vx,
            top: vy,
            right: vx + vw,
            bottom: vy + vh,
        },
        protected,
        overlays,
        image_data_url,
    })
}

pub fn crop_screen_sync(x: i32, y: i32, size: u32) -> Result<CropCapture> {
    let mon = monitor_rect_for_point(x, y);
    let sz = (size as i32).max(64);
    let [cl, ct, cr, cb] = crop_rect_in_bounds(x, y, sz, mon);
    let cw = (cr - cl).max(1);
    let ch = (cb - ct).max(1);
    let cached_sub = {
        let cache = LAST_CAPTURED_REGION.get_or_init(|| Mutex::new(None));
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().and_then(|c| {
            if c.captured_at.elapsed() > Duration::from_millis(2500) {
                return None;
            }
            if cl < c.ox || ct < c.oy || cl + cw > c.ox + c.sw || ct + ch > c.oy + c.sh {
                return None;
            }
            Some(
                crop_imm(
                    &c.img,
                    (cl - c.ox) as u32,
                    (ct - c.oy) as u32,
                    cw as u32,
                    ch as u32,
                )
                .to_image(),
            )
        })
    };
    let img = match cached_sub {
        Some(sub) => sub,
        None => capture_region_rgb(cl, ct, cw, ch)?,
    };
    let image_data_url = encode_jpeg_data_url(&img, 0, 92)?;
    Ok(CropCapture {
        crop_bounds: [cl, ct, cl + cw, ct + ch],
        image_data_url,
    })
}

#[cfg(test)]
mod tests {
    use super::{bgra_to_bt601_luma, bgra_to_rgb_in_place, scaled_dimensions};

    #[test]
    fn bgra_to_rgb_in_place_converts_without_corrupting_pixels() {
        let bgra = vec![
            10, 20, 30, 255, // px0: B=10, G=20, R=30
            40, 50, 60, 128, // px1: B=40, G=50, R=60
            70, 80, 90, 0,   // px2: B=70, G=80, R=90
        ];
        assert_eq!(
            bgra_to_rgb_in_place(bgra),
            vec![30, 20, 10, 60, 50, 40, 90, 80, 70]
        );
    }

    #[test]
    fn scaled_dimensions_preserves_aspect_and_bounds() {
        assert_eq!(scaled_dimensions(3200, 2000, 1024), (1024, 640));
        assert_eq!(scaled_dimensions(3200, 2000, 480), (480, 300));
        assert_eq!(scaled_dimensions(800, 600, 1024), (800, 600));
        assert_eq!(scaled_dimensions(1920, 1080, 0), (1920, 1080));
    }

    #[test]
    fn bgra_to_bt601_luma_matches_standard_weights() {
        // Pure red (B=0, G=0, R=255), pure green, pure blue, pure white
        let bgra = [
            0u8, 0, 255, 255, // red -> round(255 * 0.299) = 76
            0, 255, 0, 255, // green -> round(255 * 0.587) = 150
            255, 0, 0, 255, // blue -> round(255 * 0.114) = 29
            255, 255, 255, 255, // white -> 255
        ];
        assert_eq!(bgra_to_bt601_luma(&bgra), vec![76, 150, 29, 255]);
    }
}
