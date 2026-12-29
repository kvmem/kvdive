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
