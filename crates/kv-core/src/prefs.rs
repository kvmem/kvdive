use crate::types::{DefaultApp, WorkerConfig};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct Preferences {
    pub allow_apps: bool,
    pub allow_system_input: bool,
    pub defaults: HashMap<String, DefaultApp>,
    pub input_device: Option<String>,
    pub worker: Option<WorkerConfig>,
    pub prompt_hint: String,
    pub source_path: Option<PathBuf>,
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

pub fn load_preferences(base_dir: Option<&Path>) -> Preferences {
    let mut candidates = Vec::new();
    if let Some(explicit) = std::env::var_os("KVDIVE_SETTINGS").filter(|v| !v.is_empty()) {
        if base_dir.is_none() {
            candidates.push(PathBuf::from(explicit));
        }
    }
    let dirs = match base_dir {
        Some(d) => vec![PathBuf::from(d)],
        None => default_settings_dirs(),
    };
    for dir in dirs {
        candidates.push(dir.join("KV-Dive.settings.json"));
        candidates.push(dir.join("settings.json"));
    }
    for path in candidates {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<RawSettings>(&raw) {
                // Strictly require boolean true (never string "true")
                let allow_apps = parsed.allow_desktop_apps.as_bool().unwrap_or(false);
                let allow_system_input = parsed.allow_system_input.as_bool().unwrap_or(false);
                let input_device = parsed
                    .input_device
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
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
                    prompt_hint: hints.join(" "),
                    source_path: Some(path),
                };
            }
        }
    }
    Preferences::default()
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
        let _ = fs::remove_dir_all(&dir);
    }
}
