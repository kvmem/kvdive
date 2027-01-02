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

/// Visual coordinate grounding overlay drawn onto the post-action screenshot sent to the VLM
/// (always AFTER pristine grayscale extraction so pixel-diff & SoM detectors see clean pixels).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PointerOverlay {
    /// Single `click_point` / hover target `(x, y)` in normalized `0..1000` window space.
    Point(i32, i32),
    /// `drag_point` trajectory `(x1, y1) -> (x2, y2)` in normalized `0..1000` window space.
    Drag { x1: i32, y1: i32, x2: i32, y2: i32 },
    /// `draw_path` stroke anchor endpoints `(start, end)` (capped at 4 strokes) in `0..1000` space.
    PathEndpoints(Vec<((i32, i32), (i32, i32))>),
}

impl PointerOverlay {
    /// Primary `(x, y)` anchor (end point for drag/draw, point itself for clicks) for zoom crops.
    pub(crate) fn primary_point(&self) -> Option<(i32, i32)> {
        match self {
            Self::Point(x, y) => Some((*x, *y)),
            Self::Drag { x2, y2, .. } => Some((*x2, *y2)),
            Self::PathEndpoints(eps) => eps.last().map(|(_, end)| *end),
        }
    }

    pub(crate) fn is_trajectory(&self) -> bool {
        matches!(self, Self::Drag { .. } | Self::PathEndpoints(_))
    }

    /// Extract a visual grounding overlay from a `click_point` / `drag_point` / `draw_path` receipt.
    pub(crate) fn from_tool_receipt(tool_name: &str, v: &serde_json::Value) -> Option<Self> {
        match tool_name {
            "click_point" => {
                let arr = v.get("clicked")?.as_array()?;
                let x = arr.first()?.as_i64()? as i32;
                let y = arr.get(1)?.as_i64()? as i32;
                Some(Self::Point(x, y))
            }
            "drag_point" => {
                let from = v.get("from")?.as_array()?;
                let to = v.get("to")?.as_array()?;
                let x1 = from.first()?.as_i64()? as i32;
                let y1 = from.get(1)?.as_i64()? as i32;
                let x2 = to.first()?.as_i64()? as i32;
                let y2 = to.get(1)?.as_i64()? as i32;
                Some(Self::Drag { x1, y1, x2, y2 })
            }
            "draw_path" => {
                let arr = v.get("stroke_endpoints")?.as_array()?;
                let mut eps = Vec::new();
                for pair in arr.iter().take(4) {
                    let pair_arr = pair.as_array()?;
                    let s = pair_arr.first()?.as_array()?;
                    let e = pair_arr.get(1)?.as_array()?;
                    let sx = s.first()?.as_i64()? as i32;
                    let sy = s.get(1)?.as_i64()? as i32;
                    let ex = e.first()?.as_i64()? as i32;
                    let ey = e.get(1)?.as_i64()? as i32;
                    eps.push(((sx, sy), (ex, ey)));
                }
                (!eps.is_empty()).then_some(Self::PathEndpoints(eps))
            }
            _ => None,
        }
    }

    pub(crate) fn to_receipt_json(&self) -> serde_json::Value {
        match self {
            Self::Point(x, y) => serde_json::json!({"x": x, "y": y}),
            Self::Drag { x1, y1, x2, y2 } => {
                serde_json::json!({"from": [x1, y1], "to": [x2, y2]})
            }
            Self::PathEndpoints(eps) => {
                let strokes: Vec<serde_json::Value> = eps
                    .iter()
                    .map(|((sx, sy), (ex, ey))| serde_json::json!([[sx, sy], [ex, ey]]))
                    .collect();
                serde_json::json!({"strokes": strokes})
            }
        }
    }
}

fn pointer_marker_enabled() -> bool {
    !std::env::var("DIVE_POINTER_MARKER")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off"))
        .unwrap_or(false)
}

