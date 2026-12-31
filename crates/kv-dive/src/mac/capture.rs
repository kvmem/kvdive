//! Native macOS screen and window capture using `/usr/sbin/screencapture`
//! (backed by ScreenCaptureKit on macOS 15+) with Retina-aware downscaling and
//! RAII temporary PNG cleanup.

use crate::mac::ffi::{main_display_bounds, screen_recording_granted};
use crate::mac::windows::{is_protected_title, list_windows_sync, parse_bounds_str, parse_window_id};
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{crop_imm, FilterType};
use image::RgbImage;
use kv_core::types::{CropCapture, OverlayWindow, Rect, ScreenCapture, WindowInfo};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static CAP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempPng(PathBuf);

impl TempPng {
    fn new() -> Self {
        let seq = CAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("kvdive-mac-cap-{}-{}.png", std::process::id(), seq));
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPng {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct CachedScreen {
    captured_at: Instant,
    display_rect: Rect,
    img: RgbImage,
}

static LAST_FULL_SCREEN: OnceLock<Mutex<Option<CachedScreen>>> = OnceLock::new();

fn screen_recording_permission_error() -> anyhow::Error {
    anyhow!(
        "macOS Screen Recording permission is not granted for this terminal/app. \
         Enable it in System Settings -> Privacy & Security -> Screen & System Audio Recording, \
         then restart the terminal and re-run `kv-dive doctor`."
    )
}

fn run_screencapture(args: &[String]) -> Result<RgbImage> {
    if !screen_recording_granted() {
        return Err(screen_recording_permission_error());
    }
    let tmp = TempPng::new();
    let status = Command::new("/usr/sbin/screencapture")
        .args(args)
        .arg(tmp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("failed to execute /usr/sbin/screencapture")?;

    if !status.status.success() || !tmp.path().is_file() {
        let err_txt = String::from_utf8_lossy(&status.stderr).trim().to_string();
        if !screen_recording_granted() {
            return Err(screen_recording_permission_error());
        }
        return Err(anyhow!(
            "screencapture failed (code={:?}): {}",
            status.status.code(),
            err_txt
        ));
    }
    let bytes = std::fs::read(tmp.path()).context("failed to read screencapture PNG")?;
    let dyn_img = image::load_from_memory(&bytes).context("failed to decode screencapture PNG")?;
    Ok(dyn_img.to_rgb8())
}

pub fn scaled_dimensions(sw: u32, sh: u32, max_edge: u32) -> (u32, u32) {
    let max_dim = sw.max(sh);
    if max_edge > 0 && max_dim > max_edge {
        let scale = max_edge as f64 / max_dim as f64;
        let nw = ((sw as f64 * scale).round() as u32).max(1);
        let nh = ((sh as f64 * scale).round() as u32).max(1);
        (nw, nh)
    } else {
        (sw, sh)
    }
}

fn resize_if_needed(img: RgbImage, max_edge: u32) -> RgbImage {
    let (w, h) = img.dimensions();
    let (nw, nh) = scaled_dimensions(w, h, max_edge);
    if nw == w && nh == h {
        img
    } else {
        image::imageops::resize(&img, nw, nh, FilterType::Triangle)
    }
}

fn encode_jpeg_data_url(img: &RgbImage, max_edge: u32, quality: u8) -> Result<String> {
    let (w, h) = img.dimensions();
    let (nw, nh) = scaled_dimensions(w, h, max_edge);
    let owned;
    let src = if nw == w && nh == h {
        img
    } else {
        owned = image::imageops::resize(img, nw, nh, FilterType::Triangle);
        &owned
    };
    let mut out = std::io::Cursor::new(Vec::new());
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode_image(src)
        .context("failed to encode JPEG screenshot")?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(out.into_inner())
    ))
}

fn grab_window_rgb_raw(target: &WindowInfo) -> Result<RgbImage> {
    let wid = parse_window_id(&target.id)
        .ok_or_else(|| anyhow!("Invalid macOS CGWindowID '{}'", target.id))?;
    // `-x`: silent (no shutter sound); `-o`: exclude drop shadow so bounds match 1:1.
    let args = vec![
        "-x".to_string(),
        "-o".to_string(),
        "-l".to_string(),
        wid.to_string(),
    ];
    match run_screencapture(&args) {
        Ok(img) => Ok(img),
        Err(first_err) => {
            if !screen_recording_granted() {
                return Err(first_err);
            }
            // Fallback to display rectangle crop when a window cannot be captured offscreen by ID.
            let Some(rect) = crate::mac::windows::window_rect_for_target(target) else {
                return Err(first_err);
            };
            let rect_arg = format!(
                "{},{},{},{}",
                rect.left,
                rect.top,
                rect.width().max(1),
                rect.height().max(1)
            );
            run_screencapture(&["-x".to_string(), "-R".to_string(), rect_arg])
        }
    }
}

pub fn capture_window_sync(target: &WindowInfo, max_edge: u32) -> Result<String> {
    let img = grab_window_rgb_raw(target)?;
    encode_jpeg_data_url(&img, max_edge, 85)
}

pub fn capture_window_rgb_sync(target: &WindowInfo, max_edge: u32) -> Result<(u32, u32, Vec<u8>)> {
    let img = resize_if_needed(grab_window_rgb_raw(target)?, max_edge);
    let (w, h) = img.dimensions();
    Ok((w, h, img.into_raw()))
}

pub fn capture_window_gray_sync(target: &WindowInfo, max_edge: u32) -> Result<(u32, u32, Vec<u8>)> {
    let img = resize_if_needed(grab_window_rgb_raw(target)?, max_edge);
    let (w, h) = img.dimensions();
    if w < 32 || h < 32 {
        return Err(anyhow!("Window too small for grayscale capture: {}x{}", w, h));
    }
    let raw = img.into_raw();
    let mut gray = Vec::with_capacity((w * h) as usize);
    for px in raw.chunks_exact(3) {
        let luma = ((px[0] as u32 * 299 + px[1] as u32 * 587 + px[2] as u32 * 114 + 500) / 1000)
            .min(255) as u8;
        gray.push(luma);
    }
    Ok((w, h, gray))
}

pub fn capture_window_region_sync(
    target: &WindowInfo,
    region_norm: [i32; 4],
    max_edge: u32,
) -> Result<String> {
    let img = grab_window_rgb_raw(target)?;
    let (w, h) = img.dimensions();
    if w < 16 || h < 16 {
        return encode_jpeg_data_url(&img, max_edge, 90);
    }
    let rx1 = region_norm[0].clamp(0, 980);
    let ry1 = region_norm[1].clamp(0, 980);
    let rx2 = region_norm[2].clamp(rx1 + 20, 1000);
    let ry2 = region_norm[3].clamp(ry1 + 20, 1000);
    let x1 = ((rx1 as f64 * w as f64) / 1000.0).floor() as u32;
    let y1 = ((ry1 as f64 * h as f64) / 1000.0).floor() as u32;
    let x2 = (((rx2 as f64 * w as f64) / 1000.0).ceil() as u32).min(w);
    let y2 = (((ry2 as f64 * h as f64) / 1000.0).ceil() as u32).min(h);
    let cw = x2.saturating_sub(x1).max(1);
    let ch = y2.saturating_sub(y1).max(1);
    let cropped = crop_imm(&img, x1, y1, cw, ch).to_image();
    encode_jpeg_data_url(&cropped, max_edge, 90)
}

pub fn capture_screen_sync(max_edge: u32) -> Result<ScreenCapture> {
    let (dx, dy, dw, dh) = main_display_bounds();
    let display_rect = Rect {
        left: dx,
        top: dy,
        right: dx + dw,
        bottom: dy + dh,
    };
    let img = run_screencapture(&["-x".to_string()])?;
    let image_data_url = encode_jpeg_data_url(&img, max_edge, 85)?;

    let mut protected = Vec::new();
    let overlays: Vec<OverlayWindow> = Vec::new();
    if let Ok(wins) = list_windows_sync(false, false) {
        for w in wins {
            if is_protected_title(&w.title) {
                if let Some(r) = w.bounds.as_deref().and_then(parse_bounds_str) {
                    protected.push([r.left, r.top, r.right, r.bottom]);
                }
            }
        }
    }

    let cache = LAST_FULL_SCREEN.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(CachedScreen {
            captured_at: Instant::now(),
            display_rect: display_rect.clone(),
            img,
        });
    }

