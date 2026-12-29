use base64::Engine;
use image::imageops::FilterType;
use std::time::Instant;

/// Compact grayscale reference frame kept from the most recent window screenshot
/// so `click_point` can re-anchor clicks on moving UI targets right before mouse-down.
#[derive(Clone)]
pub(super) struct LastVisualFrame {
    pub window_id: String,
    pub width: u32,
    pub height: u32,
    pub gray: Vec<u8>,
    pub captured_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ReanchorMatch {
    pub x: i32,
    pub y: i32,
    pub zncc: f32,
    pub mad: f32,
    pub same_pos_mad: f32,
    pub disp_px: f32,
}

pub(crate) const REANCHOR_WORK_WIDTH: u32 = 480;

/// Convert an already-decoded `RgbImage` into a compact grayscale working buffer
/// without paying a second base64/JPEG decode roundtrip.
pub(super) fn rgb_to_gray_downscaled(
    rgb: &image::RgbImage,
    max_width: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let (w, h) = rgb.dimensions();
    if w < 32 || h < 32 {
        return None;
    }
    let mut luma_buf = Vec::with_capacity((w as usize) * (h as usize));
    for px in rgb.pixels() {
        let [r, g, b] = px.0;
        luma_buf.push(((r as u32 * 299 + g as u32 * 587 + b as u32 * 114 + 500) / 1000) as u8);
    }
    let luma = image::GrayImage::from_raw(w, h, luma_buf)?;
    if max_width > 0 && w > max_width {
        let nw = max_width;
        let nh = ((h as f64) * (nw as f64 / w as f64)).round().max(32.0) as u32;
        let resized = image::imageops::resize(&luma, nw, nh, FilterType::Triangle);
        Some((nw, nh, resized.into_raw()))
    } else {
        Some((w, h, luma.into_raw()))
    }
}

/// Fast local-ROI mean absolute luminance diff around `(norm_x, norm_y)` (0..1000) so
/// `click_point` detects small 20-36px icon/toggle/cursor updates in <1ms without
/// waiting 500ms for a whole-window coarse hash change.
pub(super) fn roi_visual_diff_mad(
    prev: &LastVisualFrame,
    cur_gray: &[u8],
    cw: u32,
    ch: u32,
    norm_x: i32,
    norm_y: i32,
) -> f32 {
    if prev.width < 32 || prev.height < 32 || cw < 32 || ch < 32 {
        return 0.0;
    }
    let aligned_owned;
    let cur: &[u8] = if cw == prev.width && ch == prev.height {
        cur_gray
    } else if let Some(v) = resize_gray_if_needed(cur_gray.to_vec(), cw, ch, prev.width, prev.height)
    {
        aligned_owned = v;
        &aligned_owned
    } else {
        return 0.0;
    };
    let w = prev.width as usize;
    let h = prev.height as usize;
    if prev.gray.len() != w * h || cur.len() != w * h {
        return 0.0;
    }
    let cx = ((norm_x.clamp(0, 1000) as f64 / 1000.0) * (w - 1) as f64).round() as i32;
    let cy = ((norm_y.clamp(0, 1000) as f64 / 1000.0) * (h - 1) as f64).round() as i32;
    let rx = ((w as f32) * 0.075).round().clamp(16.0, 40.0) as i32;
    let ry = ((h as f32) * 0.095).round().clamp(16.0, 40.0) as i32;
    let x0 = (cx - rx).max(0) as usize;
    let x1 = (cx + rx).min(w as i32 - 1) as usize;
    let y0 = (cy - ry).max(0) as usize;
    let y1 = (cy + ry).min(h as i32 - 1) as usize;
    let mut sum = 0u64;
    let mut cnt = 0u64;
    for y in y0..=y1 {
        let row = y * w;
        for x in x0..=x1 {
            sum += (prev.gray[row + x] as i32 - cur[row + x] as i32).unsigned_abs() as u64;
            cnt += 1;
        }
    }
    if cnt == 0 {
        0.0
    } else {
        sum as f32 / cnt as f32
    }
}

/// Fast whole-frame mean absolute luminance diff (subsampled by 2px) for scroll-edge detection.
pub(super) fn frame_visual_diff_mad(
    prev: &LastVisualFrame,
    cur_gray: &[u8],
    cw: u32,
    ch: u32,
) -> f32 {
    if prev.width < 32 || prev.height < 32 || cw < 32 || ch < 32 {
        return 0.0;
    }
    let aligned_owned;
    let cur: &[u8] = if cw == prev.width && ch == prev.height {
        cur_gray
    } else if let Some(v) = resize_gray_if_needed(cur_gray.to_vec(), cw, ch, prev.width, prev.height)
    {
        aligned_owned = v;
        &aligned_owned
    } else {
        return 0.0;
    };
    let w = prev.width as usize;
    let h = prev.height as usize;
    if prev.gray.len() != w * h || cur.len() != w * h {
        return 0.0;
    }
    let mut sum = 0u64;
    let mut cnt = 0u64;
    for y in (0..h).step_by(2) {
        let row = y * w;
        for x in (0..w).step_by(2) {
            sum += (prev.gray[row + x] as i32 - cur[row + x] as i32).unsigned_abs() as u64;
            cnt += 1;
        }
    }
    if cnt == 0 {
        0.0
    } else {
        sum as f32 / cnt as f32
    }
}

/// Decode a `data:image/...;base64,...` data URL into a compact grayscale working buffer.
pub(super) fn decode_data_url_to_gray(
    data_url: &str,
    max_width: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let (_, b64) = data_url.split_once(";base64,")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    let dyn_img = image::load_from_memory(&bytes).ok()?;
    let luma = dyn_img.to_luma8();
    let (w, h) = luma.dimensions();
    if w < 32 || h < 32 {
        return None;
    }
    if max_width > 0 && w > max_width {
        let nw = max_width;
        let nh = ((h as f64) * (nw as f64 / w as f64)).round().max(32.0) as u32;
        let resized = image::imageops::resize(&luma, nw, nh, FilterType::Triangle);
        Some((nw, nh, resized.into_raw()))
    } else {
        Some((w, h, luma.into_raw()))
    }
}

pub(super) fn resize_gray_if_needed(
    gray: Vec<u8>,
    w: u32,
    h: u32,
    target_w: u32,
    target_h: u32,
) -> Option<Vec<u8>> {
    if w == target_w && h == target_h {
        return Some(gray);
    }
    let img = image::GrayImage::from_raw(w, h, gray)?;
    Some(image::imageops::resize(&img, target_w, target_h, FilterType::Triangle).into_raw())
}

/// Re-anchor a normalized (0..1000) click coordinate against a fresh grayscale frame.
///
/// Safety guarantees:
/// - **Static fast-path**: if the target patch at `(norm_x, norm_y)` barely changed
///   (`same_pos_mad < 10.0`), returns `None` immediately (<0.1 ms) so static clicks are never shifted.
/// - **Texture guard**: ignores uniform/blank regions (`std < 10.0`).
/// - **Strict uniqueness**: requires high ZNCC (`>= 0.82`), low MAD (`<= 22.0` and
///   `<= 0.45 * same_pos_mad`), meaningful displacement (`>= 4 px` on the 480-wide grid),
///   and a clear margin over any distant rival peak so identical sibling controls are never confused.
pub(super) fn reanchor_point(
    ref_frame: &LastVisualFrame,
    cur_gray: &[u8],
    norm_x: i32,
    norm_y: i32,
) -> Option<ReanchorMatch> {
    let w = ref_frame.width as usize;
    let h = ref_frame.height as usize;
    if w < 48 || h < 48 || ref_frame.gray.len() != w * h || cur_gray.len() != w * h {
        return None;
    }

    let px =
        ((norm_x.clamp(0, 1000) as f64 / 1000.0) * (w.saturating_sub(1) as f64)).round() as i32;
    let py =
        ((norm_y.clamp(0, 1000) as f64 / 1000.0) * (h.saturating_sub(1) as f64)).round() as i32;

    // Tight patch (~84x52 px on 1920x1080) stays inside floating modal headers while
    // capturing distinctive button borders & label contrast.
    let rx = ((w as f32) * (10.0 / 480.0)).round().clamp(7.0, 14.0) as i32;
    let ry = ((w as f32) * (6.0 / 480.0)).round().clamp(5.0, 10.0) as i32;

    let x0 = (px - rx).max(0);
    let y0 = (py - ry).max(0);
    let x1 = (px + rx).min(w as i32 - 1);
    let y1 = (py + ry).min(h as i32 - 1);
    let pw = (x1 - x0 + 1) as usize;
    let ph = (y1 - y0 + 1) as usize;
    if pw < 11 || ph < 9 {
        return None;
    }

    let off_x = px - x0;
    let off_y = py - y0;
    let n = (pw * ph) as f64;

    // Extract reference template + compute mean, variance, and same-position MAD.
    let mut tmpl = Vec::with_capacity(pw * ph);
    let mut sum_t = 0.0f64;
    let mut same_sad = 0u64;
    for dy in 0..ph {
        let row_off = (y0 as usize + dy) * w + (x0 as usize);
        let r_row = &ref_frame.gray[row_off..row_off + pw];
        let c_row = &cur_gray[row_off..row_off + pw];
        for dx in 0..pw {
            let rv = r_row[dx];
            let cv = c_row[dx];
            tmpl.push(rv);
            sum_t += rv as f64;
            same_sad += rv.abs_diff(cv) as u64;
        }
    }
    let same_pos_mad = (same_sad as f64 / n) as f32;
    // Static UI fast-path: pixels at target did not move.
    if same_pos_mad < 10.0 {
        tracing::debug!(
            "reanchor skip: static same_pos_mad={:.1} at ({},{})",
            same_pos_mad,
            norm_x,
            norm_y
        );
        return None;
    }

    let mean_t = sum_t / n;
    let mut var_t = 0.0f64;
    let mut tmpl_zm = Vec::with_capacity(pw * ph);
    for &v in &tmpl {
        let d = v as f64 - mean_t;
        tmpl_zm.push(d as f32);
        var_t += d * d;
    }
    let std_t = (var_t / n).sqrt();
    if std_t < 10.0 {
        tracing::debug!(
            "reanchor skip: low texture std_t={:.1} same_pos_mad={:.1} at ({},{})",
            std_t,
            same_pos_mad,
            norm_x,
            norm_y
        );
        return None;
    }
    let norm_t = var_t.sqrt();

    let max_x = w - pw;
    let max_y = h - ph;

    // 2x2 box-downsampled coarse scan (step=1 on half-res grid) prevents sharp 1-px button borders
    // from spiking SAD under sub-grid offsets, while running in <1 ms in release mode.
    let hw = w / 2;
    let hh = h / 2;
    let hpw = (pw / 2).max(4);
    let hph = (ph / 2).max(3);
    if hw <= hpw || hh <= hph {
        return None;
    }
    let mut cur_half = vec![0u8; hw * hh];
    for y in 0..hh {
        let r0 = (2 * y) * w;
        let r1 = r0 + w;
        for x in 0..hw {
            let x2 = 2 * x;
            let sum = cur_gray[r0 + x2] as u16
                + cur_gray[r0 + x2 + 1] as u16
                + cur_gray[r1 + x2] as u16
                + cur_gray[r1 + x2 + 1] as u16;
            cur_half[y * hw + x] = (sum >> 2) as u8;
        }
    }
    let mut tmpl_half = vec![0u8; hpw * hph];
    for dy in 0..hph {
        let r0 = (2 * dy) * pw;
        let r1 = r0 + pw;
        for dx in 0..hpw {
            let x2 = 2 * dx;
            let sum = tmpl[r0 + x2] as u16
                + tmpl[r0 + x2 + 1] as u16
                + tmpl[r1 + x2] as u16
                + tmpl[r1 + x2 + 1] as u16;
            tmpl_half[dy * hpw + dx] = (sum >> 2) as u8;
        }
    }

    let h_max_x = hw - hpw;
    let h_max_y = hh - hph;
    let h_n = (hpw * hph) as f64;
    let max_coarse_sad = (42.0 * h_n) as u64;

    let mut coarse: Vec<(u64, usize, usize)> = Vec::with_capacity(128);
    for cy in 0..=h_max_y {
        for cx in 0..=h_max_x {
            let mut sad = 0u64;
            let mut abandoned = false;
            for dy in 0..hph {
                let c_row = &cur_half[(cy + dy) * hw + cx..(cy + dy) * hw + cx + hpw];
                let t_row = &tmpl_half[dy * hpw..(dy + 1) * hpw];
                for dx in 0..hpw {
                    sad += t_row[dx].abs_diff(c_row[dx]) as u64;
                }
                if sad > max_coarse_sad {
                    abandoned = true;
                    break;
                }
            }
            if !abandoned {
                coarse.push((sad, (cx * 2).min(max_x), (cy * 2).min(max_y)));
            }
        }
    }
    if coarse.is_empty() {
        tracing::debug!(
            "reanchor skip: coarse empty (same_pos_mad={:.1}, std_t={:.1}) at ({},{})",
            same_pos_mad,
            std_t,
            norm_x,
            norm_y
        );
        return None;
    }
    coarse.sort_unstable_by_key(|c| c.0);

    // Non-maximum suppression on coarse peaks (keep up to 8 separated peaks).
    let mut peaks: Vec<(usize, usize)> = Vec::with_capacity(8);
    for &(_, cx, cy) in &coarse {
        if peaks
            .iter()
            .all(|&(px0, py0)| cx.abs_diff(px0) >= 12 || cy.abs_diff(py0) >= 12)
        {
            peaks.push((cx, cy));
            if peaks.len() >= 8 {
                break;
            }
        }
    }

    let step = 3usize;

    // Fine 1-pixel ZNCC + MAD refinement around each candidate peak.
    let eval_pos = |cx: usize, cy: usize| -> (f32, f32) {
        let mut sum_c = 0.0f64;
        let mut sad = 0u64;
        for dy in 0..ph {
            let c_row = &cur_gray[(cy + dy) * w + cx..(cy + dy) * w + cx + pw];
            let t_row = &tmpl[dy * pw..(dy + 1) * pw];
            for dx in 0..pw {
                let cv = c_row[dx];
                sum_c += cv as f64;
                sad += t_row[dx].abs_diff(cv) as u64;
            }
        }
        let mean_c = sum_c / n;
        let mut dot = 0.0f64;
        let mut var_c = 0.0f64;
        for dy in 0..ph {
            let c_row = &cur_gray[(cy + dy) * w + cx..(cy + dy) * w + cx + pw];
            let tz_row = &tmpl_zm[dy * pw..(dy + 1) * pw];
            for dx in 0..pw {
                let dc = c_row[dx] as f64 - mean_c;
                dot += (tz_row[dx] as f64) * dc;
                var_c += dc * dc;
            }
        }
        let denom = norm_t * var_c.sqrt();
        let zncc = if denom > 1e-6 {
            (dot / denom) as f32
        } else {
            -1.0
        };
        let mad = (sad as f64 / n) as f32;
        (zncc, mad)
    };

    // Always include the local continuity neighborhood around (px, py) in candidate peaks
    // so an identical distant twin cannot crowd out the true nearby moving object in coarse top-8.
    let local_rx = 36i32;
    let local_ry = 36i32;
    let l_x0 = ((x0 - local_rx).max(0) as usize) / 2;
    let l_x1 = (((x0 + local_rx).min(max_x as i32).max(0)) as usize / 2).min(h_max_x);
    let l_y0 = ((y0 - local_ry).max(0) as usize) / 2;
    let l_y1 = (((y0 + local_ry).min(max_y as i32).max(0)) as usize / 2).min(h_max_y);
    let mut best_local_coarse: Option<(u64, usize, usize)> = None;
    for cy in l_y0..=l_y1 {
        for cx in l_x0..=l_x1 {
            let mut sad = 0u64;
            let mut abandoned = false;
            for dy in 0..hph {
                let c_row = &cur_half[(cy + dy) * hw + cx..(cy + dy) * hw + cx + hpw];
                let t_row = &tmpl_half[dy * hpw..(dy + 1) * hpw];
                for dx in 0..hpw {
                    sad += t_row[dx].abs_diff(c_row[dx]) as u64;
                }
                if sad > max_coarse_sad {
                    abandoned = true;
                    break;
                }
            }
            if !abandoned && best_local_coarse.is_none_or(|b| sad < b.0) {
                best_local_coarse = Some((sad, (cx * 2).min(max_x), (cy * 2).min(max_y)));
            }
        }
    }
    if let Some((_, lcx, lcy)) = best_local_coarse {
        if peaks
            .iter()
            .all(|&(px0, py0)| lcx.abs_diff(px0) >= 8 || lcy.abs_diff(py0) >= 8)
        {
            peaks.push((lcx, lcy));
        }
    }

    let mut refined: Vec<(f32, f32, usize, usize)> = Vec::with_capacity(peaks.len());
    for (pcx, pcy) in peaks {
        let mut best_local = (-1.0f32, 255.0f32, pcx, pcy);
        let ry_lo = pcy.saturating_sub(step);
        let ry_hi = (pcy + step).min(max_y);
        let rx_lo = pcx.saturating_sub(step);
        let rx_hi = (pcx + step).min(max_x);
        for cy in ry_lo..=ry_hi {
            for cx in rx_lo..=rx_hi {
                let (z, m) = eval_pos(cx, cy);
                if z > best_local.0 || ((z - best_local.0).abs() < 1e-4 && m < best_local.1) {
                    best_local = (z, m, cx, cy);
                }
            }
        }
        refined.push(best_local);
    }

    refined.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.total_cmp(&b.1)));

    // Stage 1 (Local continuity preference): when a moving target drifted continuously within
    // a tight local radius (4..36 px on the 480-wide grid, ~7.5% of window width) with strong
    // visual fidelity and NO competing rival peak inside the extended local zone (<= 56 px),
    // track that local continuous trajectory even if an identical clone exists far across the window.
    let local_valid: Vec<(f32, f32, usize, usize, f32)> = refined
        .iter()
        .filter_map(|&(z, m, rx0, ry0)| {
            if z < 0.85 || m > 20.0 || m > same_pos_mad * 0.45 {
                return None;
            }
            let cx = rx0 as i32 + off_x;
            let cy = ry0 as i32 + off_y;
            let disp = (((cx - px) as f32).powi(2) + ((cy - py) as f32).powi(2)).sqrt();
            (4.0..=36.0)
                .contains(&disp)
                .then_some((z, m, rx0, ry0, disp))
        })
        .collect();
    if let Some(&(lz, lm, lbx0, lby0, ldisp)) = local_valid.first() {
        let lbx = lbx0 as i32 + off_x;
        let lby = lby0 as i32 + off_y;
        let has_local_rival = refined.iter().any(|&(rz, _, rx0, ry0)| {
            let rbx = rx0 as i32 + off_x;
            let rby = ry0 as i32 + off_y;
            let from_orig = (((rbx - px) as f32).powi(2) + ((rby - py) as f32).powi(2)).sqrt();
            let from_best = (((rbx - lbx) as f32).powi(2) + ((rby - lby) as f32).powi(2)).sqrt();
            from_orig <= 56.0 && from_best >= 16.0 && rz >= lz - 0.05
        });
        if !has_local_rival {
            let nx = ((lbx as f64 / (w.saturating_sub(1) as f64)) * 1000.0)
                .round()
                .clamp(0.0, 1000.0) as i32;
            let ny = ((lby as f64 / (h.saturating_sub(1) as f64)) * 1000.0)
                .round()
                .clamp(0.0, 1000.0) as i32;
            return Some(ReanchorMatch {
                x: nx,
                y: ny,
                zncc: lz,
                mad: lm,
                same_pos_mad,
                disp_px: ldisp,
            });
        }
    }

    // Stage 2 (Global match with strict uniqueness gate): handles large jumps (e.g. a floating
    // dialog relocating across the screen) while rejecting ambiguous distant identical twins.
    let (best_zncc, best_mad, bx0, by0) = *refined.first()?;

    if best_zncc < 0.82 || best_mad > 22.0 || best_mad > same_pos_mad * 0.45 {
        tracing::debug!(
            "reanchor skip: weak match zncc={:.3} mad={:.1} same_pos_mad={:.1} at ({},{})",
            best_zncc,
            best_mad,
            same_pos_mad,
            norm_x,
            norm_y
        );
        return None;
    }

    let bx = bx0 as i32 + off_x;
    let by = by0 as i32 + off_y;
    let disp_px = (((bx - px) as f32).powi(2) + ((by - py) as f32).powi(2)).sqrt();
    if disp_px < 4.0 {
        tracing::debug!(
            "reanchor skip: small disp={:.1} zncc={:.3} at ({},{})",
            disp_px,
            best_zncc,
            norm_x,
            norm_y
        );
        return None;
    }

    // Uniqueness check: reject if a distant rival peak matches almost as well (identical sibling buttons).
    for &(rz, _, rx0, ry0) in refined.iter().skip(1) {
        let rbx = rx0 as i32 + off_x;
        let rby = ry0 as i32 + off_y;
        let dist = (((rbx - bx) as f32).powi(2) + ((rby - by) as f32).powi(2)).sqrt();
        if dist >= 16.0 && rz >= best_zncc - 0.05 {
            tracing::debug!(
                "reanchor skip: rival peak dist={:.1} rz={:.3} best={:.3} at ({},{})",
                dist,
                rz,
                best_zncc,
                norm_x,
                norm_y
            );
            return None;
        }
    }

    let nx = ((bx as f64 / (w.saturating_sub(1) as f64)) * 1000.0)
        .round()
        .clamp(0.0, 1000.0) as i32;
    let ny = ((by as f64 / (h.saturating_sub(1) as f64)) * 1000.0)
        .round()
        .clamp(0.0, 1000.0) as i32;

    Some(ReanchorMatch {
        x: nx,
        y: ny,
        zncc: best_zncc,
        mad: best_mad,
        same_pos_mad,
        disp_px,
    })
}

