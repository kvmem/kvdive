#![cfg(windows)]

use crate::windows_win::{
    enum_visible_hwnds, hwnd_to_id, id_to_hwnd, is_protected_overlay_title, window_rect_dpi,
    window_title,
};
use anyhow::{anyhow, Result};
use base64::Engine;
use image::imageops::FilterType;
use image::{ImageFormat, RgbImage};
use kv_core::types::{CropCapture, OverlayWindow, Rect, ScreenCapture, WindowInfo};
use std::io::Cursor;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, SetStretchBltMode, StretchBlt, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HALFTONE, SRCCOPY,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, GetWindowLongW, IsIconic, GWL_EXSTYLE, SM_CXSCREEN, SM_CYSCREEN,
    WS_EX_TOPMOST,
};

pub fn capture_region_png_data_url(
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    max_edge: u32,
) -> Result<String> {
    if sw <= 0 || sh <= 0 {
        return Err(anyhow!("Invalid capture size {}x{}", sw, sh));
    }
    let bgra = unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let res = (|| -> Result<Vec<u8>> {
            let scr = GetDC(HWND::default());
            if scr.is_invalid() {
                return Err(anyhow!("GetDC failed"));
            }
            let mem = CreateCompatibleDC(scr);
            let bmp = CreateCompatibleBitmap(scr, sw, sh);
            let old = SelectObject(mem, bmp);
            let ok = BitBlt(mem, 0, 0, sw, sh, scr, sx, sy, SRCCOPY).is_ok();
            let mut buf = vec![0u8; (sw as usize) * (sh as usize) * 4];
            let mut got = 0;
            if ok {
                let mut bi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: sw,
                        biHeight: -sh,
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
                    sh as u32,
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
                return Err(anyhow!("BitBlt/GetDIBits failed"));
            }
            Ok(buf)
        })();
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
        res?
    };

    let mut rgb = Vec::with_capacity((sw as usize) * (sh as usize) * 3);
    #[allow(clippy::chunks_exact_to_as_chunks)]
    for px in bgra.chunks_exact(4) {
        rgb.push(px[2]);
        rgb.push(px[1]);
        rgb.push(px[0]);
    }
    let img = RgbImage::from_raw(sw as u32, sh as u32, rgb)
        .ok_or_else(|| anyhow!("Failed to construct RgbImage"))?;

    let final_img = if max_edge > 0 && (sw as u32).max(sh as u32) > max_edge {
        let scale = max_edge as f64 / (sw as u32).max(sh as u32) as f64;
        let nw = ((sw as f64 * scale).round() as u32).max(1);
        let nh = ((sh as f64 * scale).round() as u32).max(1);
        image::imageops::resize(&img, nw, nh, FilterType::Triangle)
    } else {
        img
    };

    let mut png_bytes = Cursor::new(Vec::new());
    final_img.write_to(&mut png_bytes, ImageFormat::Png)?;
    Ok(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png_bytes.into_inner())
    ))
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
    capture_region_png_data_url(left, top, right - left, bottom - top, max_edge)
}

pub fn capture_screen_sync(max_edge: u32) -> Result<ScreenCapture> {
    let (sw, sh) = screen_dimensions();
    if sw < 64 || sh < 64 {
        return Err(anyhow!("Screen metrics unavailable"));
    }
    let image_data_url = capture_region_png_data_url(0, 0, sw, sh, max_edge)?;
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
    let image_data_url = capture_region_png_data_url(cl, ct, cw, ch, 0)?;
    Ok(CropCapture {
        crop_bounds: [cl, ct, cl + cw, ct + ch],
        image_data_url,
    })
}
