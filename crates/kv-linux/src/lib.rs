pub mod apps_linux;
pub mod audio_monitor_linux;
pub mod hud_linux;

pub use audio_monitor_linux::{
    classify_linux_sink_form_factor, is_external_playback_sounding, parse_pactl_sink_inputs_activity,
    probe_default_render_endpoint, AudioEndpointFormFactor, MediaGateTracker, MediaGuardMode,
    PlaybackGateEvent, RenderEndpointInfo, SessionSoundActivity, SpeakerPlaybackMonitor,
};

#[cfg(target_os = "linux")]
mod a11y_linux;
#[cfg(target_os = "linux")]
pub mod capture_linux;
#[cfg(target_os = "linux")]
pub mod damage_linux;
#[cfg(target_os = "linux")]
pub mod input_linux;
#[cfg(target_os = "linux")]
pub mod instance_lock;
#[cfg(target_os = "linux")]
pub mod safety_linux;
#[cfg(target_os = "linux")]
mod shell_linux;
#[cfg(target_os = "linux")]
pub mod windows_linux;

pub use hud_linux::{HudHandle, HudSignal};
#[cfg(target_os = "linux")]
pub use instance_lock::InstanceLock;

/// Compute aspect-preserving target dimensions capped at `max_edge` (0 = native).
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

/// Convert raw X11 ZPixmap pixels (32bpp BGRX or 24bpp BGR) directly into a box-filtered
/// BT.601 8-bit grayscale buffer sized to `max_edge` with zero RGB/JPEG allocation.
pub fn unpack_x11_pixels_to_gray_downscaled(
    data: &[u8],
    src_w: u32,
    src_h: u32,
    max_edge: u32,
    masks: (u32, u32, u32),
) -> Option<(u32, u32, Vec<u8>)> {
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let sw = src_w as usize;
    let sh = src_h as usize;
    let bpp = if data.len() >= sw.checked_mul(sh)?.checked_mul(4)? {
        4usize
    } else if data.len() >= sw.checked_mul(sh)?.checked_mul(3)? {
        3usize
    } else {
        return None;
    };
    let (dst_w, dst_h) = scaled_dimensions(src_w, src_h, max_edge);
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let (rm, gm, bm) = masks;
    let std_bgrx = bpp == 4 && rm == 0x00ff_0000 && gm == 0x0000_ff00 && bm == 0x0000_00ff;
    let (rs, gs, bs) = (
        if rm == 0 { 0 } else { rm.trailing_zeros() },
        if gm == 0 { 0 } else { gm.trailing_zeros() },
        if bm == 0 { 0 } else { bm.trailing_zeros() },
    );
    let mut out = vec![0u8; dw * dh];

    if dw == sw && dh == sh {
        if std_bgrx {
            for (i, dst) in out.iter_mut().enumerate() {
                let off = i * 4;
                *dst = ((data[off + 2] as u32 * 299
                    + data[off + 1] as u32 * 587
                    + data[off] as u32 * 114
                    + 500)
                    / 1000) as u8;
            }
        } else if bpp == 4 {
            for (i, dst) in out.iter_mut().enumerate() {
                let off = i * 4;
                let v = u32::from_le_bytes([
                    data[off],
                    data[off + 1],
                    data[off + 2],
                    data[off + 3],
                ]);
                let r = (v & rm) >> rs;
                let g = (v & gm) >> gs;
                let b = (v & bm) >> bs;
                *dst = ((r * 299 + g * 587 + b * 114 + 500) / 1000) as u8;
            }
        } else {
            for (i, dst) in out.iter_mut().enumerate() {
                let off = i * 3;
                *dst = ((data[off + 2] as u32 * 299
                    + data[off + 1] as u32 * 587
                    + data[off] as u32 * 114
                    + 500)
                    / 1000) as u8;
            }
        }
        return Some((dst_w, dst_h, out));
    }

    let stride = sw * bpp;
    for dy in 0..dh {
        let y0 = (dy * sh) / dh;
        let y1 = (((dy + 1) * sh) / dh).max(y0 + 1).min(sh);
        let row_out = &mut out[dy * dw..(dy + 1) * dw];
        for (dx, dst) in row_out.iter_mut().enumerate() {
            let x0 = (dx * sw) / dw;
            let x1 = (((dx + 1) * sw) / dw).max(x0 + 1).min(sw);
            let mut sum: u64 = 0;
            let count = ((y1 - y0) * (x1 - x0)) as u64;
            if std_bgrx {
                for sy in y0..y1 {
                    let row_off = sy * stride;
                    for sx in x0..x1 {
                        let off = row_off + sx * 4;
                        let b = data[off] as u64;
                        let g = data[off + 1] as u64;
                        let r = data[off + 2] as u64;
                        sum += r * 299 + g * 587 + b * 114;
                    }
                }
            } else if bpp == 4 {
                for sy in y0..y1 {
                    let row_off = sy * stride;
                    for sx in x0..x1 {
                        let off = row_off + sx * 4;
                        let v = u32::from_le_bytes([
                            data[off],
                            data[off + 1],
                            data[off + 2],
                            data[off + 3],
                        ]);
                        let r = ((v & rm) >> rs) as u64;
                        let g = ((v & gm) >> gs) as u64;
                        let b = ((v & bm) >> bs) as u64;
                        sum += r * 299 + g * 587 + b * 114;
                    }
                }
            } else {
                for sy in y0..y1 {
                    let row_off = sy * stride;
                    for sx in x0..x1 {
                        let off = row_off + sx * 3;
                        let b = data[off] as u64;
                        let g = data[off + 1] as u64;
                        let r = data[off + 2] as u64;
                        sum += r * 299 + g * 587 + b * 114;
                    }
                }
            }
            let denom = count * 1000;
            *dst = ((sum + denom / 2) / denom).min(255) as u8;
        }
    }
    Some((dst_w, dst_h, out))
}

