use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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
        t == "KV-Dive HUD"
            || t == "KV-Dive Halo"
            || t.starts_with("KV-Dive")
            || t.contains("KV-Dive.cmd")
            || t.contains("kv-dive.exe")
            || t.contains("kv-dive")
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderOp {
    pub op: String, // mkdir | rename | copy
    pub name: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub dest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudEvent {
    pub state: String,
    pub label: String,
    pub detail: String,
    pub sound: bool,
    pub tts: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HaloTarget {
    pub x: i32,
    pub y: i32,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub label: String,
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

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EngineConfig {
    pub model: String,
    pub kvmem_url: String,
    pub defaults: HashMap<String, DefaultApp>,
    pub allow_apps: bool,
    pub allow_system_input: bool,
    pub folder_actions: bool,
    pub overlay_actions: bool,
    pub fast_enabled: bool,
    pub compact_enabled: bool,
    pub visual_enabled: bool,
    pub verify_enabled: bool,
    pub kvcache_enabled: bool,
    pub screen_prewarm: bool,
    pub visual_max_edge: u32,
    pub overlay_max_edge: u32,
}

impl EngineConfig {
    pub fn from_env_and_prefs(
        defaults: HashMap<String, DefaultApp>,
        allow_apps: bool,
        allow_system_input: bool,
    ) -> Self {
        let env_on = |k: &str| std::env::var(k).map(|v| v != "0").unwrap_or(true);
        let model = std::env::var("DIVE_MODEL").unwrap_or_else(|_| "qwen4-35b-a3b".to_string());
        let kvmem_url = std::env::var("DIVE_KVMEM_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:18200".to_string());
        let visual_max_edge = std::env::var("DIVE_VISUAL_MAX_EDGE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1280);
        let overlay_max_edge = std::env::var("DIVE_OVERLAY_MAX_EDGE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1280);
        Self {
            model,
            kvmem_url,
            defaults,
            allow_apps,
            allow_system_input,
            folder_actions: allow_apps && allow_system_input && env_on("DIVE_FILES"),
            overlay_actions: allow_apps && allow_system_input && env_on("DIVE_OVERLAY"),
            fast_enabled: env_on("DIVE_FAST"),
            compact_enabled: env_on("DIVE_COMPACT"),
            visual_enabled: env_on("DIVE_VISUAL"),
            verify_enabled: env_on("DIVE_VERIFY"),
            kvcache_enabled: env_on("DIVE_KVCACHE"),
            screen_prewarm: env_on("DIVE_SCREEN_PREWARM"),
            visual_max_edge,
            overlay_max_edge,
        }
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

    async fn capture_window(&self, target: &WindowInfo, max_edge: u32) -> Result<String>;
    async fn capture_screen(&self, max_edge: u32) -> Result<ScreenCapture>;
    async fn crop_screen(&self, x: i32, y: i32, size: u32) -> Result<CropCapture>;
    async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult>;

    async fn list_apps(&self) -> Result<Vec<AppEntry>>;
    async fn launch_app(&self, query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>>;
    async fn apply_folder(&self, folder_path: &str, op: &FolderOp) -> Result<String>;

    fn emit_halo(&self, _halo: &HaloTarget) {}
}
