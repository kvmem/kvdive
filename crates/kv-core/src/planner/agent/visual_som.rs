//! Pure-CPU on-demand Set-of-Mark (SoM) candidate region proposal and badge overlay.
//!
//! Designed strictly for 0-UIA dense visual surfaces (pure `<canvas>`, Electron panels, dense
//! icon grids) when the VLM explicitly requests `annotate_candidates=true` or after repeated
//! visual no-op clicks. Runs in ~1–3 ms on CPU with zero neural models or VRAM usage.

use super::visual_annotate::{draw_text_pill, fill_rect_alpha};
use image::RgbImage;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SomCandidate {
    /// 1-based badge ID (`#1`, `#2`, ...).
    pub id: usize,
    /// Center X in normalized `0..1000` window coordinates.
    pub cx: i32,
    /// Center Y in normalized `0..1000` window coordinates.
    pub cy: i32,
    /// Bounding box `[x1, y1, x2, y2]` in normalized `0..1000` coordinates.
    pub norm_bounds: [i32; 4],
}

/// Propose up to `max_candidates` interactive visual candidate boxes from an unannotated
/// grayscale frame `(gw, gh, gray)` via gradient energy + 3x3 dilation + connected components
/// + IoU non-maximum suppression.
pub fn propose_som_candidates(
    gw: u32,
    gh: u32,
    gray: &[u8],
    max_candidates: usize,
) -> Vec<SomCandidate> {
    let w = gw as usize;
    let h = gh as usize;
    if w < 32 || h < 24 || gray.len() < w * h || max_candidates == 0 {
        return Vec::new();
    }

    // 1. Compute fast Manhattan edge gradient and adaptive threshold.
    let mut grad = vec![0u8; w * h];
    let mut sum_grad = 0u64;
    for y in 1..(h - 1) {
        let row = y * w;
        for x in 1..(w - 1) {
            let idx = row + x;
            let gx = (gray[idx + 1] as i32 - gray[idx - 1] as i32).abs();
            let gy = (gray[idx + w] as i32 - gray[idx - w] as i32).abs();
            let mag = (gx + gy).min(255) as u8;
            grad[idx] = mag;
            sum_grad += mag as u64;
        }
    }
    let mean_grad = (sum_grad as f64) / ((w * h) as f64);
    let edge_thresh = (mean_grad * 2.4).clamp(24.0, 72.0) as u8;

    // 2. Binary edge mask + 1-pass 3x3 dilation to merge strokes into solid button/card blobs.
    // Skip outer 2% border where the 0..1000 rulers or window frame sit.
    let bx0 = (w / 50).max(2);
    let by0 = (h / 50).max(2);
    let bx1 = w.saturating_sub(bx0);
    let by1 = h.saturating_sub(by0);

    let mut mask = vec![0u8; w * h];
    for y in by0..by1 {
        let row = y * w;
        for x in bx0..bx1 {
            if grad[row + x] >= edge_thresh {
                for dy in -1i32..=1 {
                    let ny = (y as i32 + dy) as usize;
                    let nrow = ny * w;
                    for dx in -1i32..=1 {
                        let nx = (x as i32 + dx) as usize;
                        mask[nrow + nx] = 1;
                    }
                }
            }
        }
    }

    // 3. Connected-components BFS extracting bounding boxes + edge density score.
    let mut visited = vec![0u8; w * h];
    let mut queue: Vec<usize> = Vec::with_capacity(256);
    let mut raw_boxes: Vec<([usize; 4], f64)> = Vec::new();
    let total_area = (w * h) as f64;

    for y in by0..by1 {
        for x in bx0..bx1 {
            let start = y * w + x;
            if mask[start] == 0 || visited[start] != 0 {
                continue;
            }
            visited[start] = 1;
            queue.clear();
            queue.push(start);
            let mut min_x = x;
            let mut max_x = x;
            let mut min_y = y;
            let mut max_y = y;
            let mut pixels = 0usize;
            let mut qhead = 0usize;
            while qhead < queue.len() {
                let cur = queue[qhead];
                qhead += 1;
                pixels += 1;
                let cx = cur % w;
                let cy = cur / w;
                if cx < min_x {
                    min_x = cx;
                }
                if cx > max_x {
                    max_x = cx;
                }
                if cy < min_y {
                    min_y = cy;
                }
                if cy > max_y {
                    max_y = cy;
                }
                let neighbors = [
                    cur.wrapping_sub(1),
                    cur + 1,
                    cur.wrapping_sub(w),
                    cur + w,
                ];
                for nidx in neighbors {
                    if nidx < w * h && mask[nidx] != 0 && visited[nidx] == 0 {
                        let nx = nidx % w;
                        let ny = nidx / w;
                        if nx >= bx0 && nx < bx1 && ny >= by0 && ny < by1 {
                            visited[nidx] = 1;
                            queue.push(nidx);
                        }
                    }
                }
            }

            let bw = max_x - min_x + 1;
            let bh = max_y - min_y + 1;
            let area = (bw * bh) as f64;
            let aspect = (bw.max(bh) as f64) / (bw.min(bh).max(1) as f64);
            // Filter noise specks, giant background containers, and 1px divider lines.
            if bw < 8 || bh < 8 || area / total_area > 0.22 || area / total_area < 0.0005 || aspect > 11.0 {
                continue;
            }
            let fill = (pixels as f64) / area;
            if fill < 0.14 {
                continue;
            }
            let score = area.sqrt() * fill;
            raw_boxes.push(([min_x, min_y, max_x, max_y], score));
        }
    }

    // 4. NMS (IoU > 0.45) keeping stronger boxes first, then sort in visual reading order.
    raw_boxes.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let mut kept: Vec<[usize; 4]> = Vec::new();
    for (b, _) in raw_boxes {
        if kept.iter().any(|k| box_iou(k, &b) > 0.45) {
            continue;
        }
        kept.push(b);
        if kept.len() >= max_candidates {
            break;
        }
    }

    // Visual reading order: group by ~30-unit Y bands, then left-to-right.
    let to_norm = |b: &[usize; 4]| -> [i32; 4] {
        let x1 = ((b[0] as f64 * 1000.0) / (w as f64)).round().clamp(1.0, 998.0) as i32;
        let y1 = ((b[1] as f64 * 1000.0) / (h as f64)).round().clamp(1.0, 998.0) as i32;
        let x2 = (((b[2] + 1) as f64 * 1000.0) / (w as f64)).round().clamp((x1 + 1) as f64, 999.0) as i32;
        let y2 = (((b[3] + 1) as f64 * 1000.0) / (h as f64)).round().clamp((y1 + 1) as f64, 999.0) as i32;
        [x1, y1, x2, y2]
    };
    let mut norm_list: Vec<[i32; 4]> = kept.iter().map(to_norm).collect();
    norm_list.sort_by_key(|b| (b[1] / 36, b[0]));

    norm_list
        .into_iter()
        .enumerate()
        .map(|(i, nb)| SomCandidate {
            id: i + 1,
            cx: (nb[0] + nb[2]) / 2,
            cy: (nb[1] + nb[3]) / 2,
            norm_bounds: nb,
        })
        .collect()
}

