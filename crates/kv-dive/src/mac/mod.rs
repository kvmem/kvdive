//! Native macOS desktop automation backend (CoreGraphics + AXUIElement + ScreenCaptureKit CLI).

mod a11y;
mod apps;
mod capture;
mod ffi;
mod hud;
mod input;
mod instance_lock;
mod shell;
mod windows;

use anyhow::Result;
use async_trait::async_trait;
use kv_core::types::{
    AppEntry, ConfirmDecision, ConfirmRequest, CropCapture, DesktopBackend, FolderOp, HaloTarget,
    MouseButton, OverlayClickResult, ScreenCapture, ShellCommandResult, UiaTreeSnapshot,
    WindowAction, WindowInfo,
};
use std::sync::Arc;

pub use ffi::{accessibility_trusted, main_display_bounds, screen_recording_granted};
pub use hud::{HudHandle, HudSignal};
pub use input::{cancel_and_release_inputs_now, clear_input_cancel};
pub use instance_lock::InstanceLock;

pub struct MacDesktopBackend {
    a11y: Arc<a11y::MacA11yCache>,
    hud: Option<HudHandle>,
}

impl MacDesktopBackend {
    pub fn new(hud: Option<HudHandle>) -> Self {
        Self {
            a11y: Arc::new(a11y::MacA11yCache::new()),
            hud,
        }
    }
}

#[async_trait]
impl DesktopBackend for MacDesktopBackend {
    async fn list_windows(
        &self,
        foreground_only: bool,
        with_frame: bool,
    ) -> Result<Vec<WindowInfo>> {
        tokio::task::spawn_blocking(move || windows::list_windows_sync(foreground_only, with_frame))
            .await?
    }

    async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool> {
        let t = target.clone();
        tokio::task::spawn_blocking(move || windows::window_action_sync(&t, action)).await?
    }

    async fn send_keys(
        &self,
        target: &WindowInfo,
        chords: &[(String, Vec<String>)],
    ) -> Result<bool> {
        let t = target.clone();
        let c = chords.to_vec();
        Ok(tokio::task::spawn_blocking(move || input::send_keys_sync(&t, &c)).await?)
    }

    async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool> {
        let t = target.clone();
        let s = text.to_string();
        Ok(tokio::task::spawn_blocking(move || input::paste_text_sync(&t, &s)).await?)
    }

    async fn scroll_window(&self, target: &WindowInfo, delta_lines: i32) -> Result<bool> {
        let t = target.clone();
        Ok(tokio::task::spawn_blocking(move || input::scroll_window_sync(&t, delta_lines)).await?)
    }

    async fn click_window_relative(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
    ) -> Result<bool> {
        self.click_window_relative_button(target, x_thousandths, y_thousandths, MouseButton::Left)
            .await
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
            input::click_window_relative_button_sync(&t, x_thousandths, y_thousandths, button)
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
            input::drag_window_relative_sync(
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
            input::stroke_paths_window_relative_sync(&t, &s)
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

    async fn invoke_uia(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool> {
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

    async fn control_at_point(&self, x: i32, y: i32) -> Option<String> {
        tokio::task::spawn_blocking(move || a11y::control_at_point_sync(x, y))
            .await
            .ok()
            .flatten()
    }

    async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String> {
        let t = target.clone();
        tokio::task::spawn_blocking(move || capture::capture_window_sync(&t, max_edge)).await?
    }

    async fn capture_window_gray(
        &self,
        target: &WindowInfo,
        max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        let t = target.clone();
        tokio::task::spawn_blocking(move || capture::capture_window_gray_sync(&t, max_edge))
            .await?
            .map(Some)
    }

    async fn capture_window_rgb(
        &self,
        target: &WindowInfo,
        max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        let t = target.clone();
        tokio::task::spawn_blocking(move || capture::capture_window_rgb_sync(&t, max_edge))
            .await?
            .map(Some)
    }

    async fn capture_window_region(
        &self,
        target: &WindowInfo,
        region_norm: [i32; 4],
        max_edge: u32,
    ) -> Result<String> {
        let t = target.clone();
        tokio::task::spawn_blocking(move || {
            capture::capture_window_region_sync(&t, region_norm, max_edge)
        })
        .await?
    }

    async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture> {
        tokio::task::spawn_blocking(move || capture::capture_screen_sync(max_edge)).await?
    }

    async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture> {
        tokio::task::spawn_blocking(move || capture::crop_screen_sync(x, y, size)).await?
    }

    async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult> {
        Ok(tokio::task::spawn_blocking(move || input::click_screen_guarded(x, y)).await?)
    }

    async fn list_apps(&self) -> Result<Vec<AppEntry>> {
        Ok(tokio::task::spawn_blocking(apps::list_apps_sync).await?)
    }

    async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>> {
        let q = query.to_string();
        let a = alt.map(|s| s.to_string());
        tokio::task::spawn_blocking(move || apps::launch_app_sync(&q, a.as_deref())).await?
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
        tokio::task::spawn_blocking(move || shell::run_command_sync(&cmd, dir.as_deref(), timeout_ms))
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
