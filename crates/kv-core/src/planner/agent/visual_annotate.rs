use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};

/// Compact 5x7 pixel bitmap font for digits and coordinate punctuation (zero font deps).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x0E, 0x11, 0x01, 0x06, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        _ => [0x00; 7],
    }
}

fn blend_px(img: &mut RgbImage, x: i32, y: i32, color: [u8; 3], alpha: f32) {
    if x < 0 || y < 0 || x >= img.width() as i32 || y >= img.height() as i32 {
        return;
    }
    let p = img.get_pixel_mut(x as u32, y as u32);
    let inv = 1.0 - alpha;
    p[0] = (p[0] as f32 * inv + color[0] as f32 * alpha).round() as u8;
    p[1] = (p[1] as f32 * inv + color[1] as f32 * alpha).round() as u8;
    p[2] = (p[2] as f32 * inv + color[2] as f32 * alpha).round() as u8;
}

pub(super) fn fill_rect_alpha(
    img: &mut RgbImage,
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    color: [u8; 3],
    alpha: f32,
) {
    for dy in 0..h {
        for dx in 0..w {
            blend_px(img, x0 + dx, y0 + dy, color, alpha);
        }
    }
}

pub(super) fn draw_text_pill(
    img: &mut RgbImage,
    x: i32,
    y: i32,
    text: &str,
    fg: [u8; 3],
    bg: [u8; 3],
    scale: i32,
) {
    let char_w = 6 * scale;
    let text_w = (text.chars().count() as i32) * char_w - scale;
    let text_h = 7 * scale;
    let pad = 3;
    let box_w = text_w + pad * 2;
    let box_h = text_h + pad * 2;
    let bx = x.clamp(1, (img.width() as i32 - box_w - 1).max(1));
    let by = y.clamp(1, (img.height() as i32 - box_h - 1).max(1));

    fill_rect_alpha(img, bx, by, box_w, box_h, bg, 0.86);
    for (ci, ch) in text.chars().enumerate() {
        let rows = glyph_5x7(ch);
        let cx = bx + pad + (ci as i32) * char_w;
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = cx + rx * scale + sx;
                            let py = by + pad + (ry as i32) * scale + sy;
                            if px >= 0
                                && py >= 0
                                && px < img.width() as i32
                                && py < img.height() as i32
                            {
                                img.put_pixel(px as u32, py as u32, Rgb(fg));
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Draw a hollow high-contrast red crosshair (open 4px center so the glyph underneath stays visible).
fn draw_crosshair(img: &mut RgbImage, px: i32, py: i32, label: Option<&str>) {
    let arm = 16i32;
    let gap = 4i32;
    let white = [255, 255, 255];
    let red = [255, 42, 68];

    // White halo outline first for contrast on both dark and light UI themes.
    for d in gap..=arm {
        for off in -2..=2 {
            blend_px(img, px + d, py + off, white, 0.78);
            blend_px(img, px - d, py + off, white, 0.78);
            blend_px(img, px + off, py + d, white, 0.78);
            blend_px(img, px + off, py - d, white, 0.78);
        }
    }
    // Crisp 2px red crosshair arms.
    for d in gap..=arm {
        for off in 0..=1 {
            blend_px(img, px + d, py + off, red, 0.98);
            blend_px(img, px - d, py + off, red, 0.98);
            blend_px(img, px + off, py + d, red, 0.98);
            blend_px(img, px + off, py - d, red, 0.98);
        }
    }
    if let Some(txt) = label {
        let lx = if px + 14 + 68 < img.width() as i32 {
            px + 12
        } else {
            px - 74
        };
        let ly = if py + 12 + 20 < img.height() as i32 {
            py + 12
        } else {
            py - 24
        };
        draw_text_pill(img, lx, ly, txt, [255, 240, 240], [160, 18, 36], 1);
    }
}

fn decode_rgb(data_url: &str) -> Option<RgbImage> {
    let (_, b64) = data_url.split_once(";base64,")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    Some(image::load_from_memory(&bytes).ok()?.to_rgb8())
}

fn encode_jpeg_url(img: &RgbImage, quality: u8) -> Option<String> {
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode_image(img).ok()?;
    Some(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    ))
}

fn choose_tick_step(span: f64, target_ticks: usize) -> i32 {
    let raw = span / (target_ticks.max(2) as f64);
    for &step in &[10, 20, 25, 50, 100, 200] {
        if raw <= step as f64 {
            return step;
        }
    }
    200
}

/// Overlay exact window-normalized `0..1000` coordinate ticks (top cyan = X, left yellow = Y)
/// and optional last-pointer crosshair onto a 1:1 native zoomed crop without distorting pixels.
pub(super) fn annotate_zoom_crop(
    data_url: &str,
    win_bounds: [i32; 4],
    crop_bounds: [i32; 4],
    last_pointer: Option<(i32, i32)>,
) -> Option<String> {
    let [wl, wt, wr, wb] = win_bounds;
    let [cl, ct, cr, cb] = crop_bounds;
    let ww = (wr - wl) as f64;
    let wh = (wb - wt) as f64;
    let cw = (cr - cl) as f64;
    let ch = (cb - ct) as f64;
    if ww <= 1.0 || wh <= 1.0 || cw <= 1.0 || ch <= 1.0 {
        return None;
    }

    let mut img = decode_rgb(data_url)?;
    let iw = img.width() as i32;
    let ih = img.height() as i32;
    if iw < 64 || ih < 64 {
        return None;
    }

    let nx1 = ((cl - wl) as f64 * 1000.0 / ww).clamp(0.0, 1000.0);
    let ny1 = ((ct - wt) as f64 * 1000.0 / wh).clamp(0.0, 1000.0);
    let nx2 = ((cr - wl) as f64 * 1000.0 / ww).clamp(0.0, 1000.0);
    let ny2 = ((cb - wt) as f64 * 1000.0 / wh).clamp(0.0, 1000.0);

    let x_step = choose_tick_step((nx2 - nx1).max(1.0), 5);
    let y_step = choose_tick_step((ny2 - ny1).max(1.0), 6);

    let cyan = [40, 235, 255];
    let yellow = [255, 230, 60];
    let pill_bg = [12, 18, 32];

    // X ticks (top edge, cyan)
    let first_x = ((nx1 / x_step as f64).ceil() as i32) * x_step;
    let mut last_x_label_px = -100i32;
    let mut tx = first_x;
    while tx as f64 <= nx2 {
        let screen_x = wl as f64 + (tx as f64 / 1000.0) * ww;
        let px = ((screen_x - cl as f64) * (iw as f64 / cw)).round() as i32;
        if px >= 44 && px <= iw - 24 && (px - last_x_label_px) >= 68 {
            for y in 22..ih {
                if y % 4 != 0 {
                    blend_px(&mut img, px, y, cyan, 0.28);
                }
            }
            for y in 0..22 {
                blend_px(&mut img, px, y, cyan, 0.85);
            }
            let lbl = tx.to_string();
            draw_text_pill(&mut img, px - 18, 2, &lbl, cyan, pill_bg, 2);
            last_x_label_px = px;
        }
        tx += x_step;
    }

    // Y ticks (left edge, yellow)
    let first_y = ((ny1 / y_step as f64).ceil() as i32) * y_step;
    let mut last_y_label_py = -100i32;
    let mut ty = first_y;
    while ty as f64 <= ny2 {
        let screen_y = wt as f64 + (ty as f64 / 1000.0) * wh;
        let py = ((screen_y - ct as f64) * (ih as f64 / ch)).round() as i32;
        if py >= 26 && py <= ih - 18 && (py - last_y_label_py) >= 44 {
            for x in 46..iw {
                if x % 4 != 0 {
                    blend_px(&mut img, x, py, yellow, 0.28);
                }
            }
            for x in 0..46 {
                blend_px(&mut img, x, py, yellow, 0.85);
            }
            let lbl = ty.to_string();
            draw_text_pill(&mut img, 2, py - 9, &lbl, yellow, pill_bg, 2);
            last_y_label_py = py;
        }
        ty += y_step;
    }

    if let Some((lx, ly)) = last_pointer {
        let sx = wl as f64 + (lx.clamp(0, 1000) as f64 / 1000.0) * ww;
        let sy = wt as f64 + (ly.clamp(0, 1000) as f64 / 1000.0) * wh;
        let px = ((sx - cl as f64) * (iw as f64 / cw)).round() as i32;
        let py = ((sy - ct as f64) * (ih as f64 / ch)).round() as i32;
        if px >= 4 && px < iw - 4 && py >= 4 && py < ih - 4 {
            let lbl = format!("({},{})", lx, ly);
            draw_crosshair(&mut img, px, py, Some(&lbl));
        }
    }

    encode_jpeg_url(&img, 92)
}

pub(super) type ProcessedScreenshot = (String, Option<(u32, u32, Vec<u8>)>, bool);

pub(super) type ProcessedScreenshotWithSom = (
    String,
    Option<(u32, u32, Vec<u8>)>,
    bool,
    Vec<super::visual_som::SomCandidate>,
    Option<[i32; 4]>,
);

/// Single-pass RGB screenshot processor with optional on-demand pure-CPU Set-of-Mark overlay.
/// Extracts the unannotated grayscale buffer and optional bounded inner artboard/canvas box
/// BEFORE drawing rulers/crosshair/SoM badges so detectors operate on pristine pixels, and
/// encodes JPEG exactly once.
pub(crate) fn process_window_rgb_with_som(
    mut img: RgbImage,
    last_ptr: Option<(i32, i32)>,
    reanchor_w: u32,
    enable_som: bool,
) -> ProcessedScreenshotWithSom {
    let gray = super::reanchor::rgb_to_gray_downscaled(&img, reanchor_w);
    let canvas_box = super::reanchor::detect_inner_canvas_box(&img);
    let som_candidates = if enable_som {
        if let Some((gw, gh, ref gbuf)) = gray {
            let cands = super::visual_som::propose_som_candidates(gw, gh, gbuf, 24);
            super::visual_som::annotate_som_on_rgb(&mut img, &cands);
            cands
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let (w, h) = img.dimensions();
    if w >= 240 && h >= 160 {
        crate::grounding::overlay::draw_window_ruler_0_to_1000_in_place(&mut img);
    }
    let mut ptr_marked = false;
    if let Some((lx, ly)) = last_ptr {
        if w >= 64 && h >= 64 {
            let px = ((lx.clamp(0, 1000) as f64 / 1000.0) * (w as i32 - 1) as f64).round() as i32;
            let py = ((ly.clamp(0, 1000) as f64 / 1000.0) * (h as i32 - 1) as f64).round() as i32;
            let lbl = format!("({},{})", lx, ly);
            draw_crosshair(&mut img, px, py, Some(&lbl));
            ptr_marked = true;
        }
    }
    let encoded = encode_jpeg_url(&img, 86).unwrap_or_default();
    (encoded, gray, ptr_marked, som_candidates, canvas_box)
}

/// Single-pass screenshot processor from an encoded data URL (fallback when raw RGB is unavailable).
pub(super) fn process_window_screenshot_with_som(
    raw_data_url: &str,
    last_ptr: Option<(i32, i32)>,
    reanchor_w: u32,
    enable_som: bool,
) -> ProcessedScreenshotWithSom {
    let Some(img) = decode_rgb(raw_data_url) else {
        return (raw_data_url.to_string(), None, false, Vec::new(), None);
    };
    let (encoded, gray, ptr_marked, som_candidates, canvas_box) =
        process_window_rgb_with_som(img, last_ptr, reanchor_w, enable_som);
    let final_url = if encoded.is_empty() {
        raw_data_url.to_string()
    } else {
        encoded
    };
    (final_url, gray, ptr_marked, som_candidates, canvas_box)
}

/// Capture `target` and annotate in a single JPEG encode pass, using `capture_window_rgb`
/// when supported by the backend (skipping one full JPEG+base64 encode+decode round-trip)
/// and falling back transparently to `capture_window` + JPEG decoding otherwise.
pub(crate) async fn capture_and_process_window_with_som(
    backend: &dyn crate::types::DesktopBackend,
    target: &crate::types::WindowInfo,
    max_edge: u32,
    last_ptr: Option<(i32, i32)>,
    reanchor_w: u32,
    enable_som: bool,
) -> Option<ProcessedScreenshotWithSom> {
    if let Ok(Some((w, h, raw_rgb))) = backend.capture_window_rgb(target, max_edge).await {
        if let Some(img) = RgbImage::from_raw(w, h, raw_rgb) {
            let res = process_window_rgb_with_som(img, last_ptr, reanchor_w, enable_som);
            if !res.0.is_empty() {
                return Some(res);
            }
        }
    }
    let raw = backend.capture_window(target, max_edge).await.ok()?;
    if raw.is_empty() {
        return None;
    }
    let res = process_window_screenshot_with_som(&raw, last_ptr, reanchor_w, enable_som);
    (!res.0.is_empty()).then_some(res)
}

/// Single-pass screenshot processor: decodes `raw_data_url` ONCE into `RgbImage`, extracts
/// the unannotated grayscale `LastVisualFrame` buffer, draws the 0..1000 border rulers and
/// optional red last-pointer crosshair in-place, and encodes JPEG ONCE (eliminating 2 extra
/// JPEG decodes + 1 re-encode per screenshot).
pub(crate) fn process_window_screenshot_once(
    raw_data_url: &str,
    last_ptr: Option<(i32, i32)>,
    reanchor_w: u32,
) -> ProcessedScreenshot {
    let (encoded, gray, marked, _, _) =
        process_window_screenshot_with_som(raw_data_url, last_ptr, reanchor_w, false);
    (encoded, gray, marked)
}

/// Overlay a compact red crosshair at the most recent `click_point` / `hover` position on a
/// full window screenshot so the VLM can see where its last action landed and self-correct.
#[allow(dead_code)]
pub(super) fn annotate_last_pointer_on_screenshot(
    data_url: &str,
    last_x: i32,
    last_y: i32,
) -> Option<String> {
    let mut img = decode_rgb(data_url)?;
    let iw = img.width() as i32;
    let ih = img.height() as i32;
    if iw < 64 || ih < 64 {
        return None;
    }
    let px = ((last_x.clamp(0, 1000) as f64 / 1000.0) * (iw - 1) as f64).round() as i32;
    let py = ((last_y.clamp(0, 1000) as f64 / 1000.0) * (ih - 1) as f64).round() as i32;
    let lbl = format!("({},{})", last_x, last_y);
    draw_crosshair(&mut img, px, py, Some(&lbl));
    encode_jpeg_url(&img, 86)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageFormat;
    use std::io::Cursor;

    fn blank_png_url(w: u32, h: u32, fill: [u8; 3]) -> String {
        let img = RgbImage::from_pixel(w, h, Rgb(fill));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&buf)
        )
    }

    #[test]
    fn annotate_zoom_crop_draws_ruler_and_crosshair_without_resizing() {
        let url = blank_png_url(520, 520, [40, 44, 52]);
        let out = annotate_zoom_crop(&url, [0, 0, 1920, 1080], [0, 0, 520, 520], Some((135, 175)))
            .expect("should annotate zoom crop");
        assert!(out.starts_with("data:image/jpeg;base64,"));
        let decoded = decode_rgb(&out).expect("valid jpeg");
        assert_eq!(decoded.dimensions(), (520, 520));
        // Verify crosshair arm pixels around (135/1000*1920=259, 175/1000*1080=189) turned reddish
        let p = decoded.get_pixel(259 + 8, 189);
        assert!(
            p[0] > 180 && p[1] < 120,
            "expected red crosshair arm, got {:?}",
            p
        );
    }

    #[test]
    fn annotate_last_pointer_marks_crosshair_and_leaves_center_readable() {
        let url = blank_png_url(640, 360, [240, 240, 240]);
        let out = annotate_last_pointer_on_screenshot(&url, 500, 500).expect("should annotate");
        let decoded = decode_rgb(&out).expect("valid jpeg");
        assert_eq!(decoded.dimensions(), (640, 360));
        // Center pixel (320, 180) stays light (open hole), arm at (328, 180) is red
        let center = decoded.get_pixel(320, 180);
        let arm = decoded.get_pixel(328, 180);
        assert!(center[0] > 200 && center[1] > 200, "center={:?}", center);
        assert!(arm[0] > 180 && arm[1] < 110, "arm={:?}", arm);
    }

    #[test]
    fn process_window_screenshot_once_extracts_unannotated_gray_and_draws_ruler_and_crosshair() {
        let url = blank_png_url(640, 360, [240, 240, 240]);
        let (out, gray_opt, marked) = process_window_screenshot_once(&url, Some((500, 500)), 480);
        assert!(marked);
        let (gw, gh, gray) = gray_opt.expect("grayscale buffer extracted");
        assert_eq!(gw, 480);
        assert_eq!(gh, 270);
        // Grayscale buffer MUST be extracted BEFORE rulers/crosshair are drawn (all light ~240)
        assert!(gray.iter().all(|&p| p >= 230));
        // Output JPEG has minimal top 4px 500 tick (leaving tab bar unobstructed), bottom 500 notch, and red crosshair arm
        let decoded = decode_rgb(&out).expect("valid jpeg");
        let top_tick = decoded.get_pixel(320, 2);
        assert!(top_tick[0] > 170 && top_tick[1] < 110, "top_tick={:?}", top_tick);
        let tab_band = decoded.get_pixel(320, 14);
        assert!(
            tab_band[0] > 220 && tab_band[1] > 220 && tab_band[2] > 220,
            "tab_band={:?}",
            tab_band
        );
        let bottom_tick = decoded.get_pixel(320, 338);
        assert!(
            bottom_tick[0] > 170 && bottom_tick[1] < 110,
            "bottom_tick={:?}",
            bottom_tick
        );
        let arm = decoded.get_pixel(328, 180);
        assert!(arm[0] > 170 && arm[1] < 110, "arm={:?}", arm);
    }

    #[test]
    fn process_window_rgb_with_som_annotates_pristine_rgb_in_one_encode() {
        let img = RgbImage::from_pixel(640, 360, Rgb([236, 236, 236]));
        let (out, gray_opt, marked, som, _) =
            process_window_rgb_with_som(img, Some((500, 500)), 480, false);
        assert!(out.starts_with("data:image/jpeg;base64,"));
        assert!(marked);
        assert!(som.is_empty());
        let (gw, gh, gray) = gray_opt.expect("grayscale buffer extracted");
        assert_eq!((gw, gh), (480, 270));
        assert!(gray.iter().all(|&p| p >= 230));
        let decoded = decode_rgb(&out).expect("valid jpeg");
        assert_eq!(decoded.dimensions(), (640, 360));
        let top_tick = decoded.get_pixel(320, 2);
        assert!(top_tick[0] > 170 && top_tick[1] < 110, "top_tick={:?}", top_tick);
        let tab_band = decoded.get_pixel(320, 14);
        assert!(
            tab_band[0] > 220 && tab_band[1] > 220 && tab_band[2] > 220,
            "tab_band={:?}",
            tab_band
        );
        let bottom_tick = decoded.get_pixel(320, 338);
        assert!(
            bottom_tick[0] > 170 && bottom_tick[1] < 110,
            "bottom_tick={:?}",
            bottom_tick
        );
        let arm = decoded.get_pixel(328, 180);
        assert!(arm[0] > 170 && arm[1] < 110, "arm={:?}", arm);
    }
}