#[cfg(not(target_os = "linux"))]
mod stub {
    use super::HudHandle;
    use anyhow::{anyhow, Result};
    use async_trait::async_trait;
    use kv_core::types::*;

    pub struct LinuxDesktopBackend;

    impl LinuxDesktopBackend {
        pub fn new(_hud: Option<HudHandle>) -> Self {
            Self
        }
    }

    #[async_trait]
    impl DesktopBackend for LinuxDesktopBackend {
        async fn list_windows(&self, _: bool, _: bool) -> Result<Vec<WindowInfo>> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn window_action(&self, _: &WindowInfo, _: WindowAction) -> Result<bool> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn send_keys(&self, _: &WindowInfo, _: &[(String, Vec<String>)]) -> Result<bool> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn paste_text(&self, _: &WindowInfo, _: &str) -> Result<bool> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn scroll_window(&self, _: &WindowInfo, _: i32) -> Result<bool> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn click_window_relative(&self, _: &WindowInfo, _: i32, _: i32) -> Result<bool> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn read_uia(
            &self,
            _: &WindowInfo,
            _: usize,
            _: usize,
            _: bool,
        ) -> Result<UiaTreeSnapshot> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn invoke_uia(&self, _: &WindowInfo, _: &str, _: bool) -> Result<bool> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn set_value_uia(&self, _: &WindowInfo, _: &str, _: &str) -> Result<bool> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn click_uia(&self, _: &WindowInfo, _: &str) -> Result<bool> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn capture_window(&self, _: &WindowInfo, _: u32) -> Result<String> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn capture_screen(&self, _: u32) -> Result<ScreenCapture> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn crop_screen(&self, _: i32, _: i32, _: u32) -> Result<CropCapture> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn click_screen(&self, _: i32, _: i32) -> Result<OverlayClickResult> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn list_apps(&self) -> Result<Vec<AppEntry>> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn launch_app(&self, _: &str, _: Option<&str>) -> Result<Option<WindowInfo>> {
            Err(anyhow!("LinuxDesktopBackend is only supported on Linux"))
        }
        async fn apply_folder(&self, folder_path: &str, op: &FolderOp) -> Result<String> {
            kv_core::folder::apply_folder_op(folder_path, op)
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub use stub::LinuxDesktopBackend;

#[cfg(target_os = "linux")]
mod linux_impl {
    use super::*;
    use anyhow::Result;
    use async_trait::async_trait;
    use kv_core::types::*;
    use std::sync::Arc;

    pub struct LinuxDesktopBackend {
        a11y: Arc<a11y_linux::A11yWorker>,
        hud: Option<HudHandle>,
    }

    impl LinuxDesktopBackend {
        pub fn new(hud: Option<HudHandle>) -> Self {
            Self {
                a11y: Arc::new(a11y_linux::A11yWorker::new()),
                hud,
            }
        }
    }

    pub fn x11_available() -> bool {
        windows_linux::with_x11(|_, _, _, _, _, _| Ok(())).is_ok()
    }

    #[async_trait]
    impl DesktopBackend for LinuxDesktopBackend {
        async fn list_windows(
            &self,
            foreground_only: bool,
            with_frame: bool,
        ) -> Result<Vec<WindowInfo>> {
            let a11y = self.a11y.clone();
            tokio::task::spawn_blocking(move || {
                let mut rows = windows_linux::list_windows_sync(foreground_only, with_frame)?;
                for w in &mut rows {
                    if w.folder.is_none() && !w.min && windows_linux::is_file_manager_name(&w.name)
                    {
                        w.folder = a11y.read_file_manager_folder_sync(w).or_else(|| {
                            windows_linux::infer_folder_fallback(w.pid, &w.title, &w.name)
                        });
                    }
                }
                Ok(rows)
            })
            .await?
        }

        async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool> {
            let t = target.clone();
            let res = tokio::task::spawn_blocking(move || {
                damage_linux::invalidate_shadow_cache();
                windows_linux::window_action_sync(&t, action)
            })
            .await?;
            damage_linux::invalidate_shadow_cache();
            res
        }

        async fn send_keys(
            &self,
            target: &WindowInfo,
            chords: &[(String, Vec<String>)],
        ) -> Result<bool> {
            let t = target.clone();
            let c = chords.to_vec();
            Ok(tokio::task::spawn_blocking(move || input_linux::send_keys_sync(&t, &c)).await?)
        }

        async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool> {
            let t = target.clone();
            let s = text.to_string();
            Ok(tokio::task::spawn_blocking(move || input_linux::paste_text_sync(&t, &s)).await?)
        }

        async fn scroll_window(&self, target: &WindowInfo, delta_lines: i32) -> Result<bool> {
            let t = target.clone();
            Ok(tokio::task::spawn_blocking(move || {
                input_linux::scroll_window_sync(&t, delta_lines)
            })
            .await?)
        }

        async fn click_window_relative(
            &self,
            target: &WindowInfo,
            x_thousandths: i32,
            y_thousandths: i32,
        ) -> Result<bool> {
            let t = target.clone();
            Ok(tokio::task::spawn_blocking(move || {
                input_linux::click_window_relative_sync(&t, x_thousandths, y_thousandths)
            })
            .await?)
        }

        async fn click_window_relative_button(
            &self,
            target: &WindowInfo,
            x_thousandths: i32,
            y_thousandths: i32,
            button: MouseButton,
        ) -> Result<bool> {
            let t = target.clone();
            Ok(tokio::task::spawn_blocking(move || {
                input_linux::click_window_relative_button_sync(
                    &t,
                    x_thousandths,
                    y_thousandths,
                    button,
                )
            })
            .await?)
        }

        async fn drag_window_relative(
            &self,
            target: &WindowInfo,
            from_x_thousandths: i32,
            from_y_thousandths: i32,
            to_x_thousandths: i32,
            to_y_thousandths: i32,
        ) -> Result<bool> {
            let t = target.clone();
            Ok(tokio::task::spawn_blocking(move || {
                input_linux::drag_window_relative_sync(
                    &t,
                    from_x_thousandths,
                    from_y_thousandths,
                    to_x_thousandths,
                    to_y_thousandths,
                )
            })
            .await?)
        }

        async fn stroke_paths(
            &self,
            target: &WindowInfo,
            strokes: &[Vec<[i32; 2]>],
        ) -> Result<bool> {
            let t = target.clone();
            let s = strokes.to_vec();
            Ok(tokio::task::spawn_blocking(move || {
                input_linux::stroke_paths_window_relative_sync(&t, &s)
            })
            .await?)
        }

        async fn read_uia(
            &self,
            target: &WindowInfo,
            max_elements: usize,
            max_depth: usize,
            include_text: bool,
        ) -> Result<UiaTreeSnapshot> {
            let a11y = self.a11y.clone();
            let t = target.clone();
            tokio::task::spawn_blocking(move || {
                a11y.read_tree_sync(&t, max_elements, max_depth, include_text)
            })
            .await?
        }

        async fn invoke_uia(
            &self,
            target: &WindowInfo,
            key: &str,
            select_only: bool,
        ) -> Result<bool> {
            let a11y = self.a11y.clone();
            let t = target.clone();
            let k = key.to_string();
            tokio::task::spawn_blocking(move || a11y.invoke_sync(&t, &k, select_only)).await?
        }

        async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool> {
            let a11y = self.a11y.clone();
            let t = target.clone();
            let k = key.to_string();
            let s = text.to_string();
            tokio::task::spawn_blocking(move || a11y.set_value_sync(&t, &k, &s)).await?
        }

        async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool> {
            let a11y = self.a11y.clone();
            let t = target.clone();
            let k = key.to_string();
            tokio::task::spawn_blocking(move || a11y.click_sync(&t, &k)).await?
        }

        async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String> {
            let t = target.clone();
            tokio::task::spawn_blocking(move || capture_linux::capture_window_sync(&t, max_edge))
                .await?
        }

        async fn capture_window_gray(
            &self,
            target: &WindowInfo,
            max_edge: u32,
        ) -> Result<Option<(u32, u32, Vec<u8>)>> {
            let t = target.clone();
            tokio::task::spawn_blocking(move || {
                capture_linux::capture_window_gray_sync(&t, max_edge)
            })
            .await?
            .map(Some)
        }

        async fn capture_window_rgb(
            &self,
            target: &WindowInfo,
            max_edge: u32,
        ) -> Result<Option<(u32, u32, Vec<u8>)>> {
            let t = target.clone();
            tokio::task::spawn_blocking(move || {
                capture_linux::capture_window_rgb_sync(&t, max_edge)
            })
            .await?
            .map(Some)
        }

        async fn begin_visual_watch(&self, target: Option<&WindowInfo>) -> Option<u64> {
            let t = target.cloned();
            tokio::task::spawn_blocking(move || damage_linux::begin_visual_watch_sync(t.as_ref()))
                .await
                .ok()
                .flatten()
        }

        async fn wait_for_visual_settle(
            &self,
            target: Option<&WindowInfo>,
            watch_token: u64,
            quiet_ms: u64,
            max_wait_ms: u64,
            no_change_timeout_ms: u64,
        ) -> Option<kv_core::types::VisualSettleOutcome> {
            let t = target.cloned();
            tokio::task::spawn_blocking(move || {
                damage_linux::wait_for_visual_settle_sync(
                    t.as_ref(),
                    watch_token,
                    quiet_ms,
                    max_wait_ms,
                    no_change_timeout_ms,
                )
            })
            .await
            .ok()
            .flatten()
        }

        async fn capture_window_region(
            &self,
            target: &WindowInfo,
            region_norm: [i32; 4],
            max_edge: u32,
        ) -> Result<String> {
            let t = target.clone();
            tokio::task::spawn_blocking(move || {
                capture_linux::capture_window_region_sync(&t, region_norm, max_edge)
            })
            .await?
        }

        async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture> {
            tokio::task::spawn_blocking(move || capture_linux::capture_screen_sync(max_edge))
                .await?
        }

        async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture> {
            tokio::task::spawn_blocking(move || capture_linux::crop_screen_sync(x, y, size)).await?
        }

        async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult> {
            Ok(
                tokio::task::spawn_blocking(move || input_linux::click_screen_guarded(x, y))
                    .await?,
            )
        }

        async fn list_apps(&self) -> Result<Vec<AppEntry>> {
            Ok(tokio::task::spawn_blocking(apps_linux::list_apps_sync).await?)
        }

        async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>> {
            let q = query.to_string();
            let a = alt.map(|s| s.to_string());
            tokio::task::spawn_blocking(move || apps_linux::launch_app_sync(&q, a.as_deref()))
                .await?
        }

        async fn apply_folder(&self, folder_path: &str, op: &FolderOp) -> Result<String> {
            let p = folder_path.to_string();
            let o = op.clone();
            tokio::task::spawn_blocking(move || kv_core::folder::apply_folder_op(&p, &o)).await?
        }

        async fn run_command(
            &self,
            command: &str,
            cwd: Option<&str>,
            timeout_ms: u64,
        ) -> Result<ShellCommandResult> {
            let cmd = command.to_string();
            let dir = cwd.map(|s| s.to_string());
            tokio::task::spawn_blocking(move || {
                shell_linux::run_command_sync(&cmd, dir.as_deref(), timeout_ms)
            })
            .await?
        }

        fn emit_halo(&self, halo: &HaloTarget) {
            if let Some(h) = &self.hud {
                h.emit_halo(halo);
            }
        }

        fn clear_halo(&self) {
            if let Some(h) = &self.hud {
                h.clear_halo();
            }
        }

        fn available_memory_mb(&self) -> Option<u64> {
            let txt = std::fs::read_to_string("/proc/meminfo").ok()?;
            for line in txt.lines() {
                if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                    return Some(kb / 1024);
                }
            }
            None
        }

        async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision {
            if let Some(h) = &self.hud {
                h.request_confirmation(req).await
            } else {
                ConfirmDecision::Cancelled
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_impl::{x11_available, LinuxDesktopBackend};
#[cfg(target_os = "linux")]
pub use safety_linux::{
    cancel_and_release_inputs_now, clear_input_cancel, query_active_x11_inputs,
    release_all_inputs_on_fresh_x11, run_input_reaper_stdin_loop, InputReaperGuard, ReleaseReport,
};

#[cfg(test)]
mod luma_tests {
    use super::{scaled_dimensions, unpack_x11_pixels_to_gray_downscaled};

    const STD_MASKS: (u32, u32, u32) = (0x00ff_0000, 0x0000_ff00, 0x0000_00ff);

    #[test]
    fn scaled_dimensions_preserves_aspect_ratio() {
        assert_eq!(scaled_dimensions(1920, 1080, 480), (480, 270));
        assert_eq!(scaled_dimensions(3200, 2000, 1024), (1024, 640));
        assert_eq!(scaled_dimensions(800, 600, 1024), (800, 600));
        assert_eq!(scaled_dimensions(1280, 720, 0), (1280, 720));
    }

    #[test]
    fn unpack_x11_bgrx_native_matches_bt601_weights() {
        // 4x1 BGRX: red, green, blue, white
        let bgrx = [
            0u8, 0, 255, 255, // red -> 76
            0, 255, 0, 255, // green -> 150
            255, 0, 0, 255, // blue -> 29
            255, 255, 255, 255, // white -> 255
        ];
        let (w, h, gray) = unpack_x11_pixels_to_gray_downscaled(&bgrx, 4, 1, 0, STD_MASKS).unwrap();
        assert_eq!((w, h), (4, 1));
        assert_eq!(gray, vec![76, 150, 29, 255]);
    }

    #[test]
    fn unpack_x11_bgrx_box_downscale_averages_blocks_cleanly() {
        // 4x2 image: left 2x2 is pure white (255), right 2x2 is pure black (0) -> 2x1 [255, 0]
        let mut bgrx = Vec::with_capacity(4 * 2 * 4);
        for _y in 0..2 {
            for x in 0..4 {
                let v = if x < 2 { 255u8 } else { 0u8 };
                bgrx.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let (w, h, gray) = unpack_x11_pixels_to_gray_downscaled(&bgrx, 4, 2, 2, STD_MASKS).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(gray, vec![255, 0]);
    }
}

#[cfg(test)]
mod a11y_walk_tests {
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn extract_atspi_worker_py() -> String {
        let src = include_str!("a11y_linux.rs");
        let marker = "const ATSPI_WORKER_PY: &str = r#\"";
        let start = src
            .find(marker)
            .expect("ATSPI_WORKER_PY marker must exist in a11y_linux.rs")
            + marker.len();
        let rest = &src[start..];
        let end = rest
            .find("\"#;")
            .expect("ATSPI_WORKER_PY terminator must exist in a11y_linux.rs");
        rest[..end].to_string()
    }

    fn find_python_bin() -> Option<&'static str> {
        #[cfg(windows)]
        let candidates = ["python", "python3"];
        #[cfg(not(windows))]
        let candidates = ["python3", "python"];

        candidates.into_iter().find(|&bin| {
            Command::new(bin)
                .args(["-c", "import sys; assert sys.version_info[0] == 3"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
    }

    #[test]
    fn atspi_walk_tree_honest_truncation_dfs_order_and_value_writable() {
        let Some(py) = find_python_bin() else {
            panic!("Python 3 is required to verify AT-SPI walk_tree logic");
        };
        let worker_src = extract_atspi_worker_py();
        let cutoff = worker_src
            .find("\nfor line in sys.stdin:")
            .expect("main stdin loop must exist in ATSPI_WORKER_PY");
        let funcs_only = &worker_src[..cutoff];

        let harness = format!(
            r#"
import sys, types

class _StateType:
    SHOWING = 1
    ACTIVE = 2
    MODAL = 3
    EDITABLE = 4
    FOCUSED = 5
    ENABLED = 6
    SELECTED = 7
    CHECKED = 8
    READ_ONLY = 9

class _CoordType:
    SCREEN = 0

atspi_mod = types.SimpleNamespace(StateType=_StateType, CoordType=_CoordType)
gi_repo = types.ModuleType("gi.repository")
gi_repo.Atspi = atspi_mod
gi_mod = types.ModuleType("gi")
gi_mod.require_version = lambda *a, **kw: None
gi_mod.repository = gi_repo
sys.modules["gi"] = gi_mod
sys.modules["gi.repository"] = gi_repo

{funcs_only}

class FakeStateSet:
    def __init__(self, states):
        self._s = set(states)
    def contains(self, st):
        return st in self._s

class FakeText:
    def __init__(self, s):
        self._s = s
    def get_character_count(self):
        return len(self._s)
    def get_text(self, a, b):
        return self._s[a:b]

class FakeValue:
    def __init__(self, v):
        self._v = v
    def get_current_value(self):
        return self._v

class FakeAction:
    def __init__(self, n):
        self._n = n
    def get_n_actions(self):
        return self._n

class FakeComp:
    def __init__(self, rect):
        self._r = rect
    def get_extents(self, _coord):
        if self._r is None:
            return None
        x, y, w, h = self._r
        return types.SimpleNamespace(x=x, y=y, width=w, height=h)

class Node:
    def __init__(self, role, name="", states=None, children=None, text=None, val=None, actions=0, rect=(0, 0, 100, 30), has_editable_iface=False):
        self._role = role
        self._name = name
        self._states = states if states is not None else [_StateType.SHOWING, _StateType.ENABLED]
        self._children = list(children or [])
        self._text = text
        self._val = val
        self._actions = actions
        self._rect = rect
        self._has_editable_iface = has_editable_iface
    def get_state_set(self):
        return FakeStateSet(self._states)
    def get_role_name(self):
        return self._role
    def get_name(self):
        return self._name
    def get_description(self):
        return ""
    def get_text_iface(self):
        return FakeText(self._text) if self._text is not None else None
    def get_editable_text_iface(self):
        return object() if self._has_editable_iface else None
    def get_value_iface(self):
        return FakeValue(self._val) if self._val is not None else None
    def get_action_iface(self):
        return FakeAction(self._actions) if self._actions > 0 else None
    def get_component_iface(self):
        return FakeComp(self._rect)
    def get_child_count(self):
        return len(self._children)
    def get_child_at_index(self, idx):
        return self._children[idx]

# 1. Per-node child cap (> 160) marks truncated = True; == 160 marks truncated = False
root_161 = Node("frame", "Wide", children=[Node("push button", f"B{{i}}", actions=1) for i in range(161)])
els, trunc = walk_tree(root_161, 500, 8, False)
assert len(els) == 160, f"expected 160, got {{len(els)}}"
assert trunc is True, "exceeding 160 per-node child cap must set truncated=True"

root_160 = Node("frame", "Exact160", children=[Node("push button", f"B{{i}}", actions=1) for i in range(160)])
els, trunc = walk_tree(root_160, 500, 8, False)
assert len(els) == 160
assert trunc is False, "exact 160 children must not set truncated=True"

# 2. Exact max_depth boundary marks truncated=True ONLY when depth==max_depth has children
deep_root = Node("frame", "Deep", children=[
    Node("panel", "P1", children=[
        Node("panel", "P2", children=[
            Node("link", "DeepLink", actions=1),
        ]),
    ]),
])
els_d2, trunc_d2 = walk_tree(deep_root, 100, 2, False)
assert len(els_d2) == 0, f"depth 3 link must not be walked at max_depth=2: {{els_d2}}"
assert trunc_d2 is True, "skipped child at max_depth must set truncated=True"

els_d3, trunc_d3 = walk_tree(deep_root, 100, 3, False)
assert [e["name"] for e in els_d3] == ["DeepLink"]
assert trunc_d3 is False, "leaf at exact max_depth=3 must not set truncated=True"

# 3. Honest value_writable + text_editable + password protection + invisible filtering + DFS order
doc_tree = Node("frame", "Browser", children=[
    Node("document web", "ReadOnly Page", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.FOCUSED, _StateType.READ_ONLY], has_editable_iface=True, children=[
        Node("panel", "Group", children=[
            Node("table cell", "Cell 1", children=[Node("link", "Link 1", actions=1)]),
            Node("table cell", "Cell 2", children=[Node("link", "Link 2", actions=1)]),
        ]),
        Node("entry", "Search", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.EDITABLE], text="q"),
        Node("entry", "EditableIfaceOnly", has_editable_iface=True, text="v"),
        Node("entry", "NumericWithText", text="5", val=5),
        Node("entry", "NumericEmptyText", text="", val=5),
        Node("text", "StaticTextEditRole", text="display-only"),
        Node("entry", "ReadOnlyInput", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.EDITABLE, _StateType.READ_ONLY], text="fixed"),
        Node("entry", "DisabledInput", states=[_StateType.SHOWING, _StateType.EDITABLE], text="nope"),
        Node("password text", "Pass", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.EDITABLE], text="hunter2"),
        Node("slider", "Volume", val=42),
        Node("slider", "StatelessSlider"),
        Node("push button", "HiddenBtn", states=[_StateType.ENABLED], actions=1),
        Node("push button", "DeleteEditableBtn", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.EDITABLE], actions=1),
        Node("document text", "", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.EDITABLE]),
    ]),
    Node("document text", "Editable Doc", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.EDITABLE]),
    Node("document text", "Disabled Doc", states=[_StateType.SHOWING, _StateType.EDITABLE]),
    Node("document text", "ReadOnly Editable Doc", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.EDITABLE, _StateType.READ_ONLY]),
])
els, trunc = walk_tree(doc_tree, 100, 10, True)
assert trunc is False
by_name = {{e["name"]: e for e in els}}
assert "HiddenBtn" not in by_name, "non-SHOWING node must be filtered"
assert by_name["ReadOnly Page"]["value_writable"] is False
assert by_name["ReadOnly Page"]["text_editable"] is False
assert by_name["Editable Doc"]["value_writable"] is True
assert by_name["Editable Doc"]["text_editable"] is True
assert by_name["Disabled Doc"]["value_writable"] is False
assert by_name["Disabled Doc"]["text_editable"] is False
assert by_name["ReadOnly Editable Doc"]["value_writable"] is False
assert by_name["ReadOnly Editable Doc"]["text_editable"] is False
assert by_name["Search"]["value_writable"] is True
assert by_name["EditableIfaceOnly"]["value_writable"] is True
assert by_name["NumericWithText"]["value_writable"] is True, "Value-iface Edit with existing text must remain writable"
assert by_name["NumericEmptyText"]["value_writable"] is True, "Value-iface Edit with empty text must remain writable"
assert by_name["StaticTextEditRole"]["value_writable"] is False, "Edit without EDITABLE/EditableText/Value must not be writable"
assert by_name["ReadOnlyInput"]["value_writable"] is False
assert by_name["DisabledInput"]["value_writable"] is False
assert by_name["Volume"]["value_writable"] is True
assert by_name["StatelessSlider"]["value_writable"] is False, "Slider without Value interface must not be writable"
assert by_name["DeleteEditableBtn"]["value_writable"] is False, "Actionable Button with spurious EDITABLE state must not report value_writable"
assert by_name["Pass"]["password"] is True
assert by_name["Pass"]["value"] is None, "password value must not be leaked"

# Nested unnamed editable Document inside read-only web Document must be retained
nested_editable_docs = [e for e in els if e["kind"] == "Document" and e["inside_doc"] and e["text_editable"]]
assert len(nested_editable_docs) == 1, f"expected nested editable Document to be retained, got {{nested_editable_docs}}"
assert nested_editable_docs[0]["value_writable"] is True

# Focused text-only web page with include_text=False still reports value_writable=False & text_editable=False
text_only_web = Node("frame", "Browser", children=[
    Node("page tab", "Article", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.SELECTED]),
    Node("entry", "Address", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.EDITABLE]),
    Node("document web", "Article", states=[_StateType.SHOWING, _StateType.ENABLED, _StateType.FOCUSED, _StateType.READ_ONLY], children=[
        Node("paragraph", "Body text"),
    ]),
])
web_els, web_trunc = walk_tree(text_only_web, 100, 10, False)
assert web_trunc is False
web_doc = [e for e in web_els if e["kind"] == "Document"][0]
assert web_doc["value_writable"] is False
assert web_doc["text_editable"] is False

# Verify DFS pre-order inside Group -> Cell -> Link
dfs_names = [e["name"] for e in els if e["name"] in ("Cell 1", "Link 1", "Cell 2", "Link 2")]
assert dfs_names == ["Cell 1", "Link 1", "Cell 2", "Link 2"], f"unexpected DFS order: {{dfs_names}}"

print("OK")
"#
        );

        let mut child = Command::new(py)
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn python harness");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(harness.as_bytes())
            .expect("write harness");
        let output = child.wait_with_output().expect("wait python harness");
        assert!(
            output.status.success(),
            "AT-SPI walk_tree python test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