    Ok(ScreenCapture {
        screen: display_rect,
        protected,
        overlays,
        image_data_url,
    })
}

pub fn crop_screen_sync(x: i32, y: i32, size: u32) -> Result<CropCapture> {
    let sz = (size as i32).max(64);
    let half = sz / 2;
    let (dx, dy, dw, dh) = main_display_bounds();
    let cl = (x - half).min(dx + dw - sz).max(dx);
    let ct = (y - half).min(dy + dh - sz).max(dy);
    let cw = sz.min(dx + dw - cl).max(1);
    let ch = sz.min(dy + dh - ct).max(1);

    let cached_crop = {
        let cache = LAST_FULL_SCREEN.get_or_init(|| Mutex::new(None));
        cache.lock().ok().and_then(|guard| {
            let cs = guard.as_ref()?;
            if cs.captured_at.elapsed() > Duration::from_millis(200) {
                return None;
            }
            let (pw, ph) = cs.img.dimensions();
            let dw_f = cs.display_rect.width().max(1) as f64;
            let dh_f = cs.display_rect.height().max(1) as f64;
            let sx = pw as f64 / dw_f;
            let sy = ph as f64 / dh_f;
            let px = (((cl - cs.display_rect.left).max(0) as f64) * sx).floor() as u32;
            let py = (((ct - cs.display_rect.top).max(0) as f64) * sy).floor() as u32;
            let rw = ((cw as f64 * sx).round() as u32).clamp(1, pw.saturating_sub(px).max(1));
            let rh = ((ch as f64 * sy).round() as u32).clamp(1, ph.saturating_sub(py).max(1));
            if px + rw <= pw && py + rh <= ph {
                Some(crop_imm(&cs.img, px, py, rw, rh).to_image())
            } else {
                None
            }
        })
    };

    let img = if let Some(sub) = cached_crop {
        sub
    } else {
        let rect_arg = format!("{},{},{},{}", cl, ct, cw, ch);
        run_screencapture(&["-x".to_string(), "-R".to_string(), rect_arg])?
    };

    let image_data_url = encode_jpeg_data_url(&img, 0, 92)?;
    Ok(CropCapture {
        crop_bounds: [cl, ct, cl + cw, ct + ch],
        image_data_url,
    })
}