fn box_iou(a: &[usize; 4], b: &[usize; 4]) -> f64 {
    let ix1 = a[0].max(b[0]);
    let iy1 = a[1].max(b[1]);
    let ix2 = a[2].min(b[2]);
    let iy2 = a[3].min(b[3]);
    if ix2 < ix1 || iy2 < iy1 {
        return 0.0;
    }
    let inter = ((ix2 - ix1 + 1) * (iy2 - iy1 + 1)) as f64;
    let aa = ((a[2] - a[0] + 1) * (a[3] - a[1] + 1)) as f64;
    let ba = ((b[2] - b[0] + 1) * (b[3] - b[1] + 1)) as f64;
    inter / (aa + ba - inter).max(1.0)
}

/// Overlay crisp high-contrast Set-of-Mark candidate boxes and numbered pills onto `img`.
pub fn annotate_som_on_rgb(img: &mut RgbImage, candidates: &[SomCandidate]) {
    let iw = img.width() as i32;
    let ih = img.height() as i32;
    if iw < 64 || ih < 64 || candidates.is_empty() {
        return;
    }
    let border_col = [255, 196, 20]; // amber outline
    let pill_fg = [255, 255, 255];
    let pill_bg = [180, 32, 220]; // high-contrast magenta badge
    for c in candidates {
        let x1 = ((c.norm_bounds[0] as f64 / 1000.0) * iw as f64).round() as i32;
        let y1 = ((c.norm_bounds[1] as f64 / 1000.0) * ih as f64).round() as i32;
        let x2 = ((c.norm_bounds[2] as f64 / 1000.0) * iw as f64).round() as i32;
        let y2 = ((c.norm_bounds[3] as f64 / 1000.0) * ih as f64).round() as i32;
        let bw = (x2 - x1).max(2);
        let bh = (y2 - y1).max(2);
        fill_rect_alpha(img, x1, y1, bw, 2, border_col, 0.85);
        fill_rect_alpha(img, x1, y2 - 2, bw, 2, border_col, 0.85);
        fill_rect_alpha(img, x1, y1, 2, bh, border_col, 0.85);
        fill_rect_alpha(img, x2 - 2, y1, 2, bh, border_col, 0.85);
        let lbl = c.id.to_string();
        draw_text_pill(img, x1, (y1 - 12).max(2), &lbl, pill_fg, pill_bg, 1);
    }
}

/// Render a compact text table of proposed SoM candidates for the VLM tool receipt.
pub fn format_som_table(candidates: &[SomCandidate]) -> String {
    if candidates.is_empty() {
        return String::new();
    }
    let items: Vec<String> = candidates
        .iter()
        .map(|c| {
            let bw = c.norm_bounds[2] - c.norm_bounds[0];
            let bh = c.norm_bounds[3] - c.norm_bounds[1];
            format!("#{}@({},{})[{}x{}]", c.id, c.cx, c.cy, bw, bh)
        })
        .collect();
    format!(
        "[Visual SoM candidates (0..1000 centers; pass x,y or candidate_id)]: {}",
        items.join(" ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn propose_som_candidates_finds_distinct_button_boxes_in_reading_order() {
        let gw = 320u32;
        let gh = 200u32;
        let mut gray = vec![24u8; (gw * gh) as usize];
        // Draw 3 bright button rectangles on dark background
        let rects = [(40, 40, 96, 66), (180, 40, 240, 66), (100, 120, 170, 152)];
        for (x1, y1, x2, y2) in rects {
            for y in y1..y2 {
                for x in x1..x2 {
                    gray[(y * gw + x) as usize] = 220;
                }
            }
        }
        let cands = propose_som_candidates(gw, gh, &gray, 16);
        assert_eq!(cands.len(), 3, "got {:?}", cands);
        // Expected centers in 0..1000: (~212, ~265), (~656, ~265), (~422, ~680)
        assert!((cands[0].cx - 212).abs() <= 20 && (cands[0].cy - 265).abs() <= 20);
        assert!((cands[1].cx - 656).abs() <= 20 && (cands[1].cy - 265).abs() <= 20);
        assert!((cands[2].cx - 422).abs() <= 20 && (cands[2].cy - 680).abs() <= 20);
        let tbl = format_som_table(&cands);
        assert!(tbl.contains("#1@(") && tbl.contains("#3@("));
    }
}
