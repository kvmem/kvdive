pub mod audio_monitor;
pub mod display_geom;
pub mod folder;
pub mod hud_render;
#[allow(dead_code)]
pub(crate) mod hud_state;
pub mod uia_tree;

pub use audio_monitor::{
    is_external_playback_sounding, probe_default_render_endpoint, AudioEndpointFormFactor,
    MediaGateTracker, MediaGuardMode, PlaybackGateEvent, RenderEndpointInfo, SessionSoundActivity,
    SpeakerPlaybackMonitor,
};

#[cfg(windows)]
mod apps_win;
#[cfg(windows)]
mod capture_win;
#[cfg(windows)]
mod dxgi_win;
#[cfg(windows)]
mod hud_webview;
#[cfg(windows)]
mod hud_win;
#[cfg(windows)]
mod input_win;
#[cfg(windows)]
mod shell_win;
#[cfg(windows)]
mod uia_win;
#[cfg(windows)]
mod win_system;
#[cfg(windows)]
mod windows_win;

#[cfg(windows)]
pub(crate) const KVDIVE_INPUT_EXTRA_INFO: usize = 0x4B56_4456;

#[cfg(windows)]
pub use hud_win::{HudHandle, HudSignal};
#[cfg(windows)]
pub use input_win::{get_clipboard_unicode, set_clipboard_unicode};
#[cfg(windows)]
pub use win_system::{
    hide_console_if_standalone, is_autostart_enabled, is_current_process_elevated,
    is_low_memory_pressure, protect_secret_dpapi, set_autostart_enabled, system_memory_status,
    unprotect_secret_dpapi, InstanceLock, WindowsMemoryStatus,
};

#[cfg(not(windows))]
mod stub {
    use anyhow::{anyhow, Result};
    use async_trait::async_trait;
    pub use kv_core::hud_hub::HudSignal;
    use kv_core::types::*;
    use tokio::sync::mpsc::UnboundedSender;

    #[derive(Clone)]
    pub struct HudHandle;

    pub struct InstanceLock;

    impl InstanceLock {
        pub fn acquire_default() -> Result<Self> {
            Ok(Self)
        }
    }

    impl HudHandle {
        pub fn start(_headless: bool, _takeover: bool, _tx: UnboundedSender<HudSignal>) -> Self {
            Self
        }
        pub fn update(&self, _ev: &HudEvent) {}
        pub fn set_audio_level(&self, _level: f32) {}
        pub fn set_kv_metrics(&self, _metrics: HudKvMetrics) {}
        pub fn set_sound_enabled(&self, _enabled: bool) {}
        pub fn set_hud_paused(&self, _paused: bool) {}
        pub fn set_settings(&self, _settings: kv_core::hud_hub::HudSettingsState) {}
        pub fn set_voice_test(&self, _state: Option<kv_core::hud_hub::HudVoiceTestState>) {}
        pub fn set_routines(&self, _routines: Vec<kv_core::hud_hub::HudRoutineView>) {}
        pub fn set_undo_snapshots(&self, _snapshots: Vec<kv_core::hud_hub::HudUndoSnapshotView>) {}
        pub fn set_undo_feedback(&self, _feedback: Option<kv_core::hud_hub::HudUndoFeedback>) {}
        pub fn set_voice_hotkey_mode(&self, _mode: &str) {}
        pub fn set_ptt_mode(&self, _enabled: bool) {}
        pub fn ptt_shortcut_label(&self) -> Option<String> {
            None
        }
        pub fn set_takeover_active(&self, _active: bool) {}
        pub fn begin_turn(&self, _prompt: &str) {}
        pub fn push_activity(&self, _ev: &ActivityEvent) {}
        pub fn finish_turn(&self, _state: &str, _label: &str, _reply: &str, _elapsed_ms: u64) {}
        pub fn finish_turn_with_artifacts(
            &self,
            _state: &str,
            _label: &str,
            _reply: &str,
            _elapsed_ms: u64,
            _artifacts: &[String],
        ) {
        }
        pub fn set_worker_status(&self, _status: Option<WorkerHudStatus>) {}
        pub fn notify_balloon(&self, _title: &str, _body: &str) {}
        pub fn emit_halo(&self, _halo: &HaloTarget) {}
        pub fn clear_halo(&self) {}
        pub async fn request_confirmation(&self, _req: &ConfirmRequest) -> ConfirmDecision {
            ConfirmDecision::Confirmed
        }
        pub fn confirm_button_rects_screen(&self) -> Option<([i32; 4], [i32; 4], [i32; 4])> {
            None
        }
        pub fn close(&self) {}
    }

