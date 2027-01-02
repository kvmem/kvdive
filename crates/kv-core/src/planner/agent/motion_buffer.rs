use super::reanchor::{resize_gray_if_needed, rgb_to_gray_downscaled};
use super::visual_annotate::encode_jpeg_url;
use crate::types::{DesktopBackend, WindowInfo};
use image::imageops::FilterType;
use image::RgbImage;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub(super) const MOTION_THUMB_WIDTH: u32 = 160;
pub(super) const MOTION_MAX_EDGE: u32 = 640;
pub(super) const MOTION_JPEG_QUALITY: u8 = 50;
pub(super) const MOTION_PIXEL_DELTA_THRESHOLD: u8 = 18;
pub(super) const MOTION_DEFAULT_MIN_CHANGED_RATIO: f32 = 0.006;
pub(super) const MOTION_DEFAULT_INTERVAL_MS: u64 = 280;
pub(super) const MOTION_DEFAULT_MAX_FRAMES: usize = 3;
pub(super) const MOTION_MAX_RING_SLOTS: usize = 16;

pub(super) type GrayThumb = (u32, u32, Vec<u8>);

#[derive(Debug, Clone, Copy)]
pub(super) struct MotionBufferConfig {
    pub(super) enabled: bool,
    /// When false (default), passive LLM-think background polling ONLY activates on pure
    /// visual/canvas windows (`visual_only_window`), keeping normal UIA Office/browser
    /// windows at zero capture overhead and zero RAM pressure.
    /// Set `DIVE_MOTION_BUFFER=force` to poll all windows.
    pub(super) force_all_windows: bool,
    pub(super) interval_ms: u64,
    pub(super) max_frames: usize,
    pub(super) max_ring_slots: usize,
    pub(super) min_changed_ratio: f32,
    pub(super) max_edge: u32,
    pub(super) jpeg_quality: u8,
}

impl Default for MotionBufferConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            force_all_windows: false,
            interval_ms: MOTION_DEFAULT_INTERVAL_MS,
            max_frames: MOTION_DEFAULT_MAX_FRAMES,
            max_ring_slots: MOTION_MAX_RING_SLOTS,
            min_changed_ratio: MOTION_DEFAULT_MIN_CHANGED_RATIO,
            max_edge: MOTION_MAX_EDGE,
            jpeg_quality: MOTION_JPEG_QUALITY,
        }
    }
}

impl MotionBufferConfig {
    pub(super) fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var("DIVE_MOTION_BUFFER") {
            let low = v.trim().to_ascii_lowercase();
            if matches!(low.as_str(), "0" | "false" | "off" | "no") {
                cfg.enabled = false;
            } else if matches!(low.as_str(), "force" | "all") {
                cfg.force_all_windows = true;
            }
        }
        if let Ok(v) = std::env::var("DIVE_MOTION_INTERVAL_MS") {
            if let Ok(ms) = v.trim().parse::<u64>() {
                cfg.interval_ms = ms.clamp(120, 1000);
            }
        }
        if let Ok(v) = std::env::var("DIVE_MOTION_MAX_FRAMES") {
            if let Ok(n) = v.trim().parse::<usize>() {
                cfg.max_frames = n.clamp(1, 4);
            }
        }
        cfg
    }
}

