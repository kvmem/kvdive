//! Universal 2D vector-to-mouse-stroke compiler for `draw_path`.
//!
//! Translates mathematical path primitives (`points` with optional centripetal Catmull-Rom
//! smoothing, quadratic/cubic `bezier` curves, and aspect-ratio-corrected circular/elliptical
//! `arc`s) into normalized `0..1000` window-relative mouse strokes.

use serde_json::Value;

pub const MAX_STROKES_PER_CALL: usize = 32;
pub const MAX_TOTAL_POINTS_PER_CALL: usize = 4096;

fn clamp_coord(v: f64) -> i32 {
    v.round().clamp(2.0, 998.0) as i32
}

fn parse_point(v: &Value) -> Option<[f64; 2]> {
    if let Some(arr) = v.as_array() {
        if arr.len() >= 2 {
            let x = arr[0].as_f64()?;
            let y = arr[1].as_f64()?;
            if x.is_finite() && y.is_finite() {
                return Some([x.clamp(2.0, 998.0), y.clamp(2.0, 998.0)]);
            }
        }
    } else if let Some(obj) = v.as_object() {
        let x = obj.get("x").and_then(|n| n.as_f64())?;
        let y = obj.get("y").and_then(|n| n.as_f64())?;
        if x.is_finite() && y.is_finite() {
            return Some([x.clamp(2.0, 998.0), y.clamp(2.0, 998.0)]);
        }
    }
    None
}

fn dedup_and_quantize(pts: &[[f64; 2]]) -> Vec<[i32; 2]> {
    let mut out: Vec<[i32; 2]> = Vec::with_capacity(pts.len());
    for p in pts {
        let q = [clamp_coord(p[0]), clamp_coord(p[1])];
        if out.last().copied() != Some(q) {
            out.push(q);
        }
    }
    out
}

fn dist(a: [f64; 2], b: [f64; 2]) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    (dx * dx + dy * dy).sqrt()
}

/// Evaluate centripetal Catmull-Rom spline (`alpha = 0.5`) between `p1` and `p2`
/// given neighboring control points `p0` and `p3`.
fn eval_catmull_rom_segment(
    p0: [f64; 2],
    p1: [f64; 2],
    p2: [f64; 2],
    p3: [f64; 2],
    samples: usize,
    out: &mut Vec<[f64; 2]>,
) {
    let dt0 = dist(p0, p1).sqrt().max(1e-3);
    let dt1 = dist(p1, p2).sqrt().max(1e-3);
    let dt2 = dist(p2, p3).sqrt().max(1e-3);
    let t0 = 0.0;
    let t1 = t0 + dt0;
    let t2 = t1 + dt1;
    let t3 = t2 + dt2;

    let lerp2 = |a: [f64; 2], b: [f64; 2], ta: f64, tb: f64, t: f64| -> [f64; 2] {
        let denom = (tb - ta).max(1e-6);
        let w1 = (tb - t) / denom;
        let w2 = (t - ta) / denom;
        [w1 * a[0] + w2 * b[0], w1 * a[1] + w2 * b[1]]
    };

    for s in 1..=samples {
        let t = t1 + (t2 - t1) * (s as f64 / samples as f64);
        let a1 = lerp2(p0, p1, t0, t1, t);
        let a2 = lerp2(p1, p2, t1, t2, t);
        let a3 = lerp2(p2, p3, t2, t3, t);
        let b1 = lerp2(a1, a2, t0, t2, t);
        let b2 = lerp2(a2, a3, t1, t3, t);
        let c = lerp2(b1, b2, t1, t2, t);
        out.push(c);
    }
}

fn sample_catmull_rom(pts: &[[f64; 2]], closed: bool) -> Vec<[f64; 2]> {
    if pts.len() < 3 {
        let mut v = pts.to_vec();
        if closed && pts.len() == 2 {
            v.push(pts[0]);
        }
        return v;
    }
    let samples_per_seg = 10usize;
    let mut out = Vec::with_capacity(pts.len() * samples_per_seg + 2);
    out.push(pts[0]);
    if closed {
        let n = pts.len();
        for i in 0..n {
            let p0 = pts[(i + n - 1) % n];
            let p1 = pts[i];
            let p2 = pts[(i + 1) % n];
            let p3 = pts[(i + 2) % n];
            eval_catmull_rom_segment(p0, p1, p2, p3, samples_per_seg, &mut out);
        }
    } else {
        let n = pts.len();
        for i in 0..(n - 1) {
            let p1 = pts[i];
            let p2 = pts[i + 1];
            let p0 = if i == 0 {
                [2.0 * p1[0] - p2[0], 2.0 * p1[1] - p2[1]]
            } else {
                pts[i - 1]
            };
            let p3 = if i + 2 < n {
                pts[i + 2]
            } else {
                [2.0 * p2[0] - p1[0], 2.0 * p2[1] - p1[1]]
            };
            eval_catmull_rom_segment(p0, p1, p2, p3, samples_per_seg, &mut out);
        }
    }
    out
}