/// Sample a small luma patch around `(x, y)` for before/after visual verification.
pub fn sample_region_luma(x: i32, y: i32, radius: i32) -> Option<Vec<u8>> {
    if !screen_recording_granted() {
        return None;
    }
    let r = radius.clamp(16, 128);
    let (dx, dy, dw, dh) = main_display_bounds();
    let cl = (x - r).max(dx);
    let ct = (y - r).max(dy);
    let cw = (r * 2).min((dx + dw) - cl).max(1);
    let ch = (r * 2).min((dy + dh) - ct).max(1);
    let rect_arg = format!("{},{},{},{}", cl, ct, cw, ch);
    let img = run_screencapture(&["-x".to_string(), "-R".to_string(), rect_arg]).ok()?;
    let small = resize_if_needed(img, 48);
    let raw = small.into_raw();
    let mut luma = Vec::with_capacity(raw.len() / 3);
    for px in raw.chunks_exact(3) {
        luma.push(((px[0] as u32 * 299 + px[1] as u32 * 587 + px[2] as u32 * 114 + 500) / 1000) as u8);
    }
    Some(luma)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_dimensions_preserving_aspect_ratio() {
        assert_eq!(scaled_dimensions(2880, 1800, 1440), (1440, 900));
        assert_eq!(scaled_dimensions(800, 600, 1440), (800, 600));
        assert_eq!(scaled_dimensions(1920, 1080, 0), (1920, 1080));
    }
}
