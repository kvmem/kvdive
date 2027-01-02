//! Bounded local desktop visual memory (`recall_screen`).
//!
//! Automatically archives snapshots already captured during desktop sessions into a
//! size- and count-bounded ring buffer (backed by a temporary per-process directory that
//! cleans itself up on drop), skipping password/credential/private windows and duplicate
//! unchanged frames. Enables the agent to answer questions like "what error was shown in
//! the browser window 3 minutes ago?" or cross-reference numbers from an earlier window
//! even after switching tabs or after KV context compaction rolled older turns out.

use crate::types::WindowInfo;
use base64::Engine as _;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_MAX_FRAMES: usize = 160;
const DEFAULT_MAX_BYTES: usize = 48 * 1024 * 1024; // 48 MiB hard cap
const DEFAULT_MIN_INTERVAL_MS: u64 = 1_500;
const DEFAULT_MIN_VISUAL_DIFF: f32 = 1.2;
const MAX_TIMELINE_ROWS: usize = 30;
const STALE_DIR_MAX_AGE_SECS: u64 = 24 * 3600;

static STORE_INSTANCE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Configuration for [`ScreenMemoryStore`].
#[derive(Debug, Clone)]
pub struct ScreenMemoryConfig {
    pub enabled: bool,
    pub max_frames: usize,
    pub max_bytes: usize,
    pub min_interval_ms: u64,
    pub min_visual_diff: f32,
    pub storage_dir: Option<PathBuf>,
}

