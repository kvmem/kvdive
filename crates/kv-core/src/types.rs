use anyhow::Result;
use async_trait::async_trait;
use kv_client::LlmApiMode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }
    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }
    pub fn bounds_str(&self) -> String {
        format!("{},{},{},{}", self.left, self.top, self.right, self.bottom)
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WindowInfo {
    pub id: String,
    pub pid: u32,
    pub start: String,
    pub exe: String,
    pub name: String,
    #[serde(default)]
    pub uwp: Option<String>,
    #[serde(default, rename = "appId")]
    pub app_id: Option<String>,
    pub title: String,
    pub active: bool,
    pub min: bool,
    #[serde(default)]
    pub bounds: Option<String>,
    #[serde(default)]
    pub control: Option<String>,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default, rename = "docPath")]
    pub doc_path: Option<String>,
    #[serde(default, rename = "selectedFiles", skip_serializing_if = "Vec::is_empty")]
    pub selected_files: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub elevated: bool,
    #[serde(default)]
    pub frame: Option<String>,
    #[serde(default, rename = "clipSeq")]
    pub clip_seq: Option<u32>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default, rename = "preferredId")]
    pub preferred_id: Option<String>,
    #[serde(default)]
    pub selector: Option<String>,
}

impl WindowInfo {
    pub fn same_identity(&self, other: &WindowInfo) -> bool {
        self.id == other.id
            && self.pid == other.pid
            && self.start == other.start
            && self.exe == other.exe
            && self.selector == other.selector
            && self.app_id == other.app_id
    }