/// Draw a hollow emerald-green start ring (open center so target stays visible).
fn draw_start_ring(img: &mut RgbImage, px: i32, py: i32, label: Option<&str>) {
    let white = [255, 255, 255];
    let green = [28, 226, 132];
    for dy in -11i32..=11 {
        for dx in -11i32..=11 {
            let d2 = dx * dx + dy * dy;
            if (56..=121).contains(&d2) {
                blend_px(img, px + dx, py + dy, white, 0.72);
            }
        }
    }
    for dy in -10i32..=10 {
        for dx in -10i32..=10 {
            let d2 = dx * dx + dy * dy;
            if (64..=100).contains(&d2) {
                blend_px(img, px + dx, py + dy, green, 0.96);
            }
        }
    }
    if let Some(txt) = label {
        let lx = if px + 14 + 68 < img.width() as i32 {
            px + 12
        } else {
            px - 74
        };
        let ly = if py - 24 >= 2 { py - 24 } else { py + 12 };
        draw_text_pill(img, lx, ly, txt, [235, 255, 245], [14, 118, 68], 1);
    }
}

/// Draw a thin dashed high-contrast connector between `(x1, y1)` and `(x2, y2)`.
fn draw_dashed_connector(img: &mut RgbImage, x1: i32, y1: i32, x2: i32, y2: i32, alpha: f32) {
    let dx = (x2 - x1) as f64;
    let dy = (y2 - y1) as f64;
    let dist = dx.hypot(dy);
    if dist < 14.0 {
        return;
    }
    let steps = dist.ceil() as i32;
    let white = [255, 255, 255];
    let amber = [255, 184, 38];
    for i in 10..(steps - 10) {
        if ((i / 6) & 1) == 1 {
            continue;
        }
        let t = i as f64 / steps as f64;
        let px = (x1 as f64 + dx * t).round() as i32;
        let py = (y1 as f64 + dy * t).round() as i32;
        blend_px(img, px, py - 1, white, alpha * 0.65);
        blend_px(img, px, py + 1, white, alpha * 0.65);
        blend_px(img, px, py, amber, alpha);
    }
}

fn norm_to_px(nx: i32, ny: i32, w: u32, h: u32) -> (i32, i32) {
    let px = ((nx.clamp(0, 1000) as f64 / 1000.0) * (w as i32 - 1) as f64).round() as i32;
    let py = ((ny.clamp(0, 1000) as f64 / 1000.0) * (h as i32 - 1) as f64).round() as i32;
    (px, py)
}