fn sample_bezier(ctrl: &[[f64; 2]]) -> Result<Vec<[f64; 2]>, String> {
    match ctrl.len() {
        2 => Ok(vec![ctrl[0], ctrl[1]]),
        3 => {
            let steps = 28usize;
            let [p0, p1, p2] = [ctrl[0], ctrl[1], ctrl[2]];
            let mut out = Vec::with_capacity(steps + 1);
            for i in 0..=steps {
                let t = i as f64 / steps as f64;
                let mt = 1.0 - t;
                let x = mt * mt * p0[0] + 2.0 * mt * t * p1[0] + t * t * p2[0];
                let y = mt * mt * p0[1] + 2.0 * mt * t * p1[1] + t * t * p2[1];
                out.push([x, y]);
            }
            Ok(out)
        }
        4 => {
            let steps = 32usize;
            let [p0, p1, p2, p3] = [ctrl[0], ctrl[1], ctrl[2], ctrl[3]];
            let mut out = Vec::with_capacity(steps + 1);
            for i in 0..=steps {
                let t = i as f64 / steps as f64;
                let mt = 1.0 - t;
                let mt2 = mt * mt;
                let t2 = t * t;
                let x = mt2 * mt * p0[0]
                    + 3.0 * mt2 * t * p1[0]
                    + 3.0 * mt * t2 * p2[0]
                    + t2 * t * p3[0];
                let y = mt2 * mt * p0[1]
                    + 3.0 * mt2 * t * p1[1]
                    + 3.0 * mt * t2 * p2[1]
                    + t2 * t * p3[1];
                out.push([x, y]);
            }
            Ok(out)
        }
        n => Err(format!(
            "bezier stroke expects 2, 3 (quadratic), or 4 (cubic) control points, got {}",
            n
        )),
    }
}

fn sample_arc(obj: &serde_json::Map<String, Value>, aspect_w_over_h: f64) -> Result<Vec<[f64; 2]>, String> {
    let cx = obj
        .get("cx")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "arc missing numeric cx".to_string())?;
    let cy = obj
        .get("cy")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "arc missing numeric cy".to_string())?;
    let rx = obj
        .get("rx")
        .or_else(|| obj.get("r"))
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "arc missing numeric rx (or r)".to_string())?;
    if !cx.is_finite() || !cy.is_finite() || !rx.is_finite() || rx <= 0.5 {
        return Err("arc requires finite cx, cy and rx > 0.5".to_string());
    }
    let aspect = if aspect_w_over_h.is_finite() && aspect_w_over_h > 0.2 && aspect_w_over_h < 5.0 {
        aspect_w_over_h
    } else {
        1.0
    };
    let ry = match obj.get("ry").and_then(|v| v.as_f64()) {
        Some(v) if v.is_finite() && v > 0.5 => v,
        // Automatically aspect-correct Y radius so a circle in normalized 0..1000 space
        // renders as a true geometric circle on any window aspect ratio.
        _ => rx * aspect,
    };
    let start_deg = obj
        .get("start_deg")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let end_deg = obj
        .get("end_deg")
        .and_then(|v| v.as_f64())
        .unwrap_or(360.0);
    if !start_deg.is_finite() || !end_deg.is_finite() {
        return Err("arc start_deg/end_deg must be finite numbers".to_string());
    }
    let sweep = (end_deg - start_deg).clamp(-720.0, 720.0);
    if sweep.abs() < 1.0 {
        return Err("arc sweep |end_deg - start_deg| must be at least 1 degree".to_string());
    }
    let steps = ((sweep.abs() / 7.5).ceil() as usize).clamp(8, 72);
    let mut out = Vec::with_capacity(steps + 2);
    for i in 0..=steps {
        let deg = start_deg + sweep * (i as f64 / steps as f64);
        let rad = deg.to_radians();
        let x = cx + rx * rad.cos();
        let y = cy + ry * rad.sin();
        out.push([x, y]);
    }
    if sweep.abs() >= 359.5 && !out.is_empty() {
        let first = out[0];
        out.push(first);
    }
    Ok(out)
}

