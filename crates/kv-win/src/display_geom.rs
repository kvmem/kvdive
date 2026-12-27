//! Cross-platform pure geometry helpers for multi-monitor virtual desktop coordinates
//! (supporting negative left/top monitor origins, mixed-DPI layouts, maximized invisible borders,
//! and consistent capture <-> click mapping).
//!
//! Kept outside `#[cfg(windows)]` so Linux and Windows CI both verify every multi-monitor case.

/// Clamp a window rectangle `[left, top, right, bottom]` to virtual desktop bounds
/// `[vx, vy, vx + vw, vy + vh]`. Returns `None` if the window does not intersect the desktop.
pub fn clamp_rect_to_bounds(rect: [i32; 4], bounds: [i32; 4]) -> Option<[i32; 4]> {
    let left = rect[0].max(bounds[0]);
    let top = rect[1].max(bounds[1]);
    let right = rect[2].min(bounds[2]);
    let bottom = rect[3].min(bounds[3]);
    if right > left && bottom > top {
        Some([left, top, right, bottom])
    } else {
        None
    }
}

/// Map normalized `0..1000` window-relative coordinates onto virtual desktop pixels using
/// the exact rectangle that was captured.
pub fn map_window_thousandths(rect: [i32; 4], x_thou: i32, y_thou: i32) -> (i32, i32) {
    let w = (rect[2] - rect[0]).max(1) as f64;
    let h = (rect[3] - rect[1]).max(1) as f64;
    let x = rect[0] + (w * (x_thou.clamp(0, 1000) as f64) / 1000.0).round() as i32;
    let y = rect[1] + (h * (y_thou.clamp(0, 1000) as f64) / 1000.0).round() as i32;
    (x, y)
}

/// Return true if virtual desktop point `(x, y)` lies within `[left, top, right, bottom)`.
pub fn point_in_bounds(x: i32, y: i32, bounds: [i32; 4]) -> bool {
    x >= bounds[0] && y >= bounds[1] && x < bounds[2] && y < bounds[3]
}

/// Center a `size x size` square crop around `(x, y)` while clamping cleanly inside `bounds`
/// (supports negative `bounds[0]` / `bounds[1]` origins for left/top external monitors).
pub fn crop_rect_in_bounds(x: i32, y: i32, size: i32, bounds: [i32; 4]) -> [i32; 4] {
    let bw = (bounds[2] - bounds[0]).max(1);
    let bh = (bounds[3] - bounds[1]).max(1);
    let sz_w = size.max(1).min(bw);
    let sz_h = size.max(1).min(bh);
    let cl = (x - sz_w / 2).clamp(bounds[0], bounds[2] - sz_w);
    let ct = (y - sz_h / 2).clamp(bounds[1], bounds[3] - sz_h);
    [cl, ct, cl + sz_w, ct + sz_h]
}

/// Convert virtual desktop pixel `(x, y)` to Win32 `SendInput` normalized `0..65535`
/// coordinates (`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`).
pub fn to_abs_virtual_coords(x: i32, y: i32, vdesk: [i32; 4]) -> (i32, i32) {
    let vx = vdesk[0];
    let vy = vdesk[1];
    let vw = (vdesk[2] - vdesk[0]).max(1);
    let vh = (vdesk[3] - vdesk[1]).max(1);
    let ax = (((x - vx) as f64) * 65535.0 / ((vw - 1).max(1) as f64))
        .round()
        .clamp(0.0, 65535.0) as i32;
    let ay = (((y - vy) as f64) * 65535.0 / ((vh - 1).max(1) as f64))
        .round()
        .clamp(0.0, 65535.0) as i32;
    (ax, ay)
}

/// When capturing an extended multi-monitor virtual desktop for whole-screen overlay grounding,
/// raise `max_edge` gently so neither display gets crushed below readable resolution.
pub fn multi_monitor_screen_max_edge(vw: i32, vh: i32, base_max_edge: u32) -> u32 {
    if base_max_edge == 0 {
        return 0;
    }
    let aspect = (vw.max(1) as f64) / (vh.max(1) as f64);
    if vw >= 2800 || aspect >= 2.25 {
        base_max_edge.max(1440)
    } else {
        base_max_edge
    }
}

/// Position a Halo indicator window around `(target_x, target_y)` while staying inside `bounds`
/// (supports negative left/top monitor origins).
pub fn clamp_halo_origin(
    target_x: i32,
    target_y: i32,
    cx: i32,
    cy: i32,
    win_w: i32,
    win_h: i32,
    bounds: [i32; 4],
) -> (i32, i32) {
    let max_x = (bounds[2] - win_w).max(bounds[0]);
    let max_y = (bounds[3] - win_h).max(bounds[1]);
    let dst_x = (target_x - cx).clamp(bounds[0], max_x);
    let dst_y = (target_y - cy).clamp(bounds[1], max_y);
    (dst_x, dst_y)
}