    pub struct WinDesktopBackend;

    impl WinDesktopBackend {
        pub fn new(_hud: Option<HudHandle>) -> Self {
            Self
        }
    }

    #[async_trait]
    impl DesktopBackend for WinDesktopBackend {
        async fn list_windows(&self, _: bool, _: bool) -> Result<Vec<WindowInfo>> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn window_action(&self, _: &WindowInfo, _: WindowAction) -> Result<bool> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn send_keys(&self, _: &WindowInfo, _: &[(String, Vec<String>)]) -> Result<bool> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn paste_text(&self, _: &WindowInfo, _: &str) -> Result<bool> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn scroll_window(&self, _: &WindowInfo, _: i32) -> Result<bool> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn click_window_relative(&self, _: &WindowInfo, _: i32, _: i32) -> Result<bool> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn read_uia(
            &self,
            _: &WindowInfo,
            _: usize,
            _: usize,
            _: bool,
        ) -> Result<UiaTreeSnapshot> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn invoke_uia(&self, _: &WindowInfo, _: &str, _: bool) -> Result<bool> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn set_value_uia(&self, _: &WindowInfo, _: &str, _: &str) -> Result<bool> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn click_uia(&self, _: &WindowInfo, _: &str) -> Result<bool> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn capture_window(&self, _: &WindowInfo, _: u32) -> Result<String> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn capture_screen(&self, _: u32) -> Result<ScreenCapture> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn crop_screen(&self, _: i32, _: i32, _: u32) -> Result<CropCapture> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn click_screen(&self, _: i32, _: i32) -> Result<OverlayClickResult> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn list_apps(&self) -> Result<Vec<AppEntry>> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn launch_app(&self, _: &str, _: Option<&str>) -> Result<Option<WindowInfo>> {
            Err(anyhow!("WinDesktopBackend is only supported on Windows"))
        }
        async fn apply_folder(&self, folder_path: &str, op: &FolderOp) -> Result<String> {
            crate::folder::apply_folder_op(folder_path, op)
        }
    }
}

#[cfg(not(windows))]
pub use stub::{HudHandle, HudSignal, InstanceLock, WinDesktopBackend};

#[cfg(not(windows))]
pub fn hide_console_if_standalone(_force_hide: bool) -> bool {
    false
}
#[cfg(not(windows))]
pub fn is_autostart_enabled() -> bool {
    false
}
#[cfg(not(windows))]
pub fn set_autostart_enabled(_enabled: bool) -> anyhow::Result<()> {
    Ok(())
}
#[cfg(not(windows))]
pub fn protect_secret_dpapi(plain: &str) -> anyhow::Result<String> {
    Ok(plain.to_string())
}
#[cfg(not(windows))]
pub fn unprotect_secret_dpapi(stored: &str) -> Option<String> {
    let t = stored.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}
#[cfg(not(windows))]
pub fn is_current_process_elevated() -> bool {
    false
}

#[cfg(not(windows))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsMemoryStatus {
    pub avail_phys_mb: u64,
    pub total_phys_mb: u64,
    pub memory_load_pct: u32,
}

#[cfg(not(windows))]
pub fn system_memory_status() -> Option<WindowsMemoryStatus> {
    None
}

#[cfg(not(windows))]
pub fn is_low_memory_pressure() -> bool {
    false
}