    pub fn is_self_window(&self) -> bool {
        let t = self.title.trim();
        let exe_low = self.exe.to_lowercase();
        t == "KV-Dive"
            || t == "KV-Dive HUD"
            || t == "KV-Dive Halo"
            || t.starts_with("KV-Dive 慢脑")
            || t.starts_with("KV-Dive Worker")
            || t.contains("KV-Dive.cmd")
            || t.contains("kv-dive.exe")
            || exe_low.ends_with("/kv-dive")
            || exe_low.ends_with("\\kv-dive.exe")
            || exe_low == "kv-dive"
            || exe_low == "kv-dive.exe"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppEntry {
    pub id: String,
    pub display_name: String,
    pub exe: Option<String>,
    pub is_running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiaElement {
    pub key: String,
    pub kind: String,
    pub name: String,
    pub value: Option<String>,
    pub focused: bool,
    pub enabled: bool,
    pub value_writable: bool,
    pub invoke_pattern: bool,
    pub select_pattern: bool,
    pub selected: bool,
    pub password: bool,
    pub inside_doc: bool,
    pub shallow: bool,
    pub bounds: Option<[i32; 4]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiaTreeSnapshot {
    pub window_id: String,
    pub title: String,
    pub bounds: String,
    pub elements: Vec<UiaElement>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayWindow {
    pub id: String,
    pub title: String,
    pub bounds: [i32; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenCapture {
    pub screen: Rect,
    pub protected: Vec<[i32; 4]>,
    pub overlays: Vec<OverlayWindow>,
    pub image_data_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CropCapture {
    pub crop_bounds: [i32; 4],
    pub image_data_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayClickResult {
    pub dispatched: bool,
    pub blocked: Option<String>,
    pub x: i32,
    pub y: i32,
    pub changed: bool,
    pub changed_cells: usize,
    pub max_delta: u8,
    pub window_gone: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WindowAction {
    Focus,
    Fit,
    Minimize,
    Maximize,
    Restore,
    Close,
    CloseAll,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Double,
    Hover,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderOp {
    pub op: String, // mkdir | rename | copy
    pub name: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub dest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellCommandResult {
    pub ok: bool,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub cwd: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Thinking,
    Observe,
    Action,
    Done,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub kind: ActivityKind,
    pub elapsed_ms: u64,
    pub summary: String,
    #[serde(default)]
    pub detail: String,
}

pub type ActivitySink = std::sync::Arc<dyn Fn(ActivityEvent) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudEvent {
    pub state: String,
    pub label: String,
    pub detail: String,
    pub sound: bool,
    pub tts: String,
}

/// Live snapshot of background slow-brain worker activity rendered inside the
/// floating HUD capsule and system tray menu.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerHudStatus {
    pub running_count: usize,
    pub job_id: String,
    pub task_preview: String,
    pub stage: String,
    pub elapsed_sec: u64,
    pub recent_step: String,
    #[serde(default)]
    pub recent_steps: Vec<String>,
    pub yielded_for_fg: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaloStyle {
    #[default]
    Click,
    Preview,
    Risky,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HaloTarget {
    pub x: i32,
    pub y: i32,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub label: String,
    #[serde(default)]
    pub style: HaloStyle,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmRequest {
    pub action_label: String,
    pub detail: String,
    pub timeout_secs: u64,
    pub target: Option<HaloTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmDecision {
    Confirmed,
    Cancelled,
    Stopped,
    TimedOut,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultApp {
    pub name: String,
    pub id: String,
    #[serde(default = "default_true", rename = "fitSmall")]
    pub fit_small: bool,
}

fn default_true() -> bool {
    true
}

fn default_worker_timeout() -> u64 {
    240
}

/// Optional external CLI agent ("slow brain") for deep research, multi-file coding,
/// HTML/report generation, and shell workflows while KV-Dive handles low-latency voice
/// control and live desktop interaction. Configured via user settings or env vars.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkerConfig {
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default = "default_worker_timeout", rename = "timeoutSec")]
    pub timeout_sec: u64,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default, rename = "showTerminal")]
    pub show_terminal: bool,
    #[serde(default, rename = "proxyPort")]
    pub proxy_port: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EngineConfig {
    pub model: String,
    pub kvmem_url: String,
    #[serde(default)]
    pub api_mode: LlmApiMode,
    #[serde(default)]
    pub api_key: Option<String>,
    pub defaults: HashMap<String, DefaultApp>,
    pub allow_apps: bool,
    pub allow_system_input: bool,
    pub folder_actions: bool,
    pub overlay_actions: bool,
    pub shell_actions: bool,
    pub fast_enabled: bool,
    pub compact_enabled: bool,
    pub visual_enabled: bool,
    pub window_visual_refine: bool,
    pub verify_enabled: bool,
    pub kvcache_enabled: bool,
    pub screen_prewarm: bool,
    #[serde(default)]
    pub confirm_destructive: bool,
    pub visual_max_edge: u32,
    pub overlay_max_edge: u32,
    #[serde(default)]
    pub adaptive_think_budget: u32,
    #[serde(default)]
    pub worker: Option<WorkerConfig>,
    #[serde(default)]
    pub async_worker: bool,
}

impl EngineConfig {
    pub fn from_env_and_prefs(
        defaults: HashMap<String, DefaultApp>,
        allow_apps: bool,
        allow_system_input: bool,
    ) -> Self {
        let env_on = |k: &str| std::env::var(k).map(|v| v != "0").unwrap_or(true);
        let model = std::env::var("KVMEM_MODEL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("DIVE_MODEL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| "qwen4-35b-a3b".to_string());
        let kvmem_url = std::env::var("KVMEM_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("DIVE_KVMEM_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| "http://127.0.0.1:18200".to_string());
        let api_mode = LlmApiMode::from_env();
        let api_key = api_mode
            .api_key_env_vars()
            .iter()
            .find_map(|key| std::env::var(key).ok().filter(|s| !s.trim().is_empty()));
        let visual_max_edge = std::env::var("DIVE_VISUAL_MAX_EDGE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1280);
        let overlay_max_edge = std::env::var("DIVE_OVERLAY_MAX_EDGE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1024);
        let adaptive_think_budget = parse_adaptive_think_budget(
            std::env::var("DIVE_ADAPTIVE_THINK_BUDGET").ok().as_deref(),
        );
        let env_worker = std::env::var("KVDIVE_WORKER_CMD")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|cmd| {
                let args: Vec<String> = std::env::var("KVDIVE_WORKER_ARGS")
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                    .unwrap_or_default();
                let workdir = std::env::var("KVDIVE_WORKER_WORKDIR")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let timeout_sec = std::env::var("KVDIVE_WORKER_TIMEOUT_SEC")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(240);
                let proxy_port = std::env::var("KVDIVE_WORKER_PROXY_PORT")
                    .ok()
                    .and_then(|v| v.parse::<u16>().ok())
                    .filter(|&p| p > 0);
                WorkerConfig {
                    cmd,
                    args,
                    workdir,
                    timeout_sec,
                    env: HashMap::new(),
                    show_terminal: false,
                    proxy_port,
                }
            });
        Self {
            model,
            kvmem_url,
            api_mode,
            api_key,
            defaults,
            allow_apps,
            allow_system_input,
            folder_actions: allow_apps && allow_system_input && env_on("DIVE_FILES"),
            overlay_actions: allow_apps && allow_system_input && env_on("DIVE_OVERLAY"),
            shell_actions: allow_apps && allow_system_input && env_on("DIVE_SHELL"),
            fast_enabled: env_on("DIVE_FAST"),
            compact_enabled: env_on("DIVE_COMPACT"),
            visual_enabled: env_on("DIVE_VISUAL"),
            window_visual_refine: env_on("DIVE_WINDOW_REFINE")
                && env_on("DIVE_WINDOW_VISUAL_REFINE"),
            verify_enabled: env_on("DIVE_VERIFY"),
            kvcache_enabled: env_on("DIVE_KVCACHE"),
            screen_prewarm: env_on("DIVE_SCREEN_PREWARM"),
            confirm_destructive: env_on("DIVE_CONFIRM_GATE"),
            visual_max_edge,
            overlay_max_edge,
            adaptive_think_budget,
            worker: env_worker,
            async_worker: std::env::var("DIVE_ASYNC_WORKER")
                .map(|v| v == "1")
                .unwrap_or(false),
        }
    }

    pub fn with_worker(mut self, worker: Option<WorkerConfig>) -> Self {
        if std::env::var("DIVE_WORKER").as_deref() == Ok("0") {
            self.worker = None;
            return self;
        }
        if self.worker.is_none() {
            let mut w = worker.filter(|w| !w.cmd.trim().is_empty());
            if let Some(ref mut wc) = w {
                if wc.proxy_port.is_none() {
                    wc.proxy_port = std::env::var("KVDIVE_WORKER_PROXY_PORT")
                        .ok()
                        .and_then(|v| v.parse::<u16>().ok())
                        .filter(|&p| p > 0);
                }
            }
            self.worker = w;
        }
        self
    }

    pub fn with_async_worker(mut self, enabled: bool) -> Self {
        self.async_worker = enabled;
        self
    }

    pub fn with_worker_terminal(mut self, enabled: bool) -> Self {
        if let Some(ref mut w) = self.worker {
            w.show_terminal = enabled;
        }
        self
    }
}

/// Platform desktop operations abstracted cleanly so `kv-core` compiles and
/// runs full deterministic unit tests on macOS and Linux as well as Windows.
#[async_trait]
pub trait DesktopBackend: Send + Sync {
    async fn list_windows(
        &self,
        foreground_only: bool,
        with_frame: bool,
    ) -> Result<Vec<WindowInfo>>;
    async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool>;
    async fn send_keys(
        &self,
        target: &WindowInfo,
        chords: &[(String, Vec<String>)],
    ) -> Result<bool>;
    async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool>;
    async fn scroll_window(&self, target: &WindowInfo, delta_lines: i32) -> Result<bool>;
    async fn click_window_relative(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
    ) -> Result<bool>;
    async fn click_window_relative_button(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
        button: MouseButton,
    ) -> Result<bool> {
        if button == MouseButton::Left {
            self.click_window_relative(target, x_thousandths, y_thousandths)
                .await
        } else {
            Ok(false)
        }
    }
    async fn drag_window_relative(
        &self,
        _target: &WindowInfo,
        _from_x_thousandths: i32,
        _from_y_thousandths: i32,
        _to_x_thousandths: i32,
        _to_y_thousandths: i32,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Trace one or more continuous freehand mouse strokes (`[[x, y], ...]` in `0..1000`
    /// window-relative coordinates) with left button held throughout each stroke.
    async fn stroke_paths(
        &self,
        target: &WindowInfo,
        strokes: &[Vec<[i32; 2]>],
    ) -> Result<bool> {
        if strokes.is_empty() {
            return Ok(false);
        }
        let mut any_ok = false;
        for stroke in strokes {
            if stroke.len() < 2 {
                continue;
            }
            for win in stroke.windows(2) {
                let ok = self
                    .drag_window_relative(target, win[0][0], win[0][1], win[1][0], win[1][1])
                    .await?;
                any_ok |= ok;
            }
        }
        Ok(any_ok)
    }

    async fn read_uia(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot>;
    async fn invoke_uia(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool>;
    async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool>;
    async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool>;
    /// Inspect the UIA control located at screen coordinates `(x, y)` (e.g. after a `click_point`)
    /// and return a concise human-readable description including its live state (such as
    /// `[selected]` / `[on]`). Defaults to `None` on backends that do not implement hit-testing.
    async fn control_at_point(&self, _x: i32, _y: i32) -> Option<String> {
        None
    }

    async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String>;
    /// Optional fast path to capture a window directly as a downscaled 8-bit grayscale buffer
    /// `(width, height, luma_bytes)` without JPEG encoding/decoding. Backends that return
    /// `Ok(None)` fall back transparently to `capture_window` + JPEG decoding.
    async fn capture_window_gray(
        &self,
        _target: &WindowInfo,
        _max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        Ok(None)
    }
    /// Capture a normalized `[x1, y1, x2, y2]` (`0..1000`) sub-rectangle of `target` at native
    /// resolution (capped only by `max_edge`), for fine layout inspection and sibling alignment.
    /// Defaults to cropping `capture_window(target, 0)` when a backend does not override it.
    async fn capture_window_region(
        &self,
        target: &WindowInfo,
        region_norm: [i32; 4],
        max_edge: u32,
    ) -> Result<String> {
        let full = self.capture_window(target, max_edge).await?;
        let Some((_, b64)) = full.split_once(";base64,") else {
            return Ok(full);
        };
        let Ok(bytes) =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64.trim())
        else {
            return Ok(full);
        };
        let Ok(dyn_img) = image::load_from_memory(&bytes) else {
            return Ok(full);
        };
        let rgb = dyn_img.to_rgb8();
        let (w, h) = rgb.dimensions();
        if w < 16 || h < 16 {
            return Ok(full);
        }
        let x1 = ((region_norm[0].clamp(0, 998) as f64) * (w as f64) / 1000.0).floor() as u32;
        let y1 = ((region_norm[1].clamp(0, 998) as f64) * (h as f64) / 1000.0).floor() as u32;
        let x2 = ((region_norm[2].clamp(x1 as i32 + 1, 1000) as f64) * (w as f64) / 1000.0)
            .ceil()
            .min(w as f64) as u32;
        let y2 = ((region_norm[3].clamp(y1 as i32 + 1, 1000) as f64) * (h as f64) / 1000.0)
            .ceil()
            .min(h as f64) as u32;
        let cw = x2.saturating_sub(x1).max(1);
        let ch = y2.saturating_sub(y1).max(1);
        let cropped = image::imageops::crop_imm(&rgb, x1, y1, cw, ch).to_image();
        let mut out = std::io::Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
        if enc.encode_image(&cropped).is_ok() {
            Ok(format!(
                "data:image/jpeg;base64,{}",
                base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    out.into_inner()
                )
            ))
        } else {
            Ok(full)
        }
    }
    async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture>;
    async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture>;
    async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult>;

    async fn list_apps(&self) -> Result<Vec<AppEntry>>;
    async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>>;
    async fn apply_folder(&self, folder_path: &str, op: &FolderOp) -> Result<String>;

    /// Execute a guarded local shell command inside the user's desktop session.
    /// Default returns unsupported for mock backends that do not implement shell execution.
    async fn run_command(
        &self,
        _command: &str,
        _cwd: Option<&str>,
        _timeout_ms: u64,
    ) -> Result<ShellCommandResult> {
        anyhow::bail!("local shell execution is not supported on this backend")
    }

    fn emit_halo(&self, _halo: &HaloTarget) {}

    fn clear_halo(&self) {}

    /// Request explicit local confirmation before executing a high-risk/destructive GUI action.
    /// Interactive desktop backends show a non-focus-stealing Confirm / Cancel / Stop overlay;
    /// headless/mock backends default to `Confirmed` unless overridden.
    async fn request_confirmation(&self, _req: &ConfirmRequest) -> ConfirmDecision {
        ConfirmDecision::Confirmed
    }
}

// Narrow capability sub-traits carved out of `DesktopBackend` so focused subsystems
// (`reanchor`, `verify`, `overlay`, `fast`) can depend on a minimal surface without
// coupling to all 37 desktop operations or colliding with `use kv_core::types::*`.
pub mod capabilities {
    use super::*;

#[async_trait]
pub trait WindowControl: Send + Sync {
    async fn list_windows(&self, foreground_only: bool, with_frame: bool)
        -> Result<Vec<WindowInfo>>;
    async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool>;
    async fn list_apps(&self) -> Result<Vec<AppEntry>>;
    async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>>;
}

#[async_trait]
pub trait InputDriver: Send + Sync {
    async fn send_keys(
        &self,
        target: &WindowInfo,
        chords: &[(String, Vec<String>)],
    ) -> Result<bool>;
    async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool>;
    async fn scroll_window(&self, target: &WindowInfo, delta_lines: i32) -> Result<bool>;
    async fn click_window_relative(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
    ) -> Result<bool>;
    async fn click_window_relative_button(
        &self,
        target: &WindowInfo,
        x_thousandths: i32,
        y_thousandths: i32,
        button: MouseButton,
    ) -> Result<bool>;
    async fn drag_window_relative(
        &self,
        target: &WindowInfo,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
    ) -> Result<bool>;
    async fn stroke_paths(
        &self,
        target: &WindowInfo,
        strokes: &[Vec<[i32; 2]>],
    ) -> Result<bool>;
}

#[async_trait]
pub trait CaptureBackend: Send + Sync {
    async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String>;
    async fn capture_window_gray(
        &self,
        target: &WindowInfo,
        max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>>;
    async fn capture_window_region(
        &self,
        target: &WindowInfo,
        region_norm: [i32; 4],
        max_edge: u32,
    ) -> Result<String>;
    async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture>;
    async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture>;
}

#[async_trait]
pub trait A11yBackend: Send + Sync {
    async fn read_uia(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot>;
    async fn invoke_uia(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool>;
    async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool>;
    async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool>;
    async fn control_at_point(&self, _x: i32, _y: i32) -> Option<String> {
        None
    }
}

#[async_trait]
pub trait ConfirmGate: Send + Sync {
    async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision;
}

#[async_trait]
impl<T: DesktopBackend + ?Sized> WindowControl for T {
    async fn list_windows(
        &self,
        foreground_only: bool,
        with_frame: bool,
    ) -> Result<Vec<WindowInfo>> {
        DesktopBackend::list_windows(self, foreground_only, with_frame).await
    }
    async fn window_action(&self, target: &WindowInfo, action: WindowAction) -> Result<bool> {
        DesktopBackend::window_action(self, target, action).await
    }
    async fn list_apps(&self) -> Result<Vec<AppEntry>> {
        DesktopBackend::list_apps(self).await
    }
    async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>> {
        DesktopBackend::launch_app(self, query, alt).await
    }
}

#[async_trait]
impl<T: DesktopBackend + ?Sized> InputDriver for T {
    async fn send_keys(
        &self,
        target: &WindowInfo,
        chords: &[(String, Vec<String>)],
    ) -> Result<bool> {
        DesktopBackend::send_keys(self, target, chords).await
    }
    async fn paste_text(&self, target: &WindowInfo, text: &str) -> Result<bool> {
        DesktopBackend::paste_text(self, target, text).await
    }
    async fn scroll_window(&self, target: &WindowInfo, delta_lines: i32) -> Result<bool> {
        DesktopBackend::scroll_window(self, target, delta_lines).await
    }
    async fn click_window_relative(&self, target: &WindowInfo, x: i32, y: i32) -> Result<bool> {
        DesktopBackend::click_window_relative(self, target, x, y).await
    }
    async fn click_window_relative_button(
        &self,
        target: &WindowInfo,
        x: i32,
        y: i32,
        button: MouseButton,
    ) -> Result<bool> {
        DesktopBackend::click_window_relative_button(self, target, x, y, button).await
    }
    async fn drag_window_relative(
        &self,
        target: &WindowInfo,
        fx: i32,
        fy: i32,
        tx: i32,
        ty: i32,
    ) -> Result<bool> {
        DesktopBackend::drag_window_relative(self, target, fx, fy, tx, ty).await
    }
    async fn stroke_paths(
        &self,
        target: &WindowInfo,
        strokes: &[Vec<[i32; 2]>],
    ) -> Result<bool> {
        DesktopBackend::stroke_paths(self, target, strokes).await
    }
}

#[async_trait]
impl<T: DesktopBackend + ?Sized> CaptureBackend for T {
    async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String> {
        DesktopBackend::capture_window(self, target, max_edge).await
    }
    async fn capture_window_gray(
        &self,
        target: &WindowInfo,
        max_edge: u32,
    ) -> Result<Option<(u32, u32, Vec<u8>)>> {
        DesktopBackend::capture_window_gray(self, target, max_edge).await
    }
    async fn capture_window_region(
        &self,
        target: &WindowInfo,
        region_norm: [i32; 4],
        max_edge: u32,
    ) -> Result<String> {
        DesktopBackend::capture_window_region(self, target, region_norm, max_edge).await
    }
    async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture> {
        DesktopBackend::capture_screen(self, max_edge).await
    }
    async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture> {
        DesktopBackend::crop_screen(self, x, y, size).await
    }
}

#[async_trait]
impl<T: DesktopBackend + ?Sized> A11yBackend for T {
    async fn read_uia(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot> {
        DesktopBackend::read_uia(self, target, max_elements, max_depth, include_text).await
    }
    async fn invoke_uia(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool> {
        DesktopBackend::invoke_uia(self, target, key, select_only).await
    }
    async fn set_value_uia(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool> {
        DesktopBackend::set_value_uia(self, target, key, text).await
    }
    async fn click_uia(&self, target: &WindowInfo, key: &str) -> Result<bool> {
        DesktopBackend::click_uia(self, target, key).await
    }
    async fn control_at_point(&self, x: i32, y: i32) -> Option<String> {
        DesktopBackend::control_at_point(self, x, y).await
    }
}

#[async_trait]
impl<T: DesktopBackend + ?Sized> ConfirmGate for T {
    async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision {
        DesktopBackend::request_confirmation(self, req).await
    }
}
}

pub(crate) fn parse_adaptive_think_budget(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(256)
        .min(1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_think_budget_defaults_to_256_and_honors_explicit_zero() {
        assert_eq!(parse_adaptive_think_budget(None), 256);
        assert_eq!(parse_adaptive_think_budget(Some("")), 256);
        assert_eq!(parse_adaptive_think_budget(Some("invalid")), 256);
        assert_eq!(parse_adaptive_think_budget(Some("0")), 0);
        assert_eq!(parse_adaptive_think_budget(Some(" 0 ")), 0);
        assert_eq!(parse_adaptive_think_budget(Some("384")), 384);
        assert_eq!(parse_adaptive_think_budget(Some("4096")), 1024);
    }
}
