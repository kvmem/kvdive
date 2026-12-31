//! Native macOS `.app` bundle discovery (`/Applications`, `/System/Applications`,
//! `~/Applications`) and launching via `/usr/bin/open`.

use crate::mac::windows::list_windows_sync;
use anyhow::Result;
use kv_core::types::{AppEntry, WindowInfo};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct MacAppRecord {
    pub id: String,
    pub display_name: String,
    pub bundle_path: PathBuf,
    pub aliases: Vec<String>,
}

type AppCache = Mutex<Option<(Instant, Vec<MacAppRecord>)>>;
static MAC_APP_CACHE: OnceLock<AppCache> = OnceLock::new();

/// Extract a `<string>...</string>` value for `<key>key_name</key>` from an XML `Info.plist`.
pub fn extract_xml_plist_string(xml: &str, key_name: &str) -> Option<String> {
    let needle = format!("<key>{}</key>", key_name);
    let idx = xml.find(&needle)?;
    let rest = &xml[idx + needle.len()..];
    let start_tag = rest.find("<string>")?;
    let after_start = &rest[start_tag + "<string>".len()..];
    let end_tag = after_start.find("</string>")?;
    let val = after_start[..end_tag].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn read_bundle_record(bundle_path: &Path) -> Option<MacAppRecord> {
    let stem = bundle_path.file_stem()?.to_str()?.trim().to_string();
    if stem.is_empty() {
        return None;
    }
    let plist_path = bundle_path.join("Contents").join("Info.plist");
    let mut bundle_id = String::new();
    let mut display_name = stem.clone();
    let mut aliases = vec![stem.clone()];

    if let Ok(bytes) = fs::read(&plist_path) {
        if let Ok(xml) = std::str::from_utf8(&bytes) {
            if let Some(id) = extract_xml_plist_string(xml, "CFBundleIdentifier") {
                bundle_id = id;
            }
            if let Some(dn) = extract_xml_plist_string(xml, "CFBundleDisplayName") {
                if !dn.eq_ignore_ascii_case(&display_name) {
                    aliases.push(dn.clone());
                }
                display_name = dn;
            }
            if let Some(bn) = extract_xml_plist_string(xml, "CFBundleName") {
                if !aliases.iter().any(|a| a.eq_ignore_ascii_case(&bn)) {
                    aliases.push(bn);
                }
            }
        }
    }

    let id = if bundle_id.is_empty() {
        stem.to_ascii_lowercase().replace(' ', "-")
    } else {
        bundle_id
    };
    Some(MacAppRecord {
        id,
        display_name,
        bundle_path: bundle_path.to_path_buf(),
        aliases,
    })
}

fn scan_dir_for_apps(dir: &Path, depth: usize, out: &mut Vec<MacAppRecord>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for ent in entries.flatten() {
        let path = ent.path();
        if path.extension().and_then(|e| e.to_str()) == Some("app") && path.is_dir() {
            if let Some(rec) = read_bundle_record(&path) {
                out.push(rec);
            }
        } else if depth > 0 && path.is_dir() {
            scan_dir_for_apps(&path, depth - 1, out);
        }
    }
}

pub fn app_search_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
        PathBuf::from("/System/Applications/Utilities"),
    ];
    if let Ok(home) = std::env::var("HOME") {
        dirs.insert(0, PathBuf::from(home).join("Applications"));
    }
    dirs
}

pub fn scan_mac_apps() -> Vec<MacAppRecord> {
    let mut raw = Vec::new();
    for dir in app_search_dirs() {
        if dir.is_dir() {
            scan_dir_for_apps(&dir, 1, &mut raw);
        }
    }
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for rec in raw {
        let key = rec.display_name.to_ascii_lowercase();
        if seen.insert(key) {
            deduped.push(rec);
        }
    }
    deduped.sort_by(|a, b| {
        a.display_name
            .to_ascii_lowercase()
            .cmp(&b.display_name.to_ascii_lowercase())
    });
    deduped
}