/// Enable process-wide Per-Monitor V2 DPI awareness on Windows so `SendInput`, `GetWindowRect`,
/// `GetSystemMetrics`, `WH_MOUSE_LL`, UIA, and WebView2 all share a single physical virtual-screen
/// coordinate space across mixed-DPI laptop + external monitor setups.
#[cfg(windows)]
pub fn init_process_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(not(windows))]
pub fn init_process_dpi_awareness() {}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use anyhow::Result;
    use async_trait::async_trait;
    use kv_core::types::*;
    use std::sync::Arc;

    pub struct WinDesktopBackend {
        uia: Arc<uia_win::UiaWorker>,
        hud: Option<HudHandle>,
    }

    impl WinDesktopBackend {
        pub fn new(hud: Option<HudHandle>) -> Self {
            Self {
                uia: Arc::new(uia_win::UiaWorker::spawn()),
                hud,
            }
        }
    }

    #[async_trait]
    impl DesktopBackend for WinDesktopBackend {
        async fn list_windows(
            &self,
            foreground_only: bool,
            with_frame: bool,
        ) -> Result<Vec<WindowInfo>> {
            // Skip cross-process UIA `GetFocusedElement` IPC on lightweight foreground identity
            // checks (`foreground_only=true, with_frame=false`) used by `resolve_window_arg`,
            // focus guards, and title polling — keeps hot-path window queries <1ms and avoids
            // contending with the background UIA lane.
            let focused_ctrl = if with_frame || !foreground_only {
                self.uia.focused_control().await
            } else {
                None
            };
            tokio::task::spawn_blocking(move || {
                windows_win::list_windows_sync(foreground_only, with_frame, focused_ctrl)
            })
            .await
            .map_err(Into::into)
        }

        async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool> {
            let t = target.clone();
            tokio::task::spawn_blocking(move || windows_win::window_action_sync(&t, action)).await?
        }

        async fn send_keys(
            &self,
            target: &WindowInfo,
            chords: &[(String, Vec<String>)],
        ) -> Result<bool> {
            let t = target.clone();
            let c = chords.to_vec();
            let res = tokio::task::spawn_blocking(move || input_win::send_keys_sync(&t, &c))
                .await?
                .map_err(anyhow::Error::msg);
            capture_win::invalidate_capture_cache();
            res?;
            Ok(true)
        }

        async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool> {
            let t = target.clone();
            let s = text.to_string();
            let res = tokio::task::spawn_blocking(move || input_win::paste_text_sync(&t, &s))
                .await?
                .map_err(anyhow::Error::msg);
            capture_win::invalidate_capture_cache();
            res?;
            Ok(true)
        }

        async fn scroll_window(&self, target: &WindowInfo, delta_lines: i32) -> Result<bool> {
            let t = target.clone();
            let res =
                tokio::task::spawn_blocking(move || input_win::scroll_window_sync(&t, delta_lines))
                    .await?
                    .map_err(anyhow::Error::msg);
            capture_win::invalidate_capture_cache();
            res?;
            Ok(true)
        }

        async fn click_window_relative(
            &self,
            target: &WindowInfo,
            x_thousandths: i32,
            y_thousandths: i32,
        ) -> Result<bool> {
            let t = target.clone();
            let res = tokio::task::spawn_blocking(move || {
                input_win::click_window_relative_button_sync(
                    &t,
                    x_thousandths,
                    y_thousandths,
                    MouseButton::Left,
                )
            })
            .await?
            .map_err(anyhow::Error::msg);
            capture_win::invalidate_capture_cache();
            res?;
            Ok(true)
        }

        async fn click_window_relative_button(
            &self,
            target: &WindowInfo,
            x_thousandths: i32,
            y_thousandths: i32,
            button: MouseButton,
        ) -> Result<bool> {
            let t = target.clone();
            let res = tokio::task::spawn_blocking(move || {
                input_win::click_window_relative_button_sync(
                    &t,
                    x_thousandths,
                    y_thousandths,
                    button,
                )
            })
            .await?
            .map_err(anyhow::Error::msg);
            capture_win::invalidate_capture_cache();
            res?;
            Ok(true)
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
            let res = tokio::task::spawn_blocking(move || {
                input_win::drag_window_relative_sync(
                    &t,
                    from_x_thousandths,
                    from_y_thousandths,
                    to_x_thousandths,
                    to_y_thousandths,
                )
            })
            .await?
            .map_err(anyhow::Error::msg);
            capture_win::invalidate_capture_cache();
            res?;
            Ok(true)
        }

        async fn stroke_paths(
            &self,
            target: &WindowInfo,
            strokes: &[Vec<[i32; 2]>],
        ) -> Result<bool> {
            let t = target.clone();
            let s = strokes.to_vec();
            let res = tokio::task::spawn_blocking(move || {
                input_win::stroke_paths_window_relative_sync(&t, &s)
            })
            .await?
            .map_err(anyhow::Error::msg);
            capture_win::invalidate_capture_cache();
            res?;
            Ok(true)
        }

        async fn read_uia(
            &self,
            target: &WindowInfo,
            max_elements: usize,
            max_depth: usize,
            include_text: bool,
        ) -> Result<UiaTreeSnapshot> {
            self.uia
                .read_tree(target, max_elements, max_depth, include_text)
                .await
        }

        async fn invoke_uia(
            &self,
            target: &WindowInfo,
            key: &str,
            select_only: bool,
        ) -> Result<bool> {
            let (ok, halo) = self.uia.invoke(target, key, select_only).await?;
            if ok {
                if let (Some(hud), Some(h)) = (&self.hud, halo) {
                    hud.emit_halo(&h);
                }
            }
            Ok(ok)
        }

        async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool> {
            let (ok, halo) = self.uia.set_value(target, key, text).await?;
            if ok {
                if let (Some(hud), Some(h)) = (&self.hud, halo) {
                    hud.emit_halo(&h);
                }
            }
            Ok(ok)
        }

        async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool> {
            let (ok, halo) = self.uia.click(target, key).await?;
            if ok {
                if let (Some(hud), Some(h)) = (&self.hud, halo) {
                    hud.emit_halo(&h);
                }
            }
            Ok(ok)
        }

        async fn control_at_point(&self, x: i32, y: i32) -> Option<String> {
            self.uia.element_at_point(x, y).await
        }

        async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String> {
            let t = target.clone();
            tokio::task::spawn_blocking(move || capture_win::capture_window_sync(&t, max_edge))
                .await?
        }

        async fn capture_window_gray(
            &self,
            target: &WindowInfo,
            max_edge: u32,
        ) -> Result<Option<(u32, u32, Vec<u8>)>> {
            let t = target.clone();
            tokio::task::spawn_blocking(move || capture_win::capture_window_gray_sync(&t, max_edge))
                .await?
                .map(Some)
        }

        async fn capture_window_rgb(
            &self,
            target: &WindowInfo,
            max_edge: u32,
        ) -> Result<Option<(u32, u32, Vec<u8>)>> {
            let t = target.clone();
            tokio::task::spawn_blocking(move || capture_win::capture_window_rgb_sync(&t, max_edge))
                .await?
                .map(Some)
        }

        async fn begin_visual_watch(&self, target: Option<&WindowInfo>) -> Option<u64> {
            let t = target.cloned();
            tokio::task::spawn_blocking(move || dxgi_win::begin_visual_watch_sync(t.as_ref()))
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
                dxgi_win::wait_for_visual_settle_sync(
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
                capture_win::capture_window_region_sync(&t, region_norm, max_edge)
            })
            .await?
        }

        async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture> {
            tokio::task::spawn_blocking(move || capture_win::capture_screen_sync(max_edge)).await?
        }

        async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture> {
            tokio::task::spawn_blocking(move || capture_win::crop_screen_sync(x, y, size)).await?
        }

        async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult> {
            Ok(tokio::task::spawn_blocking(move || input_win::click_screen_guarded(x, y)).await?)
        }

        async fn list_apps(&self) -> Result<Vec<AppEntry>> {
            Ok(tokio::task::spawn_blocking(apps_win::list_apps_sync).await?)
        }

        async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>> {
            let q = query.to_string();
            let a = alt.map(|s| s.to_string());
            tokio::task::spawn_blocking(move || apps_win::launch_app_sync(&q, a.as_deref())).await?
        }

        async fn apply_folder(&self, folder_path: &str, op: &FolderOp) -> Result<String> {
            let p = folder_path.to_string();
            let o = op.clone();
            tokio::task::spawn_blocking(move || folder::apply_folder_op(&p, &o)).await?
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
                shell_win::run_command_sync(&cmd, dir.as_deref(), timeout_ms)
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
            win_system::system_memory_status().map(|s| s.avail_phys_mb)
        }

        async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision {
            if let Some(h) = &self.hud {
                h.request_confirmation(req).await
            } else {
                ConfirmDecision::Confirmed
            }
        }
    }
}