/// Whether to expose the `observe_ms` parameter on the `screenshot` tool schema.
/// Defaults to `false` so local 35B models do not spam timed `observe_ms` waits while
/// ordinary web pages or Office apps load; set `DIVE_MOTION_OBSERVE=1` for animation-only
/// benchmarks that explicitly need active observation windows.
pub(super) fn observe_schema_enabled() -> bool {
    std::env::var("DIVE_MOTION_OBSERVE")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub(super) struct MotionFrame {
    pub(super) captured_at: Instant,
    pub(super) thumb_w: u32,
    pub(super) thumb_h: u32,
    pub(super) thumb_gray: Vec<u8>,
    pub(super) data_url: String,
    pub(super) changed_ratio: f32,
}

#[derive(Debug, Clone)]
pub(super) struct SampledMotionFrame {
    pub(super) data_url: String,
    pub(super) caption: String,
    #[cfg(test)]
    pub(super) age_ms: u64,
}

/// Downscale an existing grayscale buffer into a tiny `MOTION_THUMB_WIDTH` thumbnail
/// for <0.1ms change detection.
pub(super) fn thumb_from_gray(w: u32, h: u32, gray: &[u8]) -> Option<GrayThumb> {
    if w < 16 || h < 16 || gray.len() != (w as usize).saturating_mul(h as usize) {
        return None;
    }
    if w <= MOTION_THUMB_WIDTH {
        return Some((w, h, gray.to_vec()));
    }
    let nw = MOTION_THUMB_WIDTH;
    let nh = ((h as f64) * (nw as f64 / w as f64)).round().max(16.0) as u32;
    let resized = resize_gray_if_needed(gray.to_vec(), w, h, nw, nh)?;
    Some((nw, nh, resized))
}

/// Compute the fraction of pixels in `[0.0, 1.0]` whose grayscale luminance changed
/// by at least `MOTION_PIXEL_DELTA_THRESHOLD` (18 levels).
///
/// Using a changed-pixel ratio (default gate 0.6%) naturally ignores blinking 2px text
/// carets and minor codec jitter while reliably catching moving UI elements, animations,
/// toast banners, and transient cards.
pub(super) fn changed_pixel_ratio(
    prev_w: u32,
    prev_h: u32,
    prev_gray: &[u8],
    cur_w: u32,
    cur_h: u32,
    cur_gray: &[u8],
) -> f32 {
    if prev_w < 16 || prev_h < 16 || cur_w < 16 || cur_h < 16 {
        return 0.0;
    }
    let expected_prev = (prev_w as usize).saturating_mul(prev_h as usize);
    let expected_cur = (cur_w as usize).saturating_mul(cur_h as usize);
    if prev_gray.len() != expected_prev || cur_gray.len() != expected_cur {
        return 0.0;
    }
    let aligned_owned;
    let cur: &[u8] = if cur_w == prev_w && cur_h == prev_h {
        cur_gray
    } else if let Some(v) =
        resize_gray_if_needed(cur_gray.to_vec(), cur_w, cur_h, prev_w, prev_h)
    {
        aligned_owned = v;
        &aligned_owned
    } else {
        return 0.0;
    };
    let mut changed = 0usize;
    for (&a, &b) in prev_gray.iter().zip(cur.iter()) {
        if a.abs_diff(b) >= MOTION_PIXEL_DELTA_THRESHOLD {
            changed += 1;
        }
    }
    changed as f32 / expected_prev.max(1) as f32
}

/// Bounded in-memory ring buffer capturing lightweight 640px Q50 JPEG frames only when
/// meaningful visual motion occurs. Static screens incur zero JPEG encoding and zero
/// memory allocation.
pub(super) struct MotionRingBuffer {
    pub(super) cfg: MotionBufferConfig,
    baseline_thumb: Option<GrayThumb>,
    last_kept_thumb: Option<GrayThumb>,
    frames: VecDeque<MotionFrame>,
    total_polls: usize,
    total_changes: usize,
}

impl MotionRingBuffer {
    pub(super) fn new(cfg: MotionBufferConfig, baseline: Option<GrayThumb>) -> Self {
        Self {
            cfg,
            baseline_thumb: baseline,
            last_kept_thumb: None,
            frames: VecDeque::with_capacity(cfg.max_ring_slots.min(32)),
            total_polls: 0,
            total_changes: 0,
        }
    }

    pub(super) fn total_polls(&self) -> usize {
        self.total_polls
    }

    pub(super) fn total_changes(&self) -> usize {
        self.total_changes
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.frames.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Merge chronologically newer frames from `other` (e.g., an explicit `observe_ms`
    /// capture following a background LLM-think capture) into `self`, preserving the
    /// bounded ring capacity.
    pub(super) fn extend_from(&mut self, mut other: MotionRingBuffer) {
        self.total_polls = self.total_polls.saturating_add(other.total_polls);
        self.total_changes = self.total_changes.saturating_add(other.total_changes);
        while let Some(fr) = other.frames.pop_front() {
            if self.frames.len() >= self.cfg.max_ring_slots {
                self.frames.pop_front();
            }
            self.last_kept_thumb = Some((fr.thumb_w, fr.thumb_h, fr.thumb_gray.clone()));
            self.frames.push_back(fr);
        }
    }

    /// Inspect an RGB frame; if it differs meaningfully from the last kept frame (or
    /// initial baseline), downscale to `cfg.max_edge` (640px) if needed, encode as compact
    /// Q50 JPEG, and store in the ring buffer.
    pub(super) fn push_rgb(&mut self, rgb: &RgbImage, now: Instant) -> bool {
        self.total_polls = self.total_polls.saturating_add(1);
        let Some((tw, th, tgray)) = rgb_to_gray_downscaled(rgb, MOTION_THUMB_WIDTH) else {
            return false;
        };
        let ref_thumb = self
            .last_kept_thumb
            .as_ref()
            .or(self.baseline_thumb.as_ref());
        let Some((rw, rh, rgray)) = ref_thumb else {
            self.baseline_thumb = Some((tw, th, tgray));
            return false;
        };
        let ratio = changed_pixel_ratio(*rw, *rh, rgray, tw, th, &tgray);
        if ratio < self.cfg.min_changed_ratio {
            return false;
        }
        let (w, h) = rgb.dimensions();
        let max_dim = w.max(h);
        let resized_owned;
        let to_encode: &RgbImage = if max_dim > self.cfg.max_edge && self.cfg.max_edge >= 64 {
            let scale = self.cfg.max_edge as f64 / max_dim as f64;
            let nw = ((w as f64) * scale).round().max(32.0) as u32;
            let nh = ((h as f64) * scale).round().max(32.0) as u32;
            resized_owned = image::imageops::resize(rgb, nw, nh, FilterType::Triangle);
            &resized_owned
        } else {
            rgb
        };
        let Some(data_url) = encode_jpeg_url(to_encode, self.cfg.jpeg_quality) else {
            return false;
        };
        self.total_changes = self.total_changes.saturating_add(1);
        if self.frames.len() >= self.cfg.max_ring_slots {
            self.frames.pop_front();
        }
        self.last_kept_thumb = Some((tw, th, tgray.clone()));
        self.frames.push_back(MotionFrame {
            captured_at: now,
            thumb_w: tw,
            thumb_h: th,
            thumb_gray: tgray,
            data_url,
            changed_ratio: ratio,
        });
        true
    }

    /// Select up to `cfg.max_frames` chronologically evenly spaced intermediate frames
    /// that are visually distinct from `final_thumb` (the full-resolution frame that
    /// immediately follows them).
    ///
    /// Guarantees:
    /// - Static windows emit 0 frames.
    /// - Single-step transitions whose final state is already shown in `final_thumb`
    ///   emit 0 redundant frames.
    /// - Multi-step animations and transient flashes that appeared and changed/vanished
    ///   before `final_thumb` emit 1..=`max_frames` chronological 640px trajectory previews.
    pub(super) fn sample_distinct(
        &self,
        final_thumb: Option<&GrayThumb>,
        now: Instant,
    ) -> Vec<SampledMotionFrame> {
        if self.frames.is_empty() || self.cfg.max_frames == 0 {
            return Vec::new();
        }
        let distinct: Vec<&MotionFrame> = self
            .frames
            .iter()
            .filter(|fr| match final_thumb {
                Some((fw, fh, fgray)) => {
                    changed_pixel_ratio(fr.thumb_w, fr.thumb_h, &fr.thumb_gray, *fw, *fh, fgray)
                        >= self.cfg.min_changed_ratio
                }
                None => true,
            })
            .collect();
        if distinct.is_empty() {
            return Vec::new();
        }
        let picked: Vec<&MotionFrame> = if distinct.len() <= self.cfg.max_frames {
            distinct
        } else if self.cfg.max_frames == 1 {
            vec![distinct[distinct.len() / 2]]
        } else {
            let k = self.cfg.max_frames;
            let n = distinct.len();
            let mut out = Vec::with_capacity(k);
            let mut last_idx: Option<usize> = None;
            for i in 0..k {
                let idx = ((i * (n - 1)) as f64 / (k - 1) as f64).round() as usize;
                let idx = idx.min(n - 1);
                if last_idx != Some(idx) {
                    out.push(distinct[idx]);
                    last_idx = Some(idx);
                }
            }
            out
        };
        let total = picked.len();
        picked
            .into_iter()
            .enumerate()
            .map(|(i, fr)| {
                let age_ms = now.saturating_duration_since(fr.captured_at).as_millis() as u64;
                let age_s = age_ms as f64 / 1000.0;
                let caption = format!(
                    "[MOTION FRAME {}/{} · -{:.1}s · 640px trajectory preview ({:.1}% changed) — shows intermediate motion/transient content; read exact 0..1000 click/drag coordinates strictly from the final full-res LIVE SCREENSHOT below]",
                    i + 1,
                    total,
                    age_s,
                    fr.changed_ratio * 100.0
                );
                SampledMotionFrame {
                    data_url: fr.data_url.clone(),
                    caption,
                    #[cfg(test)]
                    age_ms,
                }
            })
            .collect()
    }
}

/// Capture one 640px RGB snapshot of `win` and feed it into `buf`.
/// Uses direct zero-encode RGB capture (`capture_window_rgb`, supported on Windows, Linux,
/// and macOS). Returns `Ok(changed)` on capture success, `Err(())` if unavailable/closed.
async fn capture_once_into(
    backend: &dyn DesktopBackend,
    win: &WindowInfo,
    max_edge: u32,
    buf: &Mutex<MotionRingBuffer>,
) -> Result<bool, ()> {
    let (w, h, rgb_raw) = match backend.capture_window_rgb(win, max_edge).await {
        Ok(Some(v)) => v,
        _ => return Err(()),
    };
    let rgb = RgbImage::from_raw(w, h, rgb_raw).ok_or(())?;
    let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
    Ok(guard.push_rgb(&rgb, Instant::now()))
}

/// Passively poll `win` at `cfg.interval_ms` while the model is thinking, sleeping first
/// so fast (<interval) LLM responses perform zero captures. Stops immediately on `cancel`
/// or after two consecutive capture failures.
pub(super) async fn watch_window_motion_loop(
    backend: &dyn DesktopBackend,
    win: &WindowInfo,
    buf: &Mutex<MotionRingBuffer>,
    cancel: CancellationToken,
) {
    let (interval_ms, max_edge) = {
        let g = buf.lock().unwrap_or_else(|e| e.into_inner());
        if !g.cfg.enabled {
            return;
        }
        (g.cfg.interval_ms, g.cfg.max_edge)
    };
    let interval = Duration::from_millis(interval_ms);
    let mut consecutive_failures = 0u8;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(interval) => {}
        }
        if cancel.is_cancelled() {
            break;
        }
        let cap_fut = capture_once_into(backend, win, max_edge, buf);
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            r = cap_fut => r,
        };
        match outcome {
            Ok(_) => consecutive_failures = 0,
            Err(()) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                if consecutive_failures >= 2 {
                    break;
                }
            }
        }
    }
}

