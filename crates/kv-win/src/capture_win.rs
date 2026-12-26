#![cfg(windows)]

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
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HALFTONE, SRCCOPY,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, GetWindowLongW, IsIconic, GWL_EXSTYLE, SM_CXSCREEN, SM_CYSCREEN,
    WS_EX_TOPMOST,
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
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let res = (|| -> Result<Vec<u8>> {
            let scr = GetDC(HWND::default());
            if scr.is_invalid() {
                return Err(anyhow!("GetDC failed"));
            }
            let mem = CreateCompatibleDC(scr);
            let bmp = CreateCompatibleBitmap(scr, dst_w, dst_h);
            let old = SelectObject(mem, bmp);
            let ok = if dst_w == sw && dst_h == sh {
                BitBlt(mem, 0, 0, dst_w, dst_h, scr, sx, sy, SRCCOPY).is_ok()
            } else {
                SetStretchBltMode(mem, HALFTONE);
                let _ = SetBrushOrgEx(mem, 0, 0, None);
                StretchBlt(mem, 0, 0, dst_w, dst_h, scr, sx, sy, sw, sh, SRCCOPY).as_bool()
            };
            let mut buf = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
            let mut got = 0;
            if ok {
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
    let mut rgb = Vec::with_capacity((dst_w as usize) * (dst_h as usize) * 3);
    #[allow(clippy::chunks_exact_to_as_chunks)]
    for px in bgra.chunks_exact(4) {
        rgb.push(px[2]);
        rgb.push(px[1]);
        rgb.push(px[0]);
    }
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
    unsafe {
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

pub fn screen_dimensions() -> (i32, i32) {
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let sw = GetSystemMetrics(SM_CXSCREEN);
        let sh = GetSystemMetrics(SM_CYSCREEN);
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
        (sw, sh)
    }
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

pub fn topmost_overlays(sw: i32, sh: i32) -> Vec<OverlayWindow> {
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
        let w = r.right - r.left;
        let ht = r.bottom - r.top;
        if w < 40 || ht < 30 {
            continue;
        }
        if r.right <= 0 || r.bottom <= 0 || r.left >= sw || r.top >= sh {
            continue;
        }
        // Skip bottom taskbar bars
        if w >= sw - 20 && ht <= 100 && r.bottom >= sh - 4 {
            continue;
        }
        out.push(OverlayWindow {
            id: hwnd_to_id(h),
            title,
            bounds: [r.left, r.top, r.right, r.bottom],
        });
    }
    out
}

pub fn capture_window_sync(target: &WindowInfo, max_edge: u32) -> Result<String> {
    let hwnd = id_to_hwnd(&target.id).ok_or_else(|| anyhow!("Invalid window id"))?;
    let r = window_rect_dpi(hwnd).ok_or_else(|| anyhow!("GetWindowRect failed"))?;
    let (sw, sh) = screen_dimensions();
    let left = r.left.max(0);
    let top = r.top.max(0);
    let right = r.right.min(sw);
    let bottom = r.bottom.min(sh);
    let w = right - left;
    let h = bottom - top;
    let (dst_w, dst_h) = scaled_dimensions(w, h, max_edge);
    let img = capture_region_rgb_scaled(left, top, w, h, dst_w, dst_h)?;
    let data_url = encode_jpeg_data_url(&img, 0, 85)?;
    if dst_w == w && dst_h == h {
        store_cached_region(left, top, w, h, img);
    }
    Ok(data_url)
}

/// Capture `target` directly as a downscaled 8-bit BT.601 grayscale buffer via Win32 GDI
/// `StretchBlt(HALFTONE)`, skipping RGB allocation, JPEG encoding, base64, and JPEG decoding.
pub fn capture_window_gray_sync(target: &WindowInfo, max_edge: u32) -> Result<(u32, u32, Vec<u8>)> {
    let hwnd = id_to_hwnd(&target.id).ok_or_else(|| anyhow!("Invalid window id"))?;
    let r = window_rect_dpi(hwnd).ok_or_else(|| anyhow!("GetWindowRect failed"))?;
    let (sw, sh) = screen_dimensions();
    let left = r.left.max(0);
    let top = r.top.max(0);
    let right = r.right.min(sw);
    let bottom = r.bottom.min(sh);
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
    let r = window_rect_dpi(hwnd).ok_or_else(|| anyhow!("GetWindowRect failed"))?;
    let (sw, sh) = screen_dimensions();
    let left = r.left.max(0);
    let top = r.top.max(0);
    let right = r.right.min(sw);
    let bottom = r.bottom.min(sh);
    let ww = (right - left).max(1) as f64;
    let wh = (bottom - top).max(1) as f64;
    let rx1 = region_norm[0].clamp(0, 980);
    let ry1 = region_norm[1].clamp(0, 980);
    let rx2 = region_norm[2].clamp(rx1 + 20, 1000);
    let ry2 = region_norm[3].clamp(ry1 + 20, 1000);
    let cl = (left + (ww * rx1 as f64 / 1000.0).floor() as i32).clamp(0, sw - 1);
    let ct = (top + (wh * ry1 as f64 / 1000.0).floor() as i32).clamp(0, sh - 1);
    let cr = (left + (ww * rx2 as f64 / 1000.0).ceil() as i32).clamp(cl + 16, sw);
    let cb = (top + (wh * ry2 as f64 / 1000.0).ceil() as i32).clamp(ct + 16, sh);
    let cw = cr - cl;
    let ch = cb - ct;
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
    let (sw, sh) = screen_dimensions();
    if sw < 64 || sh < 64 {
        return Err(anyhow!("Screen metrics unavailable"));
    }
    let (dst_w, dst_h) = scaled_dimensions(sw, sh, max_edge);
    let img = capture_region_rgb_scaled(0, 0, sw, sh, dst_w, dst_h)?;
    let image_data_url = encode_jpeg_data_url(&img, 0, 85)?;
    if dst_w == sw && dst_h == sh {
        store_cached_region(0, 0, sw, sh, img);
    }
    let protected = protected_rects();
    let overlays = topmost_overlays(sw, sh);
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
    let (sw, sh) = screen_dimensions();
    let sz = (size as i32).max(64);
    let half = sz / 2;
    let cl = (x - half).min(sw - sz).max(0);
    let ct = (y - half).min(sh - sz).max(0);
    let cw = sz.min(sw - cl);
    let ch = sz.min(sh - ct);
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
    use super::{bgra_to_bt601_luma, scaled_dimensions};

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