fn sample_object_primitive(
    obj: &serde_json::Map<String, Value>,
    aspect_w_over_h: f64,
) -> Result<Vec<[f64; 2]>, String> {
    if let Some(arc_val) = obj.get("arc") {
        let arc_obj = arc_val
            .as_object()
            .ok_or_else(|| "`arc` must be an object {cx, cy, rx, ry?, start_deg, end_deg}".to_string())?;
        sample_arc(arc_obj, aspect_w_over_h)
    } else if obj.contains_key("cx")
        && obj.contains_key("cy")
        && (obj.contains_key("rx") || obj.contains_key("r"))
    {
        sample_arc(obj, aspect_w_over_h)
    } else if let Some(bez_val) = obj.get("bezier") {
        let arr = bez_val
            .as_array()
            .ok_or_else(|| "`bezier` must be an array of 2, 3, or 4 [x, y] control points".to_string())?;
        let ctrl: Vec<[f64; 2]> = arr.iter().filter_map(parse_point).collect();
        if ctrl.len() != arr.len() {
            return Err("bezier contains invalid [x, y] control point".to_string());
        }
        sample_bezier(&ctrl)
    } else if let Some(pts_val) = obj.get("points") {
        let arr = pts_val
            .as_array()
            .ok_or_else(|| "`points` must be an array of [x, y] pairs".to_string())?;
        let pts: Vec<[f64; 2]> = arr.iter().filter_map(parse_point).collect();
        if pts.len() < 2 {
            return Err("`points` stroke must contain at least 2 valid [x, y] coordinates".to_string());
        }
        let smooth = obj.get("smooth").and_then(|v| v.as_bool()).unwrap_or(false);
        let closed = obj.get("closed").and_then(|v| v.as_bool()).unwrap_or(false);
        if smooth && pts.len() >= 3 {
            Ok(sample_catmull_rom(&pts, closed))
        } else {
            let mut v = pts;
            if closed && v.first() != v.last() {
                v.push(v[0]);
            }
            Ok(v)
        }
    } else {
        Err("stroke object must specify one of `segments`, `points`, `bezier`, or `arc`".to_string())
    }
}

fn compile_single_stroke(item: &Value, aspect_w_over_h: f64) -> Result<Vec<[i32; 2]>, String> {
    // Shorthand: raw array of points `[[x0,y0], [x1,y1], ...]`
    if let Some(arr) = item.as_array() {
        let pts: Vec<[f64; 2]> = arr.iter().filter_map(parse_point).collect();
        if pts.len() < 2 {
            return Err("raw stroke array must contain at least 2 [x, y] points".to_string());
        }
        let q = dedup_and_quantize(&pts);
        if q.len() < 2 {
            return Err("stroke collapsed to a single point; pass distinct coordinates".to_string());
        }
        return Ok(q);
    }

    let obj = item
        .as_object()
        .ok_or_else(|| "each stroke must be an object or [[x,y], ...] point array".to_string())?;

    let sampled = if let Some(segs_val) = obj.get("segments") {
        let segs = segs_val
            .as_array()
            .ok_or_else(|| "`segments` must be a non-empty array of curve/line objects".to_string())?;
        if segs.is_empty() {
            return Err("`segments` must contain at least 1 segment".to_string());
        }
        let mut combined: Vec<[f64; 2]> = Vec::new();
        for (i, seg) in segs.iter().enumerate() {
            let seg_pts = if let Some(sarr) = seg.as_array() {
                let pts: Vec<[f64; 2]> = sarr.iter().filter_map(parse_point).collect();
                if pts.len() < 2 {
                    return Err(format!("segments[{}] array needs >= 2 points", i));
                }
                pts
            } else if let Some(sobj) = seg.as_object() {
                sample_object_primitive(sobj, aspect_w_over_h)
                    .map_err(|e| format!("segments[{}]: {}", i, e))?
            } else {
                return Err(format!("segments[{}] must be an object or point array", i));
            };
            combined.extend(seg_pts);
        }
        let closed = obj.get("closed").and_then(|v| v.as_bool()).unwrap_or(false);
        if closed && !combined.is_empty() {
            let first = combined[0];
            combined.push(first);
        }
        combined
    } else {
        sample_object_primitive(obj, aspect_w_over_h)?
    };

    let q = dedup_and_quantize(&sampled);
    if q.len() < 2 {
        return Err("stroke collapsed to fewer than 2 distinct points".to_string());
    }
    Ok(q)
}