#[cfg(windows)]
pub use win_impl::WinDesktopBackend;

#[cfg(test)]
mod input_tag_regression_tests {
    /// Strip `#[cfg(test)]` tail blocks and line/block comments so the source check inspects
    /// only production Rust code (and runs identically on both Windows and Linux CI).
    fn strip_comments_and_tests(src: &str) -> String {
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        let bytes = prod.as_bytes();
        let mut out = String::with_capacity(prod.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'"' {
                // Preserve string literals verbatim so `"https://..."` or `"/*"` never gets stripped.
                out.push('"');
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        let ch = prod[i..].chars().next().unwrap();
                        out.push(ch);
                        i += ch.len_utf8();
                        if i < bytes.len() {
                            let esc = prod[i..].chars().next().unwrap();
                            out.push(esc);
                            i += esc.len_utf8();
                        }
                    } else if bytes[i] == b'"' {
                        out.push('"');
                        i += 1;
                        break;
                    } else {
                        let ch = prod[i..].chars().next().unwrap();
                        out.push(ch);
                        i += ch.len_utf8();
                    }
                }
            } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                i += 2;
                let mut depth = 1usize;
                while i + 1 < bytes.len() && depth > 0 {
                    if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        let ch = prod[i..].chars().next().unwrap();
                        i += ch.len_utf8();
                    }
                }
                if depth > 0 {
                    break;
                }
            } else {
                let ch = prod[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        out
    }

    fn has_untagged_dw_extra_info_zero(prod_code: &str) -> bool {
        let compact: String = prod_code
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let mut rest = compact.as_str();
        while let Some(pos) = rest.find("dwExtraInfo:0") {
            let after = &rest[pos + "dwExtraInfo:0".len()..];
            // Read the full numeric literal token (e.g. `0`, `0usize`, `0_usize`, `0x0`, `0x4B56`).
            let tok_len = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            let tail = &after[..tok_len];
            let is_zero_literal = tail.is_empty()
                || tail.starts_with("usize")
                || tail.starts_with("_usize")
                || tail
                    .strip_prefix('x')
                    .or_else(|| tail.strip_prefix('X'))
                    .is_some_and(|hex| {
                        let digits = hex
                            .trim_end_matches("usize")
                            .trim_matches('_');
                        !digits.is_empty() && digits.chars().all(|c| c == '0' || c == '_')
                    })
                || tail.chars().all(|c| c == '0' || c == '_');
            if is_zero_literal {
                return true;
            }
            rest = &after[tok_len..];
        }
        false
    }

    #[test]
    fn windows_sendinput_sources_have_zero_untagged_dw_extra_info_zero() {
        for (name, src) in [
            ("input_win.rs", include_str!("input_win.rs")),
            ("windows_win.rs", include_str!("windows_win.rs")),
        ] {
            let prod = strip_comments_and_tests(src);
            assert!(
                prod.contains("KVDIVE_INPUT_EXTRA_INFO"),
                "{name} must tag SendInput events with KVDIVE_INPUT_EXTRA_INFO"
            );
            assert!(
                !has_untagged_dw_extra_info_zero(&prod),
                "{name} contains forbidden untagged `dwExtraInfo: 0` in production SendInput code"
            );
        }
        // Self-check the detector catches untagged zero variants while allowing non-zero hex tags.
        assert!(has_untagged_dw_extra_info_zero("mi: MOUSEINPUT { dwExtraInfo: 0, }"));
        assert!(has_untagged_dw_extra_info_zero("dwExtraInfo : 0\n}"));
        assert!(has_untagged_dw_extra_info_zero("dwExtraInfo: 0usize,"));
        assert!(has_untagged_dw_extra_info_zero("dwExtraInfo: 0_usize,"));
        assert!(has_untagged_dw_extra_info_zero("dwExtraInfo: 0x0,"));
        assert!(!has_untagged_dw_extra_info_zero("dwExtraInfo: 0x4B56_4456,"));
        assert!(!has_untagged_dw_extra_info_zero("dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,"));
        // URL strings must not be stripped as line comments.
        let kept = strip_comments_and_tests("let u = \"https://example.com\";\ndwExtraInfo: 0,");
        assert!(has_untagged_dw_extra_info_zero(&kept));
    }
}