impl Default for ScreenMemoryConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl ScreenMemoryConfig {
    pub fn from_env() -> Self {
        let enabled = !std::env::var("DIVE_SCREEN_MEMORY")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"));
        let max_frames = std::env::var("DIVE_SCREEN_MEMORY_MAX_FRAMES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|n| n.clamp(16, 600))
            .unwrap_or(DEFAULT_MAX_FRAMES);
        let max_bytes = std::env::var("DIVE_SCREEN_MEMORY_MAX_MB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|mb| mb.clamp(4, 256) * 1024 * 1024)
            .unwrap_or(DEFAULT_MAX_BYTES);
        let storage_dir = std::env::var("DIVE_SCREEN_MEMORY_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self {
            enabled,
            max_frames,
            max_bytes,
            min_interval_ms: DEFAULT_MIN_INTERVAL_MS,
            min_visual_diff: DEFAULT_MIN_VISUAL_DIFF,
            storage_dir,
        }
    }
}

/// Returns `true` when a window title or executable indicates credentials, secrets,
/// private browsing, or KV-Dive's own HUD, and therefore must never be archived.
pub fn is_sensitive_window(win: &WindowInfo) -> bool {
    if win.is_self_window() {
        return true;
    }
    let title_low = win.title.to_ascii_lowercase();
    let exe_low = win.exe.to_ascii_lowercase();
    let combined = format!("{} {}", title_low, exe_low);
    const SENSITIVE_ASCII: &[&str] = &[
        "password",
        "passcode",
        "keychain",
        "keepass",
        "bitwarden",
        "1password",
        "lastpass",
        "credential",
        "incognito",
        "inprivate",
        "private browsing",
        "secret",
        "otp",
        "authenticator",
        "wallet",
    ];
    if SENSITIVE_ASCII.iter().any(|k| combined.contains(k)) {
        return true;
    }
    const SENSITIVE_CJK: &[&str] = &[
        "密码",
        "口令",
        "凭据",
        "密钥",
        "无痕",
        "隐私浏览",
        "支付密码",
        "验证码",
    ];
    SENSITIVE_CJK.iter().any(|k| win.title.contains(k))
}

#[derive(Debug, Clone)]
enum FrameBacking {
    Disk(PathBuf),
    Inline(Vec<u8>),
}

#[derive(Debug, Clone)]
struct StoredFrame {
    seq: u64,
    captured_at: Instant,
    epoch_ms: u64,
    window_id: String,
    window_title: String,
    app_exe: String,
    doc_path: Option<String>,
    action_note: String,
    byte_len: usize,
    mime_prefix: String,
    backing: FrameBacking,
}

/// Lightweight metadata entry returned in the `recall_screen` timeline index.
#[derive(Debug, Clone)]
pub struct ScreenMemorySummary {
    pub seq: u64,
    pub age_s: f64,
    pub epoch_ms: u64,
    pub window_id: String,
    pub window_title: String,
    pub app_exe: String,
    pub doc_path: Option<String>,
    pub action_note: String,
}

/// Result returned by [`ScreenMemoryStore::recall`].
#[derive(Debug, Clone)]
pub struct ScreenRecallResult {
    pub total_stored: usize,
    pub matched_count: usize,
    pub timeline: Vec<ScreenMemorySummary>,
    pub selected: Option<ScreenMemorySummary>,
    pub image_data_url: Option<String>,
}

struct StoreInner {
    frames: VecDeque<StoredFrame>,
    total_bytes: usize,
    next_seq: u64,
    last_record_win_id: Option<String>,
    last_record_at: Option<Instant>,
}

/// Thread-safe bounded ring buffer of historical desktop screenshots.
pub struct ScreenMemoryStore {
    cfg: ScreenMemoryConfig,
    session_dir: Option<PathBuf>,
    inner: Mutex<StoreInner>,
}

impl ScreenMemoryStore {
    pub fn new(cfg: ScreenMemoryConfig) -> Self {
        let session_dir = if cfg.enabled {
            let root = cfg
                .storage_dir
                .clone()
                .unwrap_or_else(|| std::env::temp_dir().join("kv-dive-screen-memory"));
            prune_stale_session_dirs(&root);
            let id = STORE_INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = root.join(format!("s-{}-{}", std::process::id(), id));
            if std::fs::create_dir_all(&dir).is_ok() {
                Some(dir)
            } else {
                None
            }
        } else {
            None
        };
        Self {
            cfg,
            session_dir,
            inner: Mutex::new(StoreInner {
                frames: VecDeque::with_capacity(64),
                total_bytes: 0,
                next_seq: 0,
                last_record_win_id: None,
                last_record_at: None,
            }),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.cfg.enabled
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|g| g.frames.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Record an already-captured screenshot data URL into the bounded visual history.
    /// Returns `true` when stored, `false` when skipped (disabled, sensitive, or duplicate).
    pub fn record_data_url(
        &self,
        win: &WindowInfo,
        data_url: &str,
        action_note: &str,
        visual_diff_mad: Option<f32>,
    ) -> bool {
        if !self.cfg.enabled || data_url.is_empty() || is_sensitive_window(win) {
            return false;
        }
        let Some((mime_prefix, raw_bytes)) = decode_image_data_url(data_url) else {
            return false;
        };
        if raw_bytes.is_empty() || raw_bytes.len() > self.cfg.max_bytes / 2 {
            return false;
        }

        let now = Instant::now();
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };

        // Deduplicate near-identical back-to-back captures of the same window.
        let same_win = g
            .last_record_win_id
            .as_deref()
            .is_some_and(|prev| prev == win.id);
        let too_soon = g
            .last_record_at
            .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(self.cfg.min_interval_ms));
        let unchanged = visual_diff_mad.is_some_and(|mad| mad < self.cfg.min_visual_diff);
        if same_win && too_soon && (unchanged || visual_diff_mad.is_none()) {
            return false;
        }

        g.next_seq = g.next_seq.saturating_add(1);
        let seq = g.next_seq;
        let byte_len = raw_bytes.len();
        let backing = if let Some(ref dir) = self.session_dir {
            let ext = if mime_prefix.contains("png") { "png" } else { "jpg" };
            let path = dir.join(format!("f_{:06}.{}", seq, ext));
            if std::fs::write(&path, &raw_bytes).is_ok() {
                FrameBacking::Disk(path)
            } else {
                FrameBacking::Inline(raw_bytes)
            }
        } else {
            FrameBacking::Inline(raw_bytes)
        };

        let epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let doc_path = win
            .doc_path
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| win.folder.clone().filter(|s| !s.trim().is_empty()));

        g.frames.push_back(StoredFrame {
            seq,
            captured_at: now,
            epoch_ms,
            window_id: win.id.clone(),
            window_title: win.title.chars().take(180).collect(),
            app_exe: win.exe.chars().take(80).collect(),
            doc_path: doc_path.map(|s| s.chars().take(200).collect()),
            action_note: action_note.chars().take(140).collect(),
            byte_len,
            mime_prefix,
            backing,
        });
        g.total_bytes = g.total_bytes.saturating_add(byte_len);
        g.last_record_win_id = Some(win.id.clone());
        g.last_record_at = Some(now);

        // Enforce frame-count and byte caps by evicting oldest frames first.
        while g.frames.len() > self.cfg.max_frames || g.total_bytes > self.cfg.max_bytes {
            let Some(old) = g.frames.pop_front() else {
                break;
            };
            g.total_bytes = g.total_bytes.saturating_sub(old.byte_len);
            if let FrameBacking::Disk(path) = old.backing {
                let _ = std::fs::remove_file(path);
            }
        }
        true
    }

    /// Recall historical screen entries within `minutes_ago` matching optional `query`
    /// (case-insensitive substring over title, exe, path, or action note). If `seq` is
    /// provided, loads that exact frame; otherwise loads the most recent matching frame.
    pub fn recall(
        &self,
        minutes_ago: u64,
        query: Option<&str>,
        seq: Option<u64>,
    ) -> ScreenRecallResult {
        let now = Instant::now();
        let window = Duration::from_secs(minutes_ago.clamp(1, 120).saturating_mul(60));
        let needle = query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase());

        let (total_stored, matched_count, timeline, picked_frame) = {
            let Ok(g) = self.inner.lock() else {
                return ScreenRecallResult {
                    total_stored: 0,
                    matched_count: 0,
                    timeline: Vec::new(),
                    selected: None,
                    image_data_url: None,
                };
            };
            let total = g.frames.len();
            let matching: Vec<&StoredFrame> = g
                .frames
                .iter()
                .filter(|f| {
                    if let Some(target_seq) = seq {
                        return f.seq == target_seq;
                    }
                    if now.saturating_duration_since(f.captured_at) > window {
                        return false;
                    }
                    if let Some(ref q) = needle {
                        let title_m = f.window_title.to_lowercase().contains(q);
                        let exe_m = f.app_exe.to_lowercase().contains(q);
                        let path_m = f
                            .doc_path
                            .as_deref()
                            .is_some_and(|p| p.to_lowercase().contains(q));
                        let act_m = f.action_note.to_lowercase().contains(q);
                        title_m || exe_m || path_m || act_m
                    } else {
                        true
                    }
                })
                .collect();

            let matched_n = matching.len();
            let skip = matched_n.saturating_sub(MAX_TIMELINE_ROWS);
            let timeline: Vec<ScreenMemorySummary> = matching
                .iter()
                .skip(skip)
                .map(|f| frame_to_summary(f, now))
                .collect();
            let picked = matching.last().copied().cloned();
            (total, matched_n, timeline, picked)
        };

        let (selected, image_data_url) = match picked_frame {
            Some(f) => {
                let summary = frame_to_summary(&f, now);
                let url = load_frame_data_url(&f);
                (Some(summary), url)
            }
            None => (None, None),
        };

        ScreenRecallResult {
            total_stored,
            matched_count,
            timeline,
            selected,
            image_data_url,
        }
    }
}

