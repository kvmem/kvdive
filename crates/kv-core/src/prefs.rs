use crate::types::{
    clamp_thinking_budget, normalize_thinking_effort, DefaultApp, ThinkingMode, WorkerConfig,
};
use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// User-defined named model endpoint profile persisted locally in `settings.json`.
/// Strictly user-configured — never ships hardcoded personal hosts or machine settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SavedEndpointProfile {
    pub name: String,
    pub url: String,
    #[serde(
        default = "default_saved_api_mode",
        rename = "apiMode",
        alias = "api_mode"
    )]
    pub api_mode: String,
    pub model: String,
    #[serde(
        default,
        rename = "apiKey",
        alias = "api_key",
        skip_serializing_if = "Option::is_none"
    )]
    pub api_key: Option<String>,
}

fn default_saved_api_mode() -> String {
    "openai_compatible".into()
}

/// Normalize, validate, deduplicate, and bound saved endpoint profiles (max 12).
pub fn normalize_saved_endpoints(raw: Vec<SavedEndpointProfile>) -> Vec<SavedEndpointProfile> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in raw {
        let name: String = item.name.trim().chars().take(40).collect();
        let url: String = item
            .url
            .trim()
            .trim_end_matches('/')
            .chars()
            .take(256)
            .collect();
        let model: String = item.model.trim().chars().take(128).collect();
        if name.is_empty() || url.is_empty() || model.is_empty() {
            continue;
        }
        let low_url = url.to_ascii_lowercase();
        if !low_url.starts_with("http://") && !low_url.starts_with("https://") {
            continue;
        }
        let api_mode = kv_client::LlmApiMode::parse_strict(&item.api_mode)
            .map(|m| m.as_str().to_string())
            .unwrap_or_else(default_saved_api_mode);
        let api_key = item
            .api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        if seen.insert(name.to_ascii_lowercase()) {
            out.push(SavedEndpointProfile {
                name,
                url,
                api_mode,
                model,
                api_key,
            });
            if out.len() >= 12 {
                break;
            }
        }
    }
    out
}

/// Normalize user-authored local habits/preferences (max 10 concise lines, ≤120 chars each,
/// ≤800 chars total) injected into the agent prompt only when non-empty.
pub fn parse_user_habits_str(raw: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut total_chars = 0usize;
    for line in raw.lines() {
        let trimmed = line
            .trim()
            .trim_start_matches(['-', '*', '•', '·'])
            .trim();
        if trimmed.is_empty() {
            continue;
        }
        let clean: String = trimmed.chars().take(120).collect();
        let char_len = clean.chars().count();
        if total_chars + char_len > 800 {
            break;
        }
        if seen.insert(clean.to_ascii_lowercase()) {
            total_chars += char_len;
            out.push(clean);
            if out.len() >= 10 {
                break;
            }
        }
    }
    out
}

/// Normalize a comma/semicolon/newline-separated hotword list into clean, unique terms.
pub fn parse_hotwords_str(raw: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in raw.split([',', '，', ';', '；', '\n']) {
        let trimmed = item.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 64 {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
            if out.len() >= 64 {
                break;
            }
        }
    }
    out
}

/// Normalize a persisted ASR backend selector into one of the canonical values.
pub fn normalize_asr_backend(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some("auto"),
        "sensevoice" | "sense-voice" | "sherpa" | "onnx" => Some("sensevoice"),
        "qwen" | "qwen3" | "llama" | "llama-server" => Some("qwen3"),
        "openai-audio" | "openai_audio" | "openai" | "whisper" | "http-whisper" => {
            Some("openai-audio")
        }
        "omni-chat" | "omni_chat" | "omni" | "multimodal" => Some("omni-chat"),
        _ => None,
    }
}

/// Normalize a persisted ASR language preference (`auto` / `zh` / `en` / ISO code).
pub fn normalize_asr_lang(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.as_str() {
        "auto" | "zh" | "en" | "ja" | "ko" | "yue" => Some(trimmed),
        _ if trimmed.len() <= 8 && trimmed.chars().all(|c| c.is_ascii_alphabetic() || c == '-') => {
            Some(trimmed)
        }
        _ => None,
    }
}