/// Detect whether `win` is a bottom taskbar strip spanning the given monitor `mon`.
pub fn is_bottom_taskbar_on_monitor(win: [i32; 4], mon: [i32; 4]) -> bool {
    let w = win[2] - win[0];
    let h = win[3] - win[1];
    let mw = mon[2] - mon[0];
    mw > 0 && w >= mw - 20 && h <= 100 && win[3] >= mon[3] - 4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_windows_on_right_left_and_top_external_monitors() {
        // Primary 1920x1080 + external 1920x1080 on the RIGHT -> [0, 0, 3840, 1080]
        let v_right = [0, 0, 3840, 1080];
        let win_on_right = [2000, 100, 3600, 980];
        assert_eq!(clamp_rect_to_bounds(win_on_right, v_right), Some(win_on_right));

        // External 1920x1080 on the LEFT -> [-1920, 0, 1920, 1080]
        let v_left = [-1920, 0, 1920, 1080];
        let win_on_left = [-1800, 80, -200, 960];
        assert_eq!(clamp_rect_to_bounds(win_on_left, v_left), Some(win_on_left));

        // External 2560x1440 ABOVE laptop 1920x1080 -> [0, -1440, 2560, 1080]
        let v_top = [0, -1440, 2560, 1080];
        let win_on_top = [120, -1380, 2400, -120];
        assert_eq!(clamp_rect_to_bounds(win_on_top, v_top), Some(win_on_top));

        // Maximized window with -8px DWM invisible border on external right monitor
        let max_right = [1912, -8, 3848, 1048];
        assert_eq!(
            clamp_rect_to_bounds(max_right, v_right),
            Some([1912, 0, 3840, 1048])
        );

        // Maximized window on left monitor with -8px outer border
        let max_left = [-1928, -8, 8, 1048];
        assert_eq!(
            clamp_rect_to_bounds(max_left, v_left),
            Some([-1920, 0, 8, 1048])
        );
    }

    #[test]
    fn crop_and_point_checks_work_on_negative_and_extended_monitors() {
        // External monitor on the left: [-1920, 0, 0, 1080]
        let left_mon = [-1920, 0, 0, 1080];
        let v_left = [-1920, 0, 1920, 1080];
        assert!(point_in_bounds(-960, 540, v_left));
        assert!(point_in_bounds(1919, 1079, v_left));
        assert!(!point_in_bounds(-1921, 540, v_left));
        assert!(!point_in_bounds(1920, 540, v_left));

        // 520px crop near left edge of left monitor must stay inside left monitor (not jump to 0!)
        let crop = crop_rect_in_bounds(-1850, 500, 520, left_mon);
        assert_eq!(crop, [-1920, 240, -1400, 760]);

        // 520px crop on right monitor [1920, 0, 3840, 1080]
        let right_mon = [1920, 0, 3840, 1080];
        let crop_r = crop_rect_in_bounds(2600, 400, 520, right_mon);
        assert_eq!(crop_r, [2340, 140, 2860, 660]);
    }

    #[test]
    fn virtual_sendinput_coords_and_halo_handle_mixed_dpi_dual_monitors() {
        // Mixed DPI: Left external 1920x1080 @ 100%, Right primary laptop 2560x1600 @ 150%
        let vdesk = [-1920, 0, 2560, 1600]; // width = 4480, height = 1600
        assert_eq!(to_abs_virtual_coords(-1920, 0, vdesk), (0, 0));
        assert_eq!(to_abs_virtual_coords(2559, 1599, vdesk), (65535, 65535));
        let (mid_x, mid_y) = to_abs_virtual_coords(320, 800, vdesk);
        assert!((mid_x - 32775).abs() <= 16);
        assert!((mid_y - 32788).abs() <= 16);

        // Halo on left negative-origin monitor stays on the left monitor instead of clamping to 0
        let (hx, hy) = clamp_halo_origin(-960, 500, 60, 60, 120, 120, vdesk);
        assert_eq!((hx, hy), (-1020, 440));

        // Multi-monitor full-screen capture bumps max_edge to preserve readability
        assert_eq!(multi_monitor_screen_max_edge(4480, 1600, 1024), 1440);
        assert_eq!(multi_monitor_screen_max_edge(1920, 1080, 1024), 1024);

        // Capture <-> click 0..1000 consistency on secondary monitor
        let win_rect = [-1600, 100, -400, 900];
        assert_eq!(map_window_thousandths(win_rect, 500, 500), (-1000, 500));
        assert_eq!(map_window_thousandths(win_rect, 0, 0), (-1600, 100));
        assert_eq!(map_window_thousandths(win_rect, 1000, 1000), (-400, 900));

        // Per-monitor taskbar detection
        assert!(is_bottom_taskbar_on_monitor(
            [1920, 1032, 3840, 1080],
            [1920, 0, 3840, 1080]
        ));
        assert!(!is_bottom_taskbar_on_monitor(
            [2100, 200, 2600, 500],
            [1920, 0, 3840, 1080]
        ));
    }
}