impl Drop for ScreenMemoryStore {
    fn drop(&mut self) {
        if let Some(ref dir) = self.session_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn frame_to_summary(f: &StoredFrame, now: Instant) -> ScreenMemorySummary {
    let age_s = (now.saturating_duration_since(f.captured_at).as_secs_f64() * 10.0).round() / 10.0;
    ScreenMemorySummary {
        seq: f.seq,
        age_s,
        epoch_ms: f.epoch_ms,
        window_id: f.window_id.clone(),
        window_title: f.window_title.clone(),
        app_exe: f.app_exe.clone(),
        doc_path: f.doc_path.clone(),
        action_note: f.action_note.clone(),
    }
}

fn decode_image_data_url(data_url: &str) -> Option<(String, Vec<u8>)> {
    let (prefix, b64) = data_url.split_once(";base64,")?;
    if !prefix.starts_with("data:image/") {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    Some((format!("{};base64,", prefix), bytes))
}

fn load_frame_data_url(f: &StoredFrame) -> Option<String> {
    let bytes = match &f.backing {
        FrameBacking::Disk(path) => std::fs::read(path).ok()?,
        FrameBacking::Inline(b) => b.clone(),
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some(format!("{}{}", f.mime_prefix, encoded))
}

fn prune_stale_session_dirs(root: &PathBuf) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mt| now.duration_since(mt).ok())
            .is_some_and(|age| age.as_secs() > STALE_DIR_MAX_AGE_SECS);
        if stale {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_jpeg_url(seed: u8, len: usize) -> String {
        let bytes: Vec<u8> = (0..len).map(|i| seed.wrapping_add(i as u8)).collect();
        format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        )
    }

    fn make_win(id: &str, title: &str, exe: &str) -> WindowInfo {
        WindowInfo {
            id: id.into(),
            title: title.into(),
            exe: exe.into(),
            ..Default::default()
        }
    }

    #[test]
    fn skips_sensitive_and_self_windows() {
        let store = ScreenMemoryStore::new(ScreenMemoryConfig {
            enabled: true,
            max_frames: 10,
            max_bytes: 1024 * 1024,
            min_interval_ms: 0,
            min_visual_diff: 0.0,
            storage_dir: None,
        });
        let img = fake_jpeg_url(1, 128);
        assert!(!store.record_data_url(&make_win("1", "Vault - Password Manager", "vault.exe"), &img, "shot", None));
        assert!(!store.record_data_url(&make_win("2", "文档 (无痕模式)", "browser.exe"), &img, "shot", None));
        assert!(!store.record_data_url(&make_win("3", "KV-Dive HUD", "kv-dive.exe"), &img, "shot", None));
        assert!(store.is_empty());

        assert!(store.record_data_url(&make_win("4", "Quarterly Report - Notes", "editor.exe"), &img, "screenshot", None));
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn deduplicates_unchanged_and_evicts_oldest_under_byte_cap() {
        let store = ScreenMemoryStore::new(ScreenMemoryConfig {
            enabled: true,
            max_frames: 10,
            max_bytes: 600,
            min_interval_ms: 5_000,
            min_visual_diff: 1.5,
            storage_dir: None,
        });
        let w = make_win("10", "Terminal - Build Log", "term.exe");
        let img1 = fake_jpeg_url(1, 200);
        let img2 = fake_jpeg_url(2, 200);
        let img3 = fake_jpeg_url(3, 200);
        let img4 = fake_jpeg_url(4, 200);

        assert!(store.record_data_url(&w, &img1, "shot1", None));
        // Unchanged within min_interval_ms -> skipped
        assert!(!store.record_data_url(&w, &img2, "shot2", Some(0.3)));
        // Visual diff >= min_visual_diff -> recorded even within interval
        assert!(store.record_data_url(&w, &img2, "shot2_changed", Some(4.2)));
        assert!(store.record_data_url(&w, &img3, "shot3_changed", Some(5.0)));
        assert!(store.record_data_url(&w, &img4, "shot4_changed", Some(6.0)));

        // max_bytes=600 with 200B frames caps count at 3 (oldest seq=1 evicted)
        assert_eq!(store.len(), 3);
        let res = store.recall(10, Some("build log"), None);
        assert_eq!(res.matched_count, 3);
        assert_eq!(res.timeline[0].seq, 2);
        assert_eq!(res.selected.as_ref().unwrap().seq, 4);
        assert_eq!(res.image_data_url.as_deref(), Some(img4.as_str()));

        // Specific seq lookup returns exact earlier frame
        let old_res = store.recall(10, None, Some(2));
        assert_eq!(old_res.selected.as_ref().unwrap().seq, 2);
        assert_eq!(old_res.image_data_url.as_deref(), Some(img2.as_str()));
    }
}