/// Normalize a HUD corner-dock identifier into one of the 4 canonical values.
pub fn normalize_dock_corner(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "top-right" | "top_right" | "topright" | "tr" => Some("top-right"),
        "top-left" | "top_left" | "topleft" | "tl" => Some("top-left"),
        "bottom-right" | "bottom_right" | "bottomright" | "br" => Some("bottom-right"),
        "bottom-left" | "bottom_left" | "bottomleft" | "bl" => Some("bottom-left"),
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
pub struct Preferences {
    pub allow_apps: bool,
    pub allow_system_input: bool,
    pub defaults: HashMap<String, DefaultApp>,
    pub input_device: Option<String>,
    pub worker: Option<WorkerConfig>,
    pub confirm_destructive: Option<bool>,
    pub fast_route_mode: Option<String>,
    pub sound_enabled: Option<bool>,
    pub dock_corner: Option<String>,
    pub voice_mode: Option<String>,
    pub echo_suppress: Option<String>,
    pub voice_idle_sec: Option<u64>,
    pub asr_backend: Option<String>,
    pub asr_url: Option<String>,
    pub asr_model: Option<String>,
    pub asr_api_key: Option<String>,
    pub asr_lang: Option<String>,
    pub asr_hotwords: Vec<String>,
    pub kvmem_url: Option<String>,
    pub api_mode: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub thinking_mode: Option<String>,
    pub thinking_effort: Option<String>,
    pub thinking_budget: Option<u32>,
    pub fast_model: Option<String>,
    pub fast_url: Option<String>,
    pub fast_api_key: Option<String>,
    pub fast_api_mode: Option<String>,
    pub tiered_thinking: Option<bool>,
    pub saved_endpoints: Vec<SavedEndpointProfile>,
    pub user_habits: Vec<String>,
    pub onboarding_done: Option<bool>,
    pub prompt_hint: String,
    pub source_path: Option<PathBuf>,
    /// Populated when a settings file exists on disk but failed JSON deserialization.
    pub parse_error: Option<(PathBuf, String)>,
}

/// Partial update written atomically to `KV-Dive.settings.json` while preserving all
/// unrelated user keys (such as `allowDesktopApps`, `defaultApps`, and `worker`).
#[derive(Debug, Clone, Default)]
pub struct PreferencesPatch {
    pub input_device: Option<Option<String>>,
    pub confirm_destructive: Option<bool>,
    pub fast_route_mode: Option<String>,
    pub sound_enabled: Option<bool>,
    pub dock_corner: Option<String>,
    pub voice_mode: Option<String>,
    pub echo_suppress: Option<String>,
    pub voice_idle_sec: Option<u64>,
    pub asr_backend: Option<String>,
    pub asr_url: Option<Option<String>>,
    pub asr_model: Option<Option<String>>,
    pub asr_api_key: Option<Option<String>>,
    pub asr_lang: Option<String>,
    pub asr_hotwords: Option<Vec<String>>,
    pub kvmem_url: Option<String>,
    pub api_mode: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<Option<String>>,
    pub thinking_mode: Option<String>,
    pub thinking_effort: Option<Option<String>>,
    pub thinking_budget: Option<u32>,
    pub fast_model: Option<Option<String>>,
    pub fast_url: Option<Option<String>>,
    pub fast_api_key: Option<Option<String>>,
    pub fast_api_mode: Option<Option<String>>,
    pub tiered_thinking: Option<bool>,
    pub saved_endpoints: Option<Vec<SavedEndpointProfile>>,
    pub user_habits: Option<Vec<String>>,
    pub onboarding_done: Option<bool>,
    pub worker: Option<Option<WorkerConfig>>,
}

#[derive(Debug, Deserialize)]
struct RawSettings {
    #[serde(default, rename = "allowDesktopApps")]
    allow_desktop_apps: serde_json::Value,
    #[serde(default, rename = "allowSystemInput")]
    allow_system_input: serde_json::Value,
    #[serde(default, rename = "defaultApps")]
    default_apps: HashMap<String, DefaultApp>,
    #[serde(default, rename = "inputDevice")]
    input_device: Option<String>,
    #[serde(default)]
    worker: Option<WorkerConfig>,
    #[serde(default, rename = "confirmDestructive")]
    confirm_destructive: Option<bool>,
    #[serde(default, rename = "fastRouteMode", alias = "fast_route_mode")]
    fast_route_mode: Option<String>,
    #[serde(default, rename = "soundEnabled")]
    sound_enabled: Option<bool>,
    #[serde(default, rename = "dockCorner", alias = "dock_corner")]
    dock_corner: Option<String>,
    #[serde(default, rename = "voiceMode")]
    voice_mode: Option<String>,
    #[serde(default, rename = "echoSuppress")]
    echo_suppress: Option<String>,
    #[serde(default, rename = "voiceIdleSec")]
    voice_idle_sec: Option<u64>,
    #[serde(default, rename = "asrBackend", alias = "asr_backend")]
    asr_backend: Option<String>,
    #[serde(default, rename = "asrUrl", alias = "asr_url")]
    asr_url: Option<String>,
    #[serde(default, rename = "asrModel", alias = "asr_model")]
    asr_model: Option<String>,
    #[serde(default, rename = "asrApiKey", alias = "asr_api_key")]
    asr_api_key: Option<String>,
    #[serde(default, rename = "asrLang", alias = "asr_lang")]
    asr_lang: Option<String>,
    #[serde(default, rename = "asrHotwords", alias = "asr_hotwords")]
    asr_hotwords: Option<serde_json::Value>,
    #[serde(default, rename = "kvmemUrl")]
    kvmem_url: Option<String>,
    #[serde(default, rename = "apiMode")]
    api_mode: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, rename = "apiKey")]
    api_key: Option<String>,
    #[serde(default, rename = "thinkingMode", alias = "thinking_mode")]
    thinking_mode: Option<String>,
    #[serde(default, rename = "thinkingEffort", alias = "thinking_effort")]
    thinking_effort: Option<String>,
    #[serde(default, rename = "thinkingBudget", alias = "thinking_budget")]
    thinking_budget: Option<u32>,
    #[serde(default, rename = "fastModel", alias = "fast_model")]
    fast_model: Option<String>,
    #[serde(default, rename = "fastUrl", alias = "fast_url")]
    fast_url: Option<String>,
    #[serde(default, rename = "fastApiKey", alias = "fast_api_key")]
    fast_api_key: Option<String>,
    #[serde(default, rename = "fastApiMode", alias = "fast_api_mode")]
    fast_api_mode: Option<String>,
    #[serde(default, rename = "tieredThinking", alias = "tiered_thinking")]
    tiered_thinking: Option<bool>,
    #[serde(default, rename = "savedEndpoints", alias = "saved_endpoints")]
    saved_endpoints: Vec<SavedEndpointProfile>,
    #[serde(default, rename = "userHabits", alias = "user_habits")]
    user_habits: Option<serde_json::Value>,
    #[serde(default, rename = "onboardingDone", alias = "onboarding_done")]
    onboarding_done: Option<bool>,
}