fn draw_pointer_overlay(img: &mut RgbImage, overlay: &PointerOverlay) -> bool {
    let (w, h) = img.dimensions();
    if w < 64 || h < 64 || !pointer_marker_enabled() {
        return false;
    }
    match overlay {
        PointerOverlay::Point(lx, ly) => {
            let (px, py) = norm_to_px(*lx, *ly, w, h);
            let lbl = format!("({},{})", lx, ly);
            draw_crosshair(img, px, py, Some(&lbl));
            true
        }
        PointerOverlay::Drag { x1, y1, x2, y2 } => {
            let (p1x, p1y) = norm_to_px(*x1, *y1, w, h);
            let (p2x, p2y) = norm_to_px(*x2, *y2, w, h);
            draw_dashed_connector(img, p1x, p1y, p2x, p2y, 0.72);
            let start_lbl = format!("({},{})", x1, y1);
            let end_lbl = format!("({},{})", x2, y2);
            draw_start_ring(img, p1x, p1y, Some(&start_lbl));
            draw_crosshair(img, p2x, p2y, Some(&end_lbl));
            true
        }
        PointerOverlay::PathEndpoints(eps) => {
            if eps.is_empty() {
                return false;
            }
            let last_idx = eps.len() - 1;
            for (idx, ((sx, sy), (ex, ey))) in eps.iter().take(4).enumerate() {
                let (p1x, p1y) = norm_to_px(*sx, *sy, w, h);
                let (p2x, p2y) = norm_to_px(*ex, *ey, w, h);
                draw_dashed_connector(img, p1x, p1y, p2x, p2y, 0.42);
                let show_lbl = idx == 0 || idx == last_idx;
                let s_lbl = show_lbl.then(|| format!("({},{})", sx, sy));
                let e_lbl = show_lbl.then(|| format!("({},{})", ex, ey));
                draw_start_ring(img, p1x, p1y, s_lbl.as_deref());
                draw_crosshair(img, p2x, p2y, e_lbl.as_deref());
            }
            true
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

pub(super) fn encode_jpeg_url(img: &RgbImage, quality: u8) -> Option<String> {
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
    last_ptr: Option<&PointerOverlay>,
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
    let ptr_marked = last_ptr.is_some_and(|ov| draw_pointer_overlay(&mut img, ov));
    let encoded = encode_jpeg_url(&img, 86).unwrap_or_default();
    (encoded, gray, ptr_marked, som_candidates, canvas_box)
}

/// Single-pass screenshot processor from an encoded data URL (fallback when raw RGB is unavailable).
pub(super) fn process_window_screenshot_with_som(
    raw_data_url: &str,
    last_ptr: Option<&PointerOverlay>,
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
    last_ptr: Option<&PointerOverlay>,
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
/// optional pointer/trajectory overlay in-place, and encodes JPEG ONCE (eliminating 2 extra
/// JPEG decodes + 1 re-encode per screenshot).
pub(crate) fn process_window_screenshot_once(
    raw_data_url: &str,
    last_ptr: Option<&PointerOverlay>,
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
        let ptr = PointerOverlay::Point(500, 500);
        let (out, gray_opt, marked) = process_window_screenshot_once(&url, Some(&ptr), 480);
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
        let ptr = PointerOverlay::Point(500, 500);
        let (out, gray_opt, marked, som, _) =
            process_window_rgb_with_som(img, Some(&ptr), 480, false);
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

    #[test]
    fn process_window_rgb_draws_drag_and_path_endpoints_after_pristine_gray() {
        let img = RgbImage::from_pixel(640, 360, Rgb([235, 235, 235]));
        let drag = PointerOverlay::Drag {
            x1: 250,
            y1: 420,
            x2: 750,
            y2: 420,
        };
        let (out, gray_opt, marked, _, _) =
            process_window_rgb_with_som(img, Some(&drag), 480, false);
        assert!(marked);
        let (_, _, gray) = gray_opt.expect("pristine gray");
        assert!(gray.iter().all(|&p| p >= 225));
        let decoded = decode_rgb(&out).expect("valid jpeg");
        // Start ring around x=160, y=151: ring pixel (169, 151) is greenish, center stays light.
        let start_center = decoded.get_pixel(160, 151);
        let start_ring = decoded.get_pixel(169, 151);
        assert!(
            start_center[0] > 200 && start_center[1] > 200,
            "start_center={:?}",
            start_center
        );
        assert!(
            start_ring[1] > 170 && start_ring[0] < 120,
            "expected green start ring, got {:?}",
            start_ring
        );
        // End crosshair around x=479, y=151: arm pixel (487, 151) is reddish.
        let end_arm = decoded.get_pixel(487, 151);
        assert!(
            end_arm[0] > 170 && end_arm[1] < 110,
            "expected red end crosshair, got {:?}",
            end_arm
        );

        let img2 = RgbImage::from_pixel(640, 360, Rgb([30, 36, 54]));
        let path = PointerOverlay::PathEndpoints(vec![((300, 600), (700, 600))]);
        let (out2, gray2, marked2, _, _) =
            process_window_rgb_with_som(img2, Some(&path), 480, false);
        assert!(marked2);
        assert!(gray2.expect("pristine gray").2.iter().all(|&p| p <= 50));
        let dec2 = decode_rgb(&out2).expect("valid jpeg");
        let e_arm2 = dec2.get_pixel(456, 216);
        assert!(
            e_arm2[0] > 170 && e_arm2[1] < 110,
            "expected red draw_path end crosshair, got {:?}",
            e_arm2
        );
    }

    #[test]
    fn pointer_overlay_from_tool_receipt_parses_click_drag_and_draw_path() {
        let click_v = serde_json::json!({"clicked": [412, 628]});
        assert_eq!(
            PointerOverlay::from_tool_receipt("click_point", &click_v),
            Some(PointerOverlay::Point(412, 628))
        );
        let drag_v = serde_json::json!({"from": [200, 650], "to": [550, 640], "visual_changed": true});
        assert_eq!(
            PointerOverlay::from_tool_receipt("drag_point", &drag_v),
            Some(PointerOverlay::Drag {
                x1: 200,
                y1: 650,
                x2: 550,
                y2: 640
            })
        );
        let draw_v = serde_json::json!({"stroke_endpoints": [[[180, 690], [490, 680]]]});
        let parsed = PointerOverlay::from_tool_receipt("draw_path", &draw_v).unwrap();
        assert_eq!(parsed.primary_point(), Some((490, 680)));
        assert!(parsed.is_trajectory());
    }
}