/// Compile a `draw_path` JSON `strokes` array into quantized normalized `0..1000` mouse strokes.
pub(crate) fn compile_draw_strokes(
    strokes_val: &Value,
    aspect_w_over_h: f64,
) -> Result<Vec<Vec<[i32; 2]>>, String> {
    let arr = strokes_val
        .as_array()
        .ok_or_else(|| "missing `strokes` array".to_string())?;
    if arr.is_empty() {
        return Err("`strokes` must contain at least 1 stroke".to_string());
    }
    if arr.len() > MAX_STROKES_PER_CALL {
        return Err(format!(
            "`strokes` exceeds max {} strokes per call (got {}); split into multiple calls",
            MAX_STROKES_PER_CALL,
            arr.len()
        ));
    }
    let mut compiled = Vec::with_capacity(arr.len());
    let mut total_pts = 0usize;
    for (idx, item) in arr.iter().enumerate() {
        let stroke = compile_single_stroke(item, aspect_w_over_h)
            .map_err(|e| format!("stroke[{}]: {}", idx, e))?;
        total_pts += stroke.len();
        if total_pts > MAX_TOTAL_POINTS_PER_CALL {
            return Err(format!(
                "total sampled points exceeded {} — split drawing into two draw_path calls",
                MAX_TOTAL_POINTS_PER_CALL
            ));
        }
        compiled.push(stroke);
    }
    Ok(compiled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn arc_auto_corrects_aspect_ratio_for_true_circle() {
        // Window aspect 1.6 (e.g. 1600x1000): rx=100 -> ry=160 in normalized 0..1000 space
        let strokes = compile_draw_strokes(
            &json!([{"arc": {"cx": 500, "cy": 500, "rx": 100, "start_deg": 0, "end_deg": 360}}]),
            1.6,
        )
        .unwrap();
        assert_eq!(strokes.len(), 1);
        let pts = &strokes[0];
        assert!(pts.len() >= 40);
        // Rightmost point ~ (600, 500), bottommost point ~ (500, 660)
        assert_eq!(pts[0], [600, 500]);
        assert_eq!(*pts.last().unwrap(), [600, 500]);
        let max_y = pts.iter().map(|p| p[1]).max().unwrap();
        let min_y = pts.iter().map(|p| p[1]).min().unwrap();
        assert!((max_y - 660).abs() <= 2, "max_y={}", max_y);
        assert!((min_y - 340).abs() <= 2, "min_y={}", min_y);
    }

    #[test]
    fn cubic_bezier_crescent_shares_exact_endpoints() {
        let strokes = compile_draw_strokes(
            &json!([
                {"bezier": [[560, 320], [380, 360], [380, 680], [560, 720]]},
                {"bezier": [[560, 720], [460, 630], [460, 410], [560, 320]]}
            ]),
            1.5,
        )
        .unwrap();
        assert_eq!(strokes.len(), 2);
        assert_eq!(strokes[0].first().copied(), Some([560, 320]));
        assert_eq!(strokes[0].last().copied(), Some([560, 720]));
        assert_eq!(strokes[1].first().copied(), Some([560, 720]));
        assert_eq!(strokes[1].last().copied(), Some([560, 320]));
        // Outer curve bows further left than inner curve
        let outer_min_x = strokes[0].iter().map(|p| p[0]).min().unwrap();
        let inner_min_x = strokes[1].iter().map(|p| p[0]).min().unwrap();
        assert!(outer_min_x < inner_min_x, "outer={} inner={}", outer_min_x, inner_min_x);
    }

    #[test]
    fn smooth_catmull_rom_passes_through_waypoints_and_closes_when_requested() {
        let strokes = compile_draw_strokes(
            &json!([
                {"points": [[400, 400], [500, 350], [600, 400], [500, 480]], "smooth": true, "closed": true}
            ]),
            1.0,
        )
        .unwrap();
        assert_eq!(strokes.len(), 1);
        let pts = &strokes[0];
        assert!(pts.len() >= 30);
        assert_eq!(pts.first(), pts.last());
        assert!(pts.contains(&[500, 350]));
        assert!(pts.contains(&[600, 400]));
    }

    #[test]
    fn raw_array_shorthand_and_validation_errors_work() {
        let ok = compile_draw_strokes(&json!([[[100, 200], [300, 400]]]), 1.0).unwrap();
        assert_eq!(ok, vec![vec![[100, 200], [300, 400]]]);
        assert!(compile_draw_strokes(&json!([]), 1.0).is_err());
        assert!(compile_draw_strokes(&json!([{"bezier": [[100, 100]]}]), 1.0).is_err());
        assert!(compile_draw_strokes(&json!([{"unknown": 1}]), 1.0).is_err());
    }

    #[test]
    fn compound_segments_chains_curves_into_single_watertight_closed_stroke() {
        let strokes = compile_draw_strokes(
            &json!([{
                "segments": [
                    {"bezier": [[560, 420], [390, 480], [390, 680], [560, 740]]},
                    {"bezier": [[560, 740], [470, 640], [470, 520], [560, 420]]}
                ],
                "closed": true
            }]),
            1.56,
        )
        .unwrap();
        assert_eq!(strokes.len(), 1, "compound segments must emit ONE continuous stroke");
        let pts = &strokes[0];
        assert!(pts.len() >= 60);
        assert_eq!(pts.first(), pts.last(), "closed compound stroke must end at exact start");
        assert_eq!(pts[0], [560, 420]);
    }
}