pub fn cached_mac_apps() -> Vec<MacAppRecord> {
    let cell = MAC_APP_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cell.lock() {
        if let Some((ts, recs)) = guard.as_ref() {
            if ts.elapsed() < Duration::from_secs(60) {
                return recs.clone();
            }
        }
    }
    let fresh = scan_mac_apps();
    if let Ok(mut guard) = cell.lock() {
        *guard = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

fn split_ascii_tokens(s: &str) -> Vec<&str> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect()
}

pub fn score_mac_app(rec: &MacAppRecord, query: &str) -> i32 {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return 0;
    }
    let mut best = 0i32;
    let id_l = rec.id.to_ascii_lowercase();
    if id_l == q {
        best = best.max(120);
    }
    for alias in std::iter::once(&rec.display_name).chain(rec.aliases.iter()) {
        let a = alias.to_ascii_lowercase();
        if a == q {
            best = best.max(115);
            continue;
        }
        if q.is_ascii() {
            let h_tokens = split_ascii_tokens(&a);
            let q_tokens = split_ascii_tokens(&q);
            if q_tokens.len() == 1 {
                let qt = q_tokens[0];
                if h_tokens.contains(&qt) {
                    best = best.max(95);
                } else if qt.len() >= 4 && h_tokens.iter().any(|ht| ht.starts_with(qt)) {
                    best = best.max(80);
                }
            } else if !q_tokens.is_empty()
                && q_tokens.iter().all(|qt| {
                    h_tokens
                        .iter()
                        .any(|ht| *ht == *qt || (qt.len() >= 4 && ht.starts_with(qt)))
                })
            {
                best = best.max(90);
            }
        } else if a.starts_with(&q) || a.contains(&q) {
            best = best.max(85);
        }
    }
    best
}

pub fn list_apps_sync() -> Vec<AppEntry> {
    let running_owners: HashSet<String> = list_windows_sync(false, false)
        .unwrap_or_default()
        .into_iter()
        .map(|w| w.name.to_ascii_lowercase())
        .collect();

    cached_mac_apps()
        .into_iter()
        .map(|rec| {
            let is_running = running_owners.contains(&rec.display_name.to_ascii_lowercase())
                || rec
                    .aliases
                    .iter()
                    .any(|a| running_owners.contains(&a.to_ascii_lowercase()));
            AppEntry {
                id: rec.id,
                display_name: rec.display_name,
                exe: Some(rec.bundle_path.to_string_lossy().into_owned()),
                is_running,
            }
        })
        .collect()
}

pub fn launch_app_sync(query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(None);
    }

    let before_ids: HashMap<String, u32> = list_windows_sync(false, false)
        .unwrap_or_default()
        .into_iter()
        .map(|w| (w.id, w.pid))
        .collect();

    let is_url = q.starts_with("http://") || q.starts_with("https://");
    let matched_bundle = if is_url {
        None
    } else {
        let apps = cached_mac_apps();
        let mut best: Option<(i32, MacAppRecord)> = None;
        for cand_q in std::iter::once(q).chain(alt) {
            for rec in &apps {
                let s = score_mac_app(rec, cand_q);
                if s >= 70 && best.as_ref().is_none_or(|(bs, _)| s > *bs) {
                    best = Some((s, rec.clone()));
                }
            }
        }
        best.map(|(_, r)| r)
    };

    let launched = if is_url {
        Command::new("/usr/bin/open")
            .arg(q)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else if let Some(ref rec) = matched_bundle {
        Command::new("/usr/bin/open")
            .arg("-a")
            .arg(&rec.bundle_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else {
        Command::new("/usr/bin/open")
            .args(["-a", q])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };

    if !launched {
        return Ok(None);
    }

    let match_name = matched_bundle
        .as_ref()
        .map(|r| r.display_name.to_ascii_lowercase())
        .unwrap_or_else(|| q.to_ascii_lowercase());

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(120));
        if let Ok(wins) = list_windows_sync(false, false) {
            if let Some(new_w) = wins.iter().find(|w| !before_ids.contains_key(&w.id)) {
                return Ok(Some(new_w.clone()));
            }
            if let Some(named_w) = wins
                .iter()
                .find(|w| w.name.to_ascii_lowercase().contains(&match_name))
            {
                return Ok(Some(named_w.clone()));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_xml_plist_keys_and_scores_apps() {
        let sample = r#"
            <?xml version="1.0" encoding="UTF-8"?>
            <plist version="1.0"><dict>
                <key>CFBundleIdentifier</key>
                <string>com.apple.TextEdit</string>
                <key>CFBundleDisplayName</key>
                <string>TextEdit</string>
            </dict></plist>
        "#;
        assert_eq!(
            extract_xml_plist_string(sample, "CFBundleIdentifier").as_deref(),
            Some("com.apple.TextEdit")
        );
        assert_eq!(
            extract_xml_plist_string(sample, "CFBundleDisplayName").as_deref(),
            Some("TextEdit")
        );
        assert!(extract_xml_plist_string(sample, "MissingKey").is_none());

        let rec = MacAppRecord {
            id: "com.apple.TextEdit".into(),
            display_name: "TextEdit".into(),
            bundle_path: PathBuf::from("/System/Applications/TextEdit.app"),
            aliases: vec!["TextEdit".into()],
        };
        assert!(score_mac_app(&rec, "TextEdit") >= 110);
        assert!(score_mac_app(&rec, "text") >= 80);
        assert_eq!(score_mac_app(&rec, "cal"), 0);
    }

    #[test]
    fn scans_installed_macos_app_bundles() {
        let apps = scan_mac_apps();
        assert!(!apps.is_empty(), "macOS should discover system .app bundles");
    }
}