/// Actively observe `win` for up to `duration_ms` (clamped `300..=2500` ms) capturing changed
/// 640px motion frames every `<= 250ms`, waking immediately on `cancel` or early-settle:
/// - Once motion has been observed (`total_changes >= 1`), 2 consecutive quiet polls (~500ms)
///   signal the animation/transition settled, so we return immediately instead of burning idle time.
/// - If the screen stays completely static for 4 consecutive polls (~1000ms, `total_changes == 0`),
///   return early so an unnecessary `observe_ms` call never stalls interactive tasks.
pub(super) async fn observe_window_motion_duration(
    backend: &dyn DesktopBackend,
    win: &WindowInfo,
    baseline: Option<GrayThumb>,
    duration_ms: u64,
    cfg: MotionBufferConfig,
    cancel: CancellationToken,
) -> MotionRingBuffer {
    let dur = Duration::from_millis(duration_ms.clamp(300, 2500));
    let step_interval = Duration::from_millis(cfg.interval_ms.clamp(120, 250));
    let max_edge = cfg.max_edge;
    let buf = Mutex::new(MotionRingBuffer::new(cfg, baseline));
    let deadline = Instant::now() + dur;
    let mut consecutive_failures = 0u8;
    let mut quiet_streak = 0u8;

    // Take an immediate opening sample if no baseline was supplied.
    let need_opening = buf
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .baseline_thumb
        .is_none();
    if need_opening && !cancel.is_cancelled() {
        let _ = capture_once_into(backend, win, max_edge, &buf).await;
    }

    loop {
        let now = Instant::now();
        if now >= deadline || cancel.is_cancelled() {
            break;
        }
        let wait = step_interval.min(deadline.saturating_duration_since(now));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(wait) => {}
        }
        if cancel.is_cancelled() {
            break;
        }
        let cap_fut = capture_once_into(backend, win, max_edge, &buf);
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            r = cap_fut => r,
        };
        match outcome {
            Ok(changed) => {
                consecutive_failures = 0;
                if changed {
                    quiet_streak = 0;
                } else {
                    quiet_streak = quiet_streak.saturating_add(1);
                    let saw_motion = buf
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .total_changes()
                        > 0;
                    if (saw_motion && quiet_streak >= 2) || (!saw_motion && quiet_streak >= 4) {
                        break;
                    }
                }
            }
            Err(()) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                if consecutive_failures >= 2 {
                    break;
                }
            }
        }
    }
    buf.into_inner().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn solid_rgb(w: u32, h: u32, color: [u8; 3]) -> RgbImage {
        RgbImage::from_pixel(w, h, Rgb(color))
    }

    fn draw_box(img: &mut RgbImage, x0: u32, y0: u32, bw: u32, bh: u32, color: [u8; 3]) {
        for y in y0..(y0 + bh).min(img.height()) {
            for x in x0..(x0 + bw).min(img.width()) {
                img.put_pixel(x, y, Rgb(color));
            }
        }
    }

    #[test]
    fn static_and_tiny_caret_blink_emit_zero_motion_frames() {
        let base = solid_rgb(640, 360, [240, 240, 240]);
        let base_thumb = rgb_to_gray_downscaled(&base, MOTION_THUMB_WIDTH).unwrap();
        let mut buf = MotionRingBuffer::new(MotionBufferConfig::default(), Some(base_thumb.clone()));
        let t0 = Instant::now();

        // Identical frame -> ignored
        assert!(!buf.push_rgb(&base, t0 + Duration::from_millis(300)));

        // Tiny 2x16 text caret blink -> <0.05% changed -> ignored
        let mut caret = base.clone();
        draw_box(&mut caret, 100, 100, 2, 16, [0, 0, 0]);
        assert!(!buf.push_rgb(&caret, t0 + Duration::from_millis(600)));

        assert_eq!(buf.total_changes(), 0);
        assert!(buf.sample_distinct(Some(&base_thumb), t0 + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn transient_flash_card_and_multi_step_motion_are_sampled_chronologically() {
        let base = solid_rgb(640, 360, [240, 240, 240]);
        let base_thumb = rgb_to_gray_downscaled(&base, MOTION_THUMB_WIDTH).unwrap();
        let mut buf = MotionRingBuffer::new(MotionBufferConfig::default(), Some(base_thumb.clone()));
        let t0 = Instant::now();

        // Frame 1..5: moving 90x90 dark card sweeps across the window
        for step in 0..5u32 {
            let mut f = base.clone();
            draw_box(&mut f, 30 + step * 110, 120, 90, 90, [20, 30, 180]);
            assert!(
                buf.push_rgb(&f, t0 + Duration::from_millis(300 * (step as u64 + 1))),
                "step {} should trigger motion capture",
                step
            );
        }
        assert_eq!(buf.len(), 5);

        // Final frame returned to blank `base` (transient flash vanished before final screenshot!)
        let sampled = buf.sample_distinct(Some(&base_thumb), t0 + Duration::from_secs(2));
        assert_eq!(sampled.len(), 3, "should uniformly subsample 5 frames to max_frames=3");
        // Strictly chronological: oldest frame has largest age_ms, newest has smallest
        assert!(sampled[0].age_ms > sampled[1].age_ms);
        assert!(sampled[1].age_ms > sampled[2].age_ms);
        assert!(sampled[0].data_url.starts_with("data:image/jpeg;base64,"));
        assert!(sampled[0].caption.contains("[MOTION FRAME 1/3"));
        assert!(sampled[2].caption.contains("[MOTION FRAME 3/3"));
    }

    #[test]
    fn single_step_transition_matching_final_frame_emits_zero_redundant_frames() {
        let base = solid_rgb(640, 360, [240, 240, 240]);
        let base_thumb = rgb_to_gray_downscaled(&base, MOTION_THUMB_WIDTH).unwrap();
        let mut buf = MotionRingBuffer::new(MotionBufferConfig::default(), Some(base_thumb));
        let t0 = Instant::now();

        // Screen transitioned once to a modal and stayed there until final screenshot
        let mut modal = base.clone();
        draw_box(&mut modal, 140, 80, 360, 200, [40, 40, 40]);
        assert!(buf.push_rgb(&modal, t0 + Duration::from_millis(400)));
        // Repeated identical modal frames are skipped
        assert!(!buf.push_rgb(&modal, t0 + Duration::from_millis(700)));

        let final_thumb = rgb_to_gray_downscaled(&modal, MOTION_THUMB_WIDTH).unwrap();
        let sampled = buf.sample_distinct(Some(&final_thumb), t0 + Duration::from_secs(1));
        assert!(
            sampled.is_empty(),
            "frame matching final full-res shot must not be attached redundantly"
        );
    }

    #[test]
    fn ring_buffer_caps_memory_at_max_ring_slots_and_downscales_large_rgb() {
        let cfg = MotionBufferConfig {
            max_ring_slots: 4,
            max_edge: 640,
            ..Default::default()
        };
        let base = solid_rgb(1280, 720, [250, 250, 250]);
        let base_thumb = rgb_to_gray_downscaled(&base, MOTION_THUMB_WIDTH).unwrap();
        let mut buf = MotionRingBuffer::new(cfg, Some(base_thumb.clone()));
        let t0 = Instant::now();

        for i in 0..6u32 {
            let mut f = base.clone();
            draw_box(&mut f, 40 + i * 180, 200, 160, 160, [10, 150, 20]);
            assert!(buf.push_rgb(&f, t0 + Duration::from_millis(200 * (i as u64 + 1))));
        }
        assert_eq!(buf.len(), 4, "ring buffer must evict oldest past max_ring_slots");
        let sampled = buf.sample_distinct(Some(&base_thumb), t0 + Duration::from_secs(2));
        assert_eq!(sampled.len(), 3);
        // Verify JPEG actually decoded to <= 640px wide
        let (_, b64) = sampled[0].data_url.split_once(";base64,").unwrap();
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert!(
            decoded.width().max(decoded.height()) <= 640,
            "expected <= 640px, got {}x{}",
            decoded.width(),
            decoded.height()
        );
    }

    #[test]
    fn none_baseline_establishes_same_pipeline_reference_with_zero_static_false_positives() {
        let base = solid_rgb(640, 360, [245, 245, 245]);
        let mut buf = MotionRingBuffer::new(MotionBufferConfig::default(), None);
        let t0 = Instant::now();
        // Poll 1 establishes the in-pipeline baseline without recording a bogus change.
        assert!(!buf.push_rgb(&base, t0 + Duration::from_millis(280)));
        // Repeated static polls produce 0 frames even if caller's final_thumb came from another scale.
        assert!(!buf.push_rgb(&base, t0 + Duration::from_millis(560)));
        assert!(!buf.push_rgb(&base, t0 + Duration::from_millis(840)));
        assert_eq!(buf.total_changes(), 0);
        assert!(buf.sample_distinct(None, t0 + Duration::from_secs(1)).is_empty());

        // Subsequent real motion IS captured cleanly.
        let mut moved = base.clone();
        draw_box(&mut moved, 120, 90, 140, 120, [20, 40, 180]);
        assert!(buf.push_rgb(&moved, t0 + Duration::from_millis(1120)));
        assert_eq!(buf.total_changes(), 1);
    }
}