/// High-resolution (e.g. `480px`-wide) grayscale change detector for pointer drags.
/// Catches small canvas text/icon/slider/card moves that vanish in a coarse `48x32` luma grid,
/// while rejecting static noise and isolated `<= 4x4` cursor/caret artifacts.
pub fn detect_drag_visual_change(w: u32, h: u32, before: &[u8], after: &[u8]) -> (bool, usize) {
    let expected = (w as usize).saturating_mul(h as usize);
    if expected == 0 || before.len() != expected || after.len() != expected {
        return (false, 0);
    }
    let wu = w as usize;
    let hu = h as usize;
    let mut changed = 0usize;
    let mut min_x = wu;
    let mut max_x = 0usize;
    let mut min_y = hu;
    let mut max_y = 0usize;
    for y in 0..hu {
        let row = y * wu;
        for x in 0..wu {
            let d = before[row + x].abs_diff(after[row + x]);
            if d >= 20 {
                changed += 1;
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }
    if changed < 16 {
        return (false, changed);
    }
    let span_x = max_x - min_x + 1;
    let span_y = max_y - min_y + 1;
    let cursor_only = changed <= 24 && span_x <= 5 && span_y <= 5;
    (!cursor_only && (span_x >= 6 || span_y >= 6), changed)
}

/// Sensitive stroke visual-change detector for `draw_path`.
/// Uses a lower luminance threshold (`>= 8`) with a wider spatial span (`>= 10` px on the
/// `480px`-wide working grid) so thin high-luminance strokes (e.g. yellow/cyan/pastel brush on
/// white canvas, whose luma delta drops to ~10-18 after downscaling) are reliably detected while
/// still rejecting static frames and tiny cursor artifacts.
pub fn detect_stroke_visual_change(w: u32, h: u32, before: &[u8], after: &[u8]) -> (bool, usize) {
    let expected = (w as usize).saturating_mul(h as usize);
    if expected == 0 || before.len() != expected || after.len() != expected {
        return (false, 0);
    }
    let wu = w as usize;
    let hu = h as usize;
    let mut changed = 0usize;
    let mut min_x = wu;
    let mut max_x = 0usize;
    let mut min_y = hu;
    let mut max_y = 0usize;
    for y in 0..hu {
        let row = y * wu;
        for x in 0..wu {
            let d = before[row + x].abs_diff(after[row + x]);
            if d >= 8 {
                changed += 1;
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }
    if changed < 12 {
        return (false, changed);
    }
    let span_x = max_x - min_x + 1;
    let span_y = max_y - min_y + 1;
    let cursor_only = changed <= 28 && span_x <= 6 && span_y <= 6;
    (!cursor_only && (span_x >= 10 || span_y >= 10), changed)
}

/// Bounds-aware stroke visual-change detector for `draw_path`.
/// Projects normalized `0..1000` `stroke_bounds` (`[x1, y1, x2, y2]`) onto the working gray image
/// (padded by 3 work pixels) so unrelated UI/status-bar updates outside the drawn region cannot
/// mask missing strokes, while small intended strokes inside the target region are still detected.
/// Falls back cleanly to whole-window `detect_stroke_visual_change` when bounds are degenerate.
pub fn detect_stroke_visual_change_in_bounds(
    w: u32,
    h: u32,
    before: &[u8],
    after: &[u8],
    stroke_bounds: [i32; 4],
) -> (bool, usize) {
    let expected = (w as usize).saturating_mul(h as usize);
    if expected == 0 || before.len() != expected || after.len() != expected {
        return (false, 0);
    }
    let [bx1, by1, bx2, by2] = stroke_bounds;
    let degenerate = w < 4
        || h < 4
        || bx1 > bx2
        || by1 > by2
        || (bx1 == bx2 && by1 == by2)
        || bx2 < 0
        || by2 < 0
        || bx1 > 1000
        || by1 > 1000;
    if degenerate {
        return detect_stroke_visual_change(w, h, before, after);
    }

    let wu = w as usize;
    let hu = h as usize;
    let pad: usize = 3;
    let max_x_f = (wu - 1) as f64;
    let max_y_f = (hu - 1) as f64;
    let rx0 = ((bx1.clamp(0, 1000) as f64 / 1000.0) * max_x_f).floor() as usize;
    let ry0 = ((by1.clamp(0, 1000) as f64 / 1000.0) * max_y_f).floor() as usize;
    let rx1 = ((bx2.clamp(0, 1000) as f64 / 1000.0) * max_x_f).ceil() as usize;
    let ry1 = ((by2.clamp(0, 1000) as f64 / 1000.0) * max_y_f).ceil() as usize;
    let x0 = rx0.saturating_sub(pad).min(wu - 1);
    let y0 = ry0.saturating_sub(pad).min(hu - 1);
    let x1 = rx1.saturating_add(pad).min(wu - 1);
    let y1 = ry1.saturating_add(pad).min(hu - 1);

    let mut changed = 0usize;
    let mut min_x = wu;
    let mut max_x = 0usize;
    let mut min_y = hu;
    let mut max_y = 0usize;
    for y in y0..=y1 {
        let row = y * wu;
        for x in x0..=x1 {
            let d = before[row + x].abs_diff(after[row + x]);
            if d >= 8 {
                changed += 1;
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }

    let stroke_span = (rx1.saturating_sub(rx0) + 1).max(ry1.saturating_sub(ry0) + 1);
    let (min_changed, min_span) = if stroke_span >= 12 { (12, 10) } else { (8, 7) };
    if changed < min_changed {
        return (false, changed);
    }
    let span_x = max_x - min_x + 1;
    let span_y = max_y - min_y + 1;
    let cursor_only = changed <= 28 && span_x <= 6 && span_y <= 6;
    (!cursor_only && (span_x >= min_span || span_y >= min_span), changed)
}

/// Pure-CV inner artboard/paper detector (<0.4 ms, zero app hardcoding).
/// Detects a crisp rectangular pure-white drawing sheet / slide / artboard sitting inside a
/// darker or tinted workspace surround (e.g. Windows Paint, PowerPoint, LibreOffice Impress,
/// GIMP, Photoshop, Canva), returning its normalized `0..1000` `[x1, y1, x2, y2]` bounds.
/// Returns `None` on full-white pages, browsers, terminals, or windows without a bounded sheet.
pub fn detect_inner_canvas_box(rgb: &image::RgbImage) -> Option<[i32; 4]> {
    let (w, h) = rgb.dimensions();
    if w < 240 || h < 160 {
        return None;
    }
    const GW: usize = 200;
    const GH: usize = 125;
    let is_paper = |p: [u8; 3]| -> bool {
        let mn = p[0].min(p[1]).min(p[2]);
        let mx = p[0].max(p[1]).max(p[2]);
        mn >= 252 && (mx - mn) <= 3
    };
    let mut grid = vec![false; GW * GH];
    for gy in 0..GH {
        let sy = ((gy * (h as usize)) / GH).min(h as usize - 1) as u32;
        for gx in 0..GW {
            let sx = ((gx * (w as usize)) / GW).min(w as usize - 1) as u32;
            grid[gy * GW + gx] = is_paper(rgb.get_pixel(sx, sy).0);
        }
    }
    let y0 = (GH * 22) / 100;
    let y1 = (GH * 92) / 100;
    let x0 = (GW * 6) / 100;
    let x1 = (GW * 94) / 100;

    // Reject windows whose outer workspace border is already pure white (full-bleed web/doc views).
    let mut border_white = 0usize;
    let mut border_tot = 0usize;
    for x in x0..x1 {
        border_white += usize::from(grid[y0 * GW + x]) + usize::from(grid[(y1 - 1) * GW + x]);
        border_tot += 2;
    }
    for y in y0..y1 {
        border_white += usize::from(grid[y * GW + x0]) + usize::from(grid[y * GW + (x1 - 1)]);
        border_tot += 2;
    }
    if border_tot == 0 || (border_white as f32 / border_tot as f32) > 0.30 {
        return None;
    }

    // Connected-component flood fill for the largest pure-white interior sheet.
    let mut vis = vec![false; GW * GH];
    let mut stack: Vec<(usize, usize)> = Vec::with_capacity(512);
    let mut best: Option<(usize, usize, usize, usize, usize, usize)> = None;
    for sy in y0..y1 {
        for sx in x0..x1 {
            let idx = sy * GW + sx;
            if vis[idx] || !grid[idx] {
                continue;
            }
            vis[idx] = true;
            stack.clear();
            stack.push((sx, sy));
            let mut cnt = 0usize;
            let (mut minx, mut maxx) = (sx, sx);
            let (mut miny, mut maxy) = (sy, sy);
            while let Some((cx, cy)) = stack.pop() {
                cnt += 1;
                if cx < minx {
                    minx = cx;
                }
                if cx > maxx {
                    maxx = cx;
                }
                if cy < miny {
                    miny = cy;
                }
                if cy > maxy {
                    maxy = cy;
                }
                if cx > x0 {
                    let ni = cy * GW + (cx - 1);
                    if !vis[ni] && grid[ni] {
                        vis[ni] = true;
                        stack.push((cx - 1, cy));
                    }
                }
                if cx + 1 < x1 {
                    let ni = cy * GW + (cx + 1);
                    if !vis[ni] && grid[ni] {
                        vis[ni] = true;
                        stack.push((cx + 1, cy));
                    }
                }
                if cy > y0 {
                    let ni = (cy - 1) * GW + cx;
                    if !vis[ni] && grid[ni] {
                        vis[ni] = true;
                        stack.push((cx, cy - 1));
                    }
                }
                if cy + 1 < y1 {
                    let ni = (cy + 1) * GW + cx;
                    if !vis[ni] && grid[ni] {
                        vis[ni] = true;
                        stack.push((cx, cy + 1));
                    }
                }
            }
            let area = (maxx - minx + 1) * (maxy - miny + 1);
            if best.is_none_or(|b| area > b.0) {
                best = Some((area, cnt, minx, miny, maxx, maxy));
            }
        }
    }

    let (area, cnt, bx0, by0, bx1, by1) = best?;
    let bw = bx1 - bx0 + 1;
    let bh = by1 - by0 + 1;
    let frac = area as f32 / (GW * GH) as f32;
    let fill = cnt as f32 / area.max(1) as f32;
    if bw < 24 || bh < 18 || !(0.06..=0.72).contains(&frac) || fill < 0.35 {
        return None;
    }

    // Verify rectangular sheet perimeter (inset by 1 cell so border handles/shadows don't skew).
    let mut edge_hits = 0usize;
    let mut edge_tot = 0usize;
    for x in (bx0 + 1)..bx1 {
        edge_hits += usize::from(grid[(by0 + 1) * GW + x]) + usize::from(grid[(by1 - 1) * GW + x]);
        edge_tot += 2;
    }
    for y in (by0 + 1)..by1 {
        edge_hits += usize::from(grid[y * GW + (bx0 + 1)]) + usize::from(grid[y * GW + (bx1 - 1)]);
        edge_tot += 2;
    }
    if edge_tot == 0 || (edge_hits as f32 / edge_tot as f32) < 0.70 {
        return None;
    }

    let nx1 = ((bx0 as f64 * 1000.0) / GW as f64).round() as i32;
    let ny1 = ((by0 as f64 * 1000.0) / GH as f64).round() as i32;
    let nx2 = (((bx1 + 1) as f64 * 1000.0) / GW as f64).round() as i32;
    let ny2 = (((by1 + 1) as f64 * 1000.0) / GH as f64).round() as i32;
    Some([
        nx1.clamp(0, 1000),
        ny1.clamp(0, 1000),
        nx2.clamp(0, 1000),
        ny2.clamp(0, 1000),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw_modal(buf: &mut [u8], w: usize, h: usize, mx: usize, my: usize) {
        // Dark backdrop with subtle horizontal stripes (simulated background text)
        for y in 0..h {
            for x in 0..w {
                buf[y * w + x] = if (y / 8) % 2 == 0 { 110 } else { 125 };
            }
        }
        // White modal card 80x55 with dark border and distinct Close button at top-right
        let mw = 80usize;
        let mh = 55usize;
        for dy in 0..mh {
            for dx in 0..mw {
                let x = mx + dx;
                let y = my + dy;
                if x < w && y < h {
                    let is_border = dx < 2 || dx >= mw - 2 || dy < 2 || dy >= mh - 2;
                    buf[y * w + x] = if is_border { 30 } else { 248 };
                }
            }
        }
        // Distinct Close button (18x10) inside top-right of modal with an "X"-like pattern
        let bx = mx + mw - 22;
        let by = my + 5;
        for dy in 0..10 {
            for dx in 0..18 {
                let x = bx + dx;
                let y = by + dy;
                if x < w && y < h {
                    let border = dx == 0 || dx == 17 || dy == 0 || dy == 9;
                    let glyph = (5..=12).contains(&dx) && (dy == 3 || dy == 6 || dx == 5 + dy);
                    buf[y * w + x] = if border {
                        70
                    } else if glyph {
                        20
                    } else {
                        220
                    };
                }
            }
        }
    }

    #[test]
    fn static_frame_returns_none_without_shifting() {
        let (w, h) = (480usize, 270usize);
        let mut frame = vec![0u8; w * h];
        draw_modal(&mut frame, w, h, 80, 70);
        let ref_f = LastVisualFrame {
            window_id: "w1".into(),
            width: w as u32,
            height: h as u32,
            gray: frame.clone(),
            captured_at: Instant::now(),
        };
        // Center of Close button: (80 + 80 - 22 + 9, 70 + 5 + 5) = (147, 80)
        let nx = (147.0_f64 / 479.0 * 1000.0).round() as i32;
        let ny = (80.0_f64 / 269.0 * 1000.0).round() as i32;
        assert!(reanchor_point(&ref_f, &frame, nx, ny).is_none());
    }

    #[test]
    fn moving_modal_reanchors_within_2px() {
        let (w, h) = (480usize, 270usize);
        let mut f1 = vec![0u8; w * h];
        let mut f2 = vec![0u8; w * h];
        draw_modal(&mut f1, w, h, 80, 70);
        // Modal drifted +95 px right, +58 px down (simulating ~380x230 px drift on 1920x1080)
        draw_modal(&mut f2, w, h, 175, 128);
        let ref_f = LastVisualFrame {
            window_id: "w1".into(),
            width: w as u32,
            height: h as u32,
            gray: f1,
            captured_at: Instant::now(),
        };
        let old_nx = (147.0_f64 / 479.0 * 1000.0).round() as i32;
        let old_ny = (80.0_f64 / 269.0 * 1000.0).round() as i32;
        let expected_nx = ((147.0_f64 + 95.0) / 479.0 * 1000.0).round() as i32;
        let expected_ny = ((80.0_f64 + 58.0) / 269.0 * 1000.0).round() as i32;
        let m =
            reanchor_point(&ref_f, &f2, old_nx, old_ny).expect("should re-anchor moving button");
        assert!(
            (m.x - expected_nx).abs() <= 4 && (m.y - expected_ny).abs() <= 5,
            "got ({}, {}) expected ({}, {})",
            m.x,
            m.y,
            expected_nx,
            expected_ny
        );
        assert!(m.zncc >= 0.90, "zncc={}", m.zncc);
    }

    #[test]
    fn identical_twin_buttons_rejected_by_uniqueness_gate() {
        let (w, h) = (480usize, 270usize);
        let mut f1 = vec![0u8; w * h];
        let mut f2 = vec![0u8; w * h];
        draw_modal(&mut f1, w, h, 60, 60);
        // Put TWO identical modals in f2 at different places; neither was at (60, 60)
        draw_modal(&mut f2, w, h, 180, 60);
        // Stamp a second identical modal on f2
        let mut tmp = vec![0u8; w * h];
        draw_modal(&mut tmp, w, h, 310, 140);
        for y in 140..195 {
            for x in 310..390 {
                f2[y * w + x] = tmp[y * w + x];
            }
        }
        let ref_f = LastVisualFrame {
            window_id: "w1".into(),
            width: w as u32,
            height: h as u32,
            gray: f1,
            captured_at: Instant::now(),
        };
        let old_nx = (127.0_f64 / 479.0 * 1000.0).round() as i32;
        let old_ny = (70.0_f64 / 269.0 * 1000.0).round() as i32;
        assert!(
            reanchor_point(&ref_f, &f2, old_nx, old_ny).is_none(),
            "ambiguous twin matches must be rejected"
        );
    }

    #[test]
    fn moving_target_tracks_local_continuity_despite_distant_identical_twin() {
        let (w, h) = (480usize, 270usize);
        let stamp = |buf: &mut [u8], mx: usize, my: usize| {
            let mut tmp = vec![0u8; w * h];
            draw_modal(&mut tmp, w, h, mx, my);
            for y in my..(my + 55).min(h) {
                for x in mx..(mx + 80).min(w) {
                    buf[y * w + x] = tmp[y * w + x];
                }
            }
        };
        let mut f1 = vec![0u8; w * h];
        draw_modal(&mut f1, w, h, 60, 50);
        stamp(&mut f1, 290, 50);

        let mut f2 = vec![0u8; w * h];
        // Distant twin moved +10px down; target at (290, 50) moved +14px down
        draw_modal(&mut f2, w, h, 60, 60);
        stamp(&mut f2, 290, 64);

        let ref_f = LastVisualFrame {
            window_id: "w1".into(),
            width: w as u32,
            height: h as u32,
            gray: f1,
            captured_at: Instant::now(),
        };
        // Aim at Close button of right target: (290 + 80 - 22 + 9, 50 + 5 + 5) = (357, 60)
        let old_nx = (357.0_f64 / 479.0 * 1000.0).round() as i32;
        let old_ny = (60.0_f64 / 269.0 * 1000.0).round() as i32;
        let expected_nx = (357.0_f64 / 479.0 * 1000.0).round() as i32;
        let expected_ny = (74.0_f64 / 269.0 * 1000.0).round() as i32;

        let m = reanchor_point(&ref_f, &f2, old_nx, old_ny)
            .expect("should track local continuous motion despite distant twin");
        assert!(
            (m.x - expected_nx).abs() <= 4 && (m.y - expected_ny).abs() <= 5,
            "got ({}, {}) expected ({}, {})",
            m.x,
            m.y,
            expected_nx,
            expected_ny
        );
    }

    #[test]
    fn detect_drag_visual_change_catches_small_label_move_and_ignores_cursor() {
        let (w, h) = (480u32, 288u32);
        let base = vec![245u8; (w * h) as usize];
        // Static frame -> false
        assert_eq!(detect_drag_visual_change(w, h, &base, &base), (false, 0));

        // Tiny 4x4 cursor artifact -> false
        let mut cursor = base.clone();
        for y in 100..104 {
            for x in 200..204 {
                cursor[y * (w as usize) + x] = 30;
            }
        }
        assert!(!detect_drag_visual_change(w, h, &base, &cursor).0);

        // Small 14x4 dark text label moved down 10px -> true
        let mut before = base.clone();
        let mut after = base;
        for y in 150..154 {
            for x in 300..314 {
                before[y * (w as usize) + x] = 30;
            }
        }
        for y in 160..164 {
            for x in 300..314 {
                after[y * (w as usize) + x] = 30;
            }
        }
        let (changed, px) = detect_drag_visual_change(w, h, &before, &after);
        assert!(changed, "moved text label should be detected (px={})", px);
        assert!(px >= 100);
    }

    #[test]
    fn roi_and_frame_visual_diff_mad_detect_local_toggle_and_scroll_motion() {
        let (w, h) = (480u32, 270u32);
        let base = vec![200u8; (w * h) as usize];
        let prev = LastVisualFrame {
            window_id: "w1".into(),
            width: w,
            height: h,
            gray: base.clone(),
            captured_at: Instant::now(),
        };
        assert_eq!(roi_visual_diff_mad(&prev, &base, w, h, 500, 500), 0.0);
        assert_eq!(frame_visual_diff_mad(&prev, &base, w, h), 0.0);

        // Local 24x24 icon toggle near (500, 500) -> high ROI MAD, tiny frame MAD
        let mut toggled = base.clone();
        for y in 125..149 {
            for x in 228..252 {
                toggled[y * (w as usize) + x] = 40;
            }
        }
        let roi_mad = roi_visual_diff_mad(&prev, &toggled, w, h, 500, 500);
        assert!(roi_mad >= 15.0, "expected local ROI diff >= 15, got {}", roi_mad);
        // Far away ROI unaffected
        assert_eq!(roi_visual_diff_mad(&prev, &toggled, w, h, 100, 100), 0.0);
    }

    #[test]
    fn detect_inner_canvas_box_finds_artboard_and_ignores_full_white_pages() {
        // Simulated Paint/slide window: warm light-gray surround (243,245,244) with white artboard
        // spanning normalized [300, 384, 700, 776]
        let mut paint = image::RgbImage::from_pixel(400, 250, image::Rgb([243, 245, 244]));
        for y in 96..194 {
            for x in 120..280 {
                paint.put_pixel(x, y, image::Rgb([255, 255, 255]));
            }
        }
        let cb = detect_inner_canvas_box(&paint).expect("expected artboard box");
        assert!((cb[0] - 300).abs() <= 10, "cb={:?}", cb);
        assert!((cb[1] - 384).abs() <= 10, "cb={:?}", cb);
        assert!((cb[2] - 700).abs() <= 10, "cb={:?}", cb);
        assert!((cb[3] - 776).abs() <= 10, "cb={:?}", cb);

        // Full-white browser page must return None (zero false positives)
        let web = image::RgbImage::from_pixel(400, 250, image::Rgb([255, 255, 255]));
        assert_eq!(detect_inner_canvas_box(&web), None);
    }

    #[test]
    fn detect_stroke_visual_change_in_bounds_checks_roi_ignores_outside_noise_and_falls_back() {
        let (w, h) = (480u32, 270u32);
        let base = vec![250u8; (w * h) as usize];

        // 1. Unrelated status-bar / toolbar flicker outside stroke_bounds [300, 300, 600, 600]
        //    must NOT count as drawn strokes, even though whole-window detector sees it.
        let mut outside_flicker = base.clone();
        for y in 252..264 {
            for x in 20..90 {
                outside_flicker[y * (w as usize) + x] = 60;
            }
        }
        assert!(detect_stroke_visual_change(w, h, &base, &outside_flicker).0);
        assert_eq!(
            detect_stroke_visual_change_in_bounds(w, h, &base, &outside_flicker, [300, 300, 600, 600]),
            (false, 0)
        );

        // 2. Thin pastel stroke inside stroke_bounds (delta=14) IS detected.
        let mut in_bounds = base.clone();
        for x in 160..220 {
            in_bounds[120 * (w as usize) + x] = 236;
            in_bounds[121 * (w as usize) + x] = 236;
        }
        let (changed, px) =
            detect_stroke_visual_change_in_bounds(w, h, &base, &in_bounds, [330, 440, 460, 460]);
        assert!(changed, "in-bounds stroke should be detected (px={})", px);
        assert!(px >= 100);

        // 3. Small 5x5 cursor artifact inside stroke_bounds is rejected.
        let mut cursor_only = base.clone();
        for y in 120..125 {
            for x in 180..185 {
                cursor_only[y * (w as usize) + x] = 40;
            }
        }
        assert!(
            !detect_stroke_visual_change_in_bounds(w, h, &base, &cursor_only, [350, 420, 420, 480])
                .0
        );

        // 4. Compact intended stroke (~8 work px) inside tight bounds IS detected.
        let mut compact = base.clone();
        for x in 200..208 {
            compact[100 * (w as usize) + x] = 180;
            compact[101 * (w as usize) + x] = 180;
        }
        let (compact_ok, compact_px) =
            detect_stroke_visual_change_in_bounds(w, h, &base, &compact, [416, 370, 434, 376]);
        assert!(
            compact_ok,
            "compact stroke inside tight bounds should be detected (px={})",
            compact_px
        );

        // 5. Degenerate bounds fall back cleanly to whole-window detector.
        assert_eq!(
            detect_stroke_visual_change_in_bounds(w, h, &base, &outside_flicker, [1000, 1000, 0, 0]),
            detect_stroke_visual_change(w, h, &base, &outside_flicker)
        );
        assert_eq!(
            detect_stroke_visual_change_in_bounds(w, h, &base, &outside_flicker, [500, 500, 500, 500]),
            detect_stroke_visual_change(w, h, &base, &outside_flicker)
        );
    }
}
