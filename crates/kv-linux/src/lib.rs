pub mod apps_linux;
pub mod hud_linux;

#[cfg(target_os = "linux")]
mod a11y_linux;
#[cfg(target_os = "linux")]
pub mod capture_linux;
#[cfg(target_os = "linux")]
pub mod input_linux;
#[cfg(target_os = "linux")]
pub mod safety_linux;
#[cfg(target_os = "linux")]
mod shell_linux;
#[cfg(target_os = "linux")]
pub mod windows_linux;

pub use hud_linux::{HudHandle, HudSignal};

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
            tokio::task::spawn_blocking(move || windows_linux::window_action_sync(&t, action))
                .await?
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