fn default_settings_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        dirs.push(PathBuf::from(xdg).join("kv-dive"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".config").join("kv-dive"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd);
    }
    dirs
}

/// Canonical per-user settings file path created by `kv-dive init`.
pub fn default_user_settings_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os("KVDIVE_SETTINGS").filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local).join("KV-Dive.settings.json");
        }
        PathBuf::from("KV-Dive.settings.json")
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("kv-dive").join("settings.json");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("kv-dive")
                .join("settings.json");
        }
        PathBuf::from("KV-Dive.settings.json")
    }
}

/// Write a clean default settings JSON file, creating parent directories if needed.
pub fn write_default_settings(
    path: &Path,
    allow_apps: bool,
    allow_system_input: bool,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let payload = serde_json::json!({
        "allowDesktopApps": allow_apps,
        "allowSystemInput": allow_system_input,
        "inputDevice": "",
        "defaultApps": {},
        "worker": {
            "cmd": "",
            "args": ["{prompt}"],
            "workdir": "~/KV-Dive-Workspace",
            "timeoutSec": 240,
            "showTerminal": false,
            "env": {}
        }
    });
    let text = serde_json::to_string_pretty(&payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, format!("{}\n", text))
}

/// Resolve the canonical writable path for `KV-Dive.settings.json`.
pub fn default_settings_write_path(existing: Option<&Path>) -> PathBuf {
    if let Some(p) = existing {
        return p.to_path_buf();
    }
    if let Some(explicit) = std::env::var_os("KVDIVE_SETTINGS").filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    if let Some(dir) = default_settings_dirs().into_iter().next() {
        return dir.join("KV-Dive.settings.json");
    }
    PathBuf::from("KV-Dive.settings.json")
}

/// Atomically merge `patch` into `target_path`, preserving all existing JSON keys.
pub fn save_preferences_patch(target_path: &Path, patch: &PreferencesPatch) -> Result<()> {
    let mut obj = match std::fs::read_to_string(target_path) {
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        },
        Err(_) => serde_json::Map::new(),
    };

    if let Some(ref dev_opt) = patch.input_device {
        match dev_opt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(dev) => {
                obj.insert(
                    "inputDevice".into(),
                    serde_json::Value::String(dev.to_string()),
                );
            }
            None => {
                obj.remove("inputDevice");
            }
        }
    }
    if let Some(confirm) = patch.confirm_destructive {
        obj.insert("confirmDestructive".into(), serde_json::Value::Bool(confirm));
    }
    if let Some(ref fm) = patch.fast_route_mode {
        if let Some(parsed) = crate::types::FastRouteMode::parse_strict(fm) {
            obj.remove("fast_route_mode");
            obj.insert(
                "fastRouteMode".into(),
                serde_json::Value::String(parsed.as_str().into()),
            );
        }
    }
    if let Some(sound) = patch.sound_enabled {
        obj.insert("soundEnabled".into(), serde_json::Value::Bool(sound));
    }
    if let Some(ref corner) = patch.dock_corner {
        if let Some(norm) = normalize_dock_corner(corner) {
            obj.remove("dock_corner");
            obj.insert("dockCorner".into(), serde_json::Value::String(norm.into()));
        }
    }
    if let Some(ref mode) = patch.voice_mode {
        let norm = match mode.trim().to_ascii_lowercase().as_str() {
            "ptt" => "ptt",
            "continuous" => "continuous",
            _ => "session",
        };
        obj.insert("voiceMode".into(), serde_json::Value::String(norm.into()));
    }
    if let Some(ref echo) = patch.echo_suppress {
        let norm = match echo.trim().to_ascii_lowercase().as_str() {
            "gate" => "gate",
            "off" => "off",
            _ => "aec",
        };
        obj.insert(
            "echoSuppress".into(),
            serde_json::Value::String(norm.into()),
        );
    }
    if let Some(idle_sec) = patch.voice_idle_sec {
        obj.insert("voiceIdleSec".into(), serde_json::Value::Number(idle_sec.into()));
    }
    if let Some(ref backend) = patch.asr_backend {
        if let Some(norm) = normalize_asr_backend(backend) {
            obj.remove("asr_backend");
            obj.insert(
                "asrBackend".into(),
                serde_json::Value::String(norm.into()),
            );
        }
    }
    if let Some(ref url_opt) = patch.asr_url {
        obj.remove("asr_url");
        match url_opt
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/'))
            .filter(|s| !s.is_empty())
        {
            Some(u) => {
                obj.insert("asrUrl".into(), serde_json::Value::String(u.to_string()));
            }
            None => {
                obj.remove("asrUrl");
            }
        }
    }
    if let Some(ref model_opt) = patch.asr_model {
        obj.remove("asr_model");
        match model_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(m) => {
                obj.insert("asrModel".into(), serde_json::Value::String(m.to_string()));
            }
            None => {
                obj.remove("asrModel");
            }
        }
    }
    if let Some(ref key_opt) = patch.asr_api_key {
        obj.remove("asr_api_key");
        match key_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(k) => {
                obj.insert("asrApiKey".into(), serde_json::Value::String(k.to_string()));
            }
            None => {
                obj.remove("asrApiKey");
            }
        }
    }
    if let Some(ref lang) = patch.asr_lang {
        if let Some(norm) = normalize_asr_lang(lang) {
            obj.remove("asr_lang");
            obj.insert("asrLang".into(), serde_json::Value::String(norm));
        }
    }
    if let Some(ref hotwords) = patch.asr_hotwords {
        obj.remove("asr_hotwords");
        let clean = parse_hotwords_str(&hotwords.join(", "));
        if clean.is_empty() {
            obj.remove("asrHotwords");
        } else {
            obj.insert(
                "asrHotwords".into(),
                serde_json::Value::Array(
                    clean.into_iter().map(serde_json::Value::String).collect(),
                ),
            );
        }
    }
    if let Some(ref url) = patch.kvmem_url {
        let trimmed = url.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            obj.insert(
                "kvmemUrl".into(),
                serde_json::Value::String(trimmed.to_string()),
            );
        }
    }
    if let Some(ref mode) = patch.api_mode {
        if let Some(parsed) = kv_client::LlmApiMode::parse_strict(mode) {
            obj.insert(
                "apiMode".into(),
                serde_json::Value::String(parsed.as_str().into()),
            );
        }
    }
    if let Some(ref model) = patch.model {
        let trimmed = model.trim();
        if !trimmed.is_empty() {
            obj.insert(
                "model".into(),
                serde_json::Value::String(trimmed.to_string()),
            );
        }
    }
    if let Some(ref key_opt) = patch.api_key {
        match key_opt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(key) => {
                obj.insert("apiKey".into(), serde_json::Value::String(key.to_string()));
            }
            None => {
                obj.remove("apiKey");
            }
        }
    }
    if let Some(ref mode) = patch.thinking_mode {
        let norm = ThinkingMode::from_str_lossy(mode).as_str();
        obj.remove("thinking_mode");
        obj.insert(
            "thinkingMode".into(),
            serde_json::Value::String(norm.into()),
        );
    }
    if let Some(ref effort_opt) = patch.thinking_effort {
        obj.remove("thinking_effort");
        match normalize_thinking_effort(effort_opt.as_deref()) {
            Some(effort) => {
                obj.insert(
                    "thinkingEffort".into(),
                    serde_json::Value::String(effort),
                );
            }
            None => {
                obj.remove("thinkingEffort");
            }
        }
    }
    if let Some(budget) = patch.thinking_budget {
        obj.remove("thinking_budget");
        obj.insert(
            "thinkingBudget".into(),
            serde_json::Value::Number(clamp_thinking_budget(budget).into()),
        );
    }
    if let Some(ref fm_opt) = patch.fast_model {
        obj.remove("fast_model");
        match fm_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(m) => {
                obj.insert("fastModel".into(), serde_json::Value::String(m.to_string()));
            }
            None => {
                obj.remove("fastModel");
            }
        }
    }
    if let Some(ref fu_opt) = patch.fast_url {
        obj.remove("fast_url");
        match fu_opt
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/'))
            .filter(|s| !s.is_empty())
        {
            Some(u) => {
                obj.insert("fastUrl".into(), serde_json::Value::String(u.to_string()));
            }
            None => {
                obj.remove("fastUrl");
            }
        }
    }
    if let Some(ref fk_opt) = patch.fast_api_key {
        obj.remove("fast_api_key");
        match fk_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(k) => {
                obj.insert(
                    "fastApiKey".into(),
                    serde_json::Value::String(k.to_string()),
                );
            }
            None => {
                obj.remove("fastApiKey");
            }
        }
    }
    if let Some(ref mode_opt) = patch.fast_api_mode {
        obj.remove("fast_api_mode");
        match mode_opt
            .as_deref()
            .and_then(kv_client::LlmApiMode::parse_strict)
        {
            Some(parsed) => {
                obj.insert(
                    "fastApiMode".into(),
                    serde_json::Value::String(parsed.as_str().into()),
                );
            }
            None => {
                obj.remove("fastApiMode");
            }
        }
    }
    if let Some(tt) = patch.tiered_thinking {
        obj.remove("tiered_thinking");
        obj.insert("tieredThinking".into(), serde_json::Value::Bool(tt));
    }
    if let Some(ref profiles) = patch.saved_endpoints {
        obj.remove("saved_endpoints");
        let clean = normalize_saved_endpoints(profiles.clone());
        if clean.is_empty() {
            obj.remove("savedEndpoints");
        } else if let Ok(val) = serde_json::to_value(clean) {
            obj.insert("savedEndpoints".into(), val);
        }
    }
    if let Some(ref habits) = patch.user_habits {
        obj.remove("user_habits");
        let clean = parse_user_habits_str(&habits.join("\n"));
        if clean.is_empty() {
            obj.remove("userHabits");
        } else {
            obj.insert(
                "userHabits".into(),
                serde_json::Value::Array(
                    clean.into_iter().map(serde_json::Value::String).collect(),
                ),
            );
        }
    }
    if let Some(done) = patch.onboarding_done {
        obj.remove("onboarding_done");
        obj.insert("onboardingDone".into(), serde_json::Value::Bool(done));
    }
    if let Some(ref worker_opt) = patch.worker {
        match worker_opt {
            Some(worker) => {
                if let Ok(val) = serde_json::to_value(worker) {
                    obj.insert("worker".into(), val);
                }
            }
            None => {
                obj.remove("worker");
            }
        }
    }

    if let Some(parent) = target_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| anyhow!("create settings dir failed: {e}"))?;
        }
    }
    #[cfg(unix)]
    let has_secret = obj
        .get("apiKey")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
        || obj
            .get("fastApiKey")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
        || obj
            .get("asrApiKey")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
        || obj
            .get("savedEndpoints")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| {
                arr.iter().any(|entry| {
                    entry
                        .get("apiKey")
                        .and_then(|k| k.as_str())
                        .is_some_and(|s| !s.trim().is_empty())
                })
            });
    let pretty = serde_json::to_string_pretty(&serde_json::Value::Object(obj))?;
    let tmp_path = target_path.with_extension("json.tmp");
    std::fs::write(&tmp_path, pretty.as_bytes())
        .map_err(|e| anyhow!("write temp settings failed: {e}"))?;
    #[cfg(unix)]
    if has_secret {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    if std::fs::rename(&tmp_path, target_path).is_err() {
        // Windows `rename` can fail if destination exists and is momentarily read; fall back.
        std::fs::write(target_path, pretty.as_bytes())
            .map_err(|e| anyhow!("write settings failed: {e}"))?;
        let _ = std::fs::remove_file(&tmp_path);
    }
    #[cfg(unix)]
    if has_secret {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(target_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn load_preferences(base_dir: Option<&Path>) -> Preferences {
    let mut candidates = Vec::new();
    let explicit_override = if base_dir.is_none() {
        std::env::var_os("KVDIVE_SETTINGS").filter(|v| !v.is_empty())
    } else {
        None
    };
    if let Some(explicit) = explicit_override {
        // When `KVDIVE_SETTINGS` is explicitly configured, treat it as the sole settings
        // target rather than silently falling back to the default user profile if missing.
        candidates.push(PathBuf::from(explicit));
    } else {
        let dirs = match base_dir {
            Some(d) => vec![PathBuf::from(d)],
            None => default_settings_dirs(),
        };
        for dir in dirs {
            candidates.push(dir.join("KV-Dive.settings.json"));
            candidates.push(dir.join("settings.json"));
        }
    }
    let mut first_parse_error: Option<(PathBuf, String)> = None;
    for path in candidates {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            match serde_json::from_str::<RawSettings>(raw.trim_start_matches('\u{feff}')) {
                Ok(parsed) => {
                    // Strictly require boolean true (never string "true")
                    let allow_apps = parsed.allow_desktop_apps.as_bool().unwrap_or(false);
                    let allow_system_input = parsed.allow_system_input.as_bool().unwrap_or(false);
                    let input_device = parsed
                        .input_device
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let voice_mode = parsed
                        .voice_mode
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| s == "session" || s == "continuous" || s == "ptt");
                    let echo_suppress = parsed
                        .echo_suppress
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| s == "aec" || s == "gate" || s == "off");
                    let voice_idle_sec = parsed.voice_idle_sec;
                    let asr_backend = parsed
                        .asr_backend
                        .as_deref()
                        .and_then(normalize_asr_backend)
                        .map(str::to_string);
                    let asr_url = parsed
                        .asr_url
                        .map(|s| s.trim().trim_end_matches('/').to_string())
                        .filter(|s| !s.is_empty());
                    let asr_model = parsed
                        .asr_model
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let asr_api_key = parsed
                        .asr_api_key
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let asr_lang = parsed
                        .asr_lang
                        .as_deref()
                        .and_then(normalize_asr_lang);
                    let asr_hotwords = match parsed.asr_hotwords {
                        Some(serde_json::Value::Array(arr)) => {
                            let joined = arr
                                .into_iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect::<Vec<_>>()
                                .join(", ");
                            parse_hotwords_str(&joined)
                        }
                        Some(serde_json::Value::String(s)) => parse_hotwords_str(&s),
                        _ => Vec::new(),
                    };
                    let kvmem_url = parsed
                        .kvmem_url
                        .map(|s| s.trim().trim_end_matches('/').to_string())
                        .filter(|s| !s.is_empty());
                    let api_mode = parsed
                        .api_mode
                        .as_deref()
                        .and_then(kv_client::LlmApiMode::parse_strict)
                        .map(|m| m.as_str().to_string());
                    let model = parsed
                        .model
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let api_key = parsed
                        .api_key
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let thinking_mode = parsed
                        .thinking_mode
                        .as_deref()
                        .and_then(ThinkingMode::parse_strict)
                        .map(|m| m.as_str().to_string());
                    let thinking_effort =
                        normalize_thinking_effort(parsed.thinking_effort.as_deref());
                    let thinking_budget = parsed.thinking_budget.map(clamp_thinking_budget);
                    let fast_route_mode = parsed
                        .fast_route_mode
                        .as_deref()
                        .and_then(crate::types::FastRouteMode::parse_strict)
                        .map(|m| m.as_str().to_string());
                    let dock_corner = parsed
                        .dock_corner
                        .as_deref()
                        .and_then(normalize_dock_corner)
                        .map(str::to_string);
                    let fast_model = parsed
                        .fast_model
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let fast_url = parsed
                        .fast_url
                        .map(|s| s.trim().trim_end_matches('/').to_string())
                        .filter(|s| !s.is_empty());
                    let fast_api_key = parsed
                        .fast_api_key
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let fast_api_mode = parsed
                        .fast_api_mode
                        .as_deref()
                        .and_then(kv_client::LlmApiMode::parse_strict)
                        .map(|m| m.as_str().to_string());
                    let saved_endpoints = normalize_saved_endpoints(parsed.saved_endpoints);
                    let user_habits = match parsed.user_habits {
                        Some(serde_json::Value::Array(arr)) => {
                            let joined = arr
                                .into_iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect::<Vec<_>>()
                                .join("\n");
                            parse_user_habits_str(&joined)
                        }
                        Some(serde_json::Value::String(s)) => parse_user_habits_str(&s),
                        _ => Vec::new(),
                    };
                    let mut hints = Vec::new();
                    for (role, app) in &parsed.default_apps {
                        hints.push(format!(
                            "Default {} application: {} (id: {}).",
                            role, app.name, app.id
                        ));
                    }
                    let worker = parsed.worker.filter(|w| !w.cmd.trim().is_empty());
                    return Preferences {
                        allow_apps,
                        allow_system_input,
                        defaults: parsed.default_apps,
                        input_device,
                        worker,
                        confirm_destructive: parsed.confirm_destructive,
                        fast_route_mode,
                        sound_enabled: parsed.sound_enabled,
                        dock_corner,
                        voice_mode,
                        echo_suppress,
                        voice_idle_sec,
                        asr_backend,
                        asr_url,
                        asr_model,
                        asr_api_key,
                        asr_lang,
                        asr_hotwords,
                        kvmem_url,
                        api_mode,
                        model,
                        api_key,
                        thinking_mode,
                        thinking_effort,
                        thinking_budget,
                        fast_model,
                        fast_url,
                        fast_api_key,
                        fast_api_mode,
                        tiered_thinking: parsed.tiered_thinking,
                        saved_endpoints,
                        user_habits,
                        onboarding_done: parsed.onboarding_done,
                        prompt_hint: hints.join(" "),
                        source_path: Some(path),
                        parse_error: None,
                    };
                }
                Err(e) => {
                    tracing::warn!(
                        "failed to parse settings file {}: {}",
                        path.display(),
                        e
                    );
                    if first_parse_error.is_none() {
                        first_parse_error = Some((path, e.to_string()));
                    }
                }
            }
        }
    }
    Preferences {
        parse_error: first_parse_error,
        ..Preferences::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn prefers_kv_dive_settings_and_requires_strict_bools() {
        let dir = std::env::temp_dir().join(format!("kv-pref-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("settings.json"),
            r#"{"allowDesktopApps":true,"allowSystemInput":"true","defaultApps":{"browser":{"name":"Local Browser","id":"LocalApp"}}}"#,
        )
        .unwrap();
        let p = load_preferences(Some(&dir));
        assert!(p.allow_apps);
        assert!(!p.allow_system_input);
        assert_eq!(p.defaults["browser"].id, "LocalApp");

        fs::write(
            dir.join("KV-Dive.settings.json"),
            r#"{"allowDesktopApps":false,"allowSystemInput":true,"worker":{"cmd":"my-agent","args":["--json","{prompt}"],"workdir":"~/ws","timeoutSec":180}}"#,
        )
        .unwrap();
        let p2 = load_preferences(Some(&dir));
        assert!(!p2.allow_apps);
        assert!(p2.allow_system_input);
        let w = p2.worker.expect("expected worker config");
        assert_eq!(w.cmd, "my-agent");
        assert_eq!(w.args, vec!["--json", "{prompt}"]);
        assert_eq!(w.timeout_sec, 180);

        let init_path = dir.join("nested").join("settings.json");
        write_default_settings(&init_path, true, true).unwrap();
        assert!(init_path.is_file());
        let loaded = load_preferences(Some(init_path.parent().unwrap()));
        assert!(loaded.allow_apps);
        assert!(loaded.allow_system_input);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_preferences_patch_preserves_unknown_keys_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("kv-pref-save-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("KV-Dive.settings.json");
        fs::write(
            &path,
            r#"{"allowDesktopApps":true,"allowSystemInput":true,"customFlag":42,"worker":{"cmd":"my-agent","args":["--run"],"timeoutSec":90}}"#,
        )
        .unwrap();

        save_preferences_patch(
            &path,
            &PreferencesPatch {
                input_device: Some(Some("USB Mic".into())),
                confirm_destructive: Some(false),
                fast_route_mode: Some("direct".into()),
                sound_enabled: Some(true),
                dock_corner: Some("bottom-left".into()),
                voice_mode: Some("session".into()),
                echo_suppress: Some("gate".into()),
                voice_idle_sec: Some(240),
                kvmem_url: Some("https://api.example.com/".into()),
                api_mode: Some("anthropic_messages".into()),
                model: Some("demo-vl".into()),
                api_key: Some(Some("dpapi:abc".into())),
                thinking_mode: Some("on".into()),
                thinking_effort: Some(Some("HIGH".into())),
                thinking_budget: Some(4096),
                ..Default::default()
            },
        )
        .expect("save patch");

        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["customFlag"], 42);
        assert_eq!(raw["worker"]["cmd"], "my-agent");
        assert_eq!(raw["fastRouteMode"], "direct");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "settings with apiKey must be chmod 0600 on Unix");
        }

        let loaded = load_preferences(Some(&dir));
        assert!(loaded.allow_apps);
        assert!(loaded.allow_system_input);
        assert_eq!(loaded.input_device.as_deref(), Some("USB Mic"));
        assert_eq!(loaded.confirm_destructive, Some(false));
        assert_eq!(loaded.fast_route_mode.as_deref(), Some("direct"));
        assert_eq!(loaded.sound_enabled, Some(true));
        assert_eq!(loaded.dock_corner.as_deref(), Some("bottom-left"));
        assert_eq!(loaded.voice_mode.as_deref(), Some("session"));
        assert_eq!(loaded.echo_suppress.as_deref(), Some("gate"));
        assert_eq!(loaded.voice_idle_sec, Some(240));
        assert_eq!(loaded.kvmem_url.as_deref(), Some("https://api.example.com"));
        assert_eq!(loaded.api_mode.as_deref(), Some("anthropic_messages"));
        assert_eq!(loaded.model.as_deref(), Some("demo-vl"));
        assert_eq!(loaded.api_key.as_deref(), Some("dpapi:abc"));
        assert_eq!(loaded.thinking_mode.as_deref(), Some("on"));
        assert_eq!(loaded.thinking_effort.as_deref(), Some("high"));
        assert_eq!(loaded.thinking_budget, Some(4096));

        // Clearing input_device, api_key, and thinking_effort removes them cleanly;
        // explicit budget 0 roundtrips cleanly.
        save_preferences_patch(
            &path,
            &PreferencesPatch {
                input_device: Some(None),
                api_key: Some(None),
                thinking_mode: Some("server".into()),
                thinking_effort: Some(None),
                thinking_budget: Some(0),
                ..Default::default()
            },
        )
        .expect("clear patch");
        let loaded2 = load_preferences(Some(&dir));
        assert!(loaded2.input_device.is_none());
        assert!(loaded2.api_key.is_none());
        assert_eq!(loaded2.voice_mode.as_deref(), Some("session"));
        assert_eq!(loaded2.thinking_mode.as_deref(), Some("server"));
        assert!(loaded2.thinking_effort.is_none());
        assert_eq!(loaded2.thinking_budget, Some(0));

        // Over-range budget clamps cleanly to 32768
        save_preferences_patch(
            &path,
            &PreferencesPatch {
                thinking_budget: Some(99_999),
                ..Default::default()
            },
        )
        .expect("clamp patch");
        let loaded3 = load_preferences(Some(&dir));
        assert_eq!(loaded3.thinking_budget, Some(32_768));

        // Legacy snake_case fast_route_mode alias loads and is normalized on save
        fs::write(
            &path,
            r#"{"allowDesktopApps":true,"allowSystemInput":true,"fast_route_mode":"full"}"#,
        )
        .unwrap();
        let loaded_snake = load_preferences(Some(&dir));
        assert_eq!(loaded_snake.fast_route_mode.as_deref(), Some("full"));
        save_preferences_patch(
            &path,
            &PreferencesPatch {
                fast_route_mode: Some("slim".into()),
                ..Default::default()
            },
        )
        .expect("normalize fast_route_mode");
        let raw_norm: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw_norm["fastRouteMode"], "slim");
        assert!(raw_norm.get("fast_route_mode").is_none());

        // Tiered routing settings roundtrip and protect fastApiKey with 0600 permissions
        save_preferences_patch(
            &path,
            &PreferencesPatch {
                fast_model: Some(Some("compact-vlm-7b".into())),
                fast_url: Some(Some("http://127.0.0.1:18210/".into())),
                fast_api_key: Some(Some("fast-secret-token".into())),
                fast_api_mode: Some(Some("openai_compatible".into())),
                tiered_thinking: Some(true),
                ..Default::default()
            },
        )
        .expect("save tiered patch");
        let loaded_tiered = load_preferences(Some(&dir));
        assert_eq!(loaded_tiered.fast_model.as_deref(), Some("compact-vlm-7b"));
        assert_eq!(
            loaded_tiered.fast_url.as_deref(),
            Some("http://127.0.0.1:18210")
        );
        assert_eq!(
            loaded_tiered.fast_api_key.as_deref(),
            Some("fast-secret-token")
        );
        assert_eq!(
            loaded_tiered.fast_api_mode.as_deref(),
            Some("openai_compatible")
        );
        assert_eq!(loaded_tiered.tiered_thinking, Some(true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_settings_fails_closed_and_surfaces_parse_error() {
        let dir = std::env::temp_dir().join(format!("kv-pref-bad-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let bad_path = dir.join("KV-Dive.settings.json");
        fs::write(&bad_path, r#"{"allowDesktopApps": true, "bad": true,}"#).unwrap();

        let p = load_preferences(Some(&dir));
        assert!(!p.allow_apps);
        assert!(!p.allow_system_input);
        assert!(p.source_path.is_none());
        let (epath, emsg) = p.parse_error.expect("expected parse_error diagnostic");
        assert_eq!(epath, bad_path);
        assert!(!emsg.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saves_and_reloads_asr_backend_lang_and_hotwords() {
        let dir = std::env::temp_dir().join(format!("kv-pref-asr-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("KV-Dive.settings.json");

        save_preferences_patch(
            &path,
            &PreferencesPatch {
                asr_backend: Some("openai-audio".into()),
                asr_url: Some(Some("https://api.example.com/openai/".into())),
                asr_model: Some(Some("whisper-large-v3-turbo".into())),
                asr_api_key: Some(Some("asr-secret-token".into())),
                asr_lang: Some("zh".into()),
                asr_hotwords: Some(vec![
                    "KV-Dive".into(),
                    "Excalidraw".into(),
                    "kv-dive".into(),
                ]),
                ..Default::default()
            },
        )
        .expect("save asr patch");

        let loaded = load_preferences(Some(&dir));
        assert_eq!(loaded.asr_backend.as_deref(), Some("openai-audio"));
        assert_eq!(
            loaded.asr_url.as_deref(),
            Some("https://api.example.com/openai")
        );
        assert_eq!(
            loaded.asr_model.as_deref(),
            Some("whisper-large-v3-turbo")
        );
        assert_eq!(loaded.asr_api_key.as_deref(), Some("asr-secret-token"));
        assert_eq!(loaded.asr_lang.as_deref(), Some("zh"));
        assert_eq!(loaded.asr_hotwords, vec!["KV-Dive", "Excalidraw"]);

        // Clearing hotwords & api key removes them cleanly.
        save_preferences_patch(
            &path,
            &PreferencesPatch {
                asr_api_key: Some(None),
                asr_hotwords: Some(Vec::new()),
                ..Default::default()
            },
        )
        .expect("clear asr secret & hotwords");
        let cleared = load_preferences(Some(&dir));
        assert!(cleared.asr_api_key.is_none());
        assert!(cleared.asr_hotwords.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_and_patches_utf8_bom_settings_json_cleanly() {
        let dir = std::env::temp_dir().join(format!("kv-pref-bom-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("KV-Dive.settings.json");
        fs::write(
            &path,
            "\u{feff}{\"allowDesktopApps\":true,\"allowSystemInput\":true,\"asrLang\":\"zh\"}",
        )
        .unwrap();

        let loaded = load_preferences(Some(&dir));
        assert!(loaded.parse_error.is_none());
        assert!(loaded.allow_apps);
        assert!(loaded.allow_system_input);
        assert_eq!(loaded.asr_lang.as_deref(), Some("zh"));

        save_preferences_patch(
            &path,
            &PreferencesPatch {
                asr_hotwords: Some(vec!["KV-Dive".into()]),
                ..Default::default()
            },
        )
        .expect("patch BOM file");
        let after = load_preferences(Some(&dir));
        assert!(after.allow_apps, "existing keys must survive BOM patch");
        assert_eq!(after.asr_hotwords, vec!["KV-Dive"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saves_and_reloads_generic_endpoint_profiles_habits_and_onboarding() {
        let dir = std::env::temp_dir().join(format!("kv-pref-profiles-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("KV-Dive.settings.json");

        let profiles = vec![
            SavedEndpointProfile {
                name: "Local GPU".into(),
                url: "http://127.0.0.1:18200/".into(),
                api_mode: "openai_compatible".into(),
                model: "qwen4-35b-a3b".into(),
                api_key: None,
            },
            SavedEndpointProfile {
                name: "Cloud Backup".into(),
                url: "https://api.example.com/v1/".into(),
                api_mode: "openai_responses".into(),
                model: "demo-vlm".into(),
                api_key: Some("profile-secret-key".into()),
            },
            // Invalid scheme and duplicate name should be filtered out cleanly
            SavedEndpointProfile {
                name: "local gpu".into(),
                url: "http://127.0.0.1:9999".into(),
                api_mode: "openai_compatible".into(),
                model: "dup".into(),
                api_key: None,
            },
            SavedEndpointProfile {
                name: "Invalid".into(),
                url: "ftp://example.com".into(),
                api_mode: "openai_compatible".into(),
                model: "bad".into(),
                api_key: None,
            },
        ];

        save_preferences_patch(
            &path,
            &PreferencesPatch {
                saved_endpoints: Some(profiles),
                user_habits: Some(vec![
                    "- Prefer concise Chinese replies".into(),
                    "• Save generated reports to ~/Documents".into(),
                    "prefer concise chinese replies".into(),
                ]),
                onboarding_done: Some(true),
                ..Default::default()
            },
        )
        .expect("save profiles & habits");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o600,
                "settings with a saved endpoint apiKey must be chmod 0600 on Unix"
            );
        }

        let loaded = load_preferences(Some(&dir));
        assert_eq!(loaded.saved_endpoints.len(), 2);
        assert_eq!(loaded.saved_endpoints[0].name, "Local GPU");
        assert_eq!(loaded.saved_endpoints[0].url, "http://127.0.0.1:18200");
        assert!(loaded.saved_endpoints[0].api_key.is_none());
        assert_eq!(loaded.saved_endpoints[1].name, "Cloud Backup");
        assert_eq!(loaded.saved_endpoints[1].url, "https://api.example.com/v1");
        assert_eq!(loaded.saved_endpoints[1].api_mode, "openai_responses");
        assert_eq!(
            loaded.saved_endpoints[1].api_key.as_deref(),
            Some("profile-secret-key")
        );
        assert_eq!(
            loaded.user_habits,
            vec![
                "Prefer concise Chinese replies",
                "Save generated reports to ~/Documents"
            ]
        );
        assert_eq!(loaded.onboarding_done, Some(true));

        // Clearing profiles and habits removes keys cleanly
        save_preferences_patch(
            &path,
            &PreferencesPatch {
                saved_endpoints: Some(Vec::new()),
                user_habits: Some(Vec::new()),
                onboarding_done: Some(false),
                ..Default::default()
            },
        )
        .expect("clear profiles & habits");
        let cleared = load_preferences(Some(&dir));
        assert!(cleared.saved_endpoints.is_empty());
        assert!(cleared.user_habits.is_empty());
        assert_eq!(cleared.onboarding_done, Some(false));
        let _ = fs::remove_dir_all(&dir);
    }
}
