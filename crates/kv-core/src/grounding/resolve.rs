use crate::types::{DefaultApp, WindowInfo};
use std::collections::{HashMap, HashSet};

const SKIP_TOKENS: &[&str] = &[
    "new",
    "tab",
    "window",
    "exe",
    "com",
    "org",
    "net",
    "www",
    "http",
    "https",
    "app",
    "system32",
    "powershell",
    "cmd",
    "txt",
    "doc",
    "docx",
    "pdf",
    "xls",
    "xlsx",
    "ppt",
    "pptx",
    "csv",
    "png",
    "jpg",
    "jpeg",
    "gif",
    "svg",
    "zip",
    "rar",
    "json",
    "yaml",
    "yml",
    "xml",
    "html",
    "htm",
    "css",
    "log",
    "tmp",
    "bak",
    "ini",
    "cfg",
    "rtf",
    "odt",
    "mp3",
    "mp4",
    "wav",
];

fn role_terms(role: &str) -> &'static [&'static str] {
    match role.to_lowercase().as_str() {
        "browser" => &["browser", "浏览器", "网页"],
        "editor" => &["editor", "编辑器"],
        "terminal" => &["terminal", "终端"],
        "mail" => &["mail", "email", "邮箱", "邮件"],
        "music" => &["music", "音乐", "播放器"],
        "notes" => &["notes", "笔记"],
        _ => &[],
    }
}

fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

fn has_visible_bounds(w: &WindowInfo) -> bool {
    let Some(b) = w.bounds.as_deref().filter(|s| !s.is_empty()) else {
        return true;
    };
    let nums: Vec<i32> = b.split(',').filter_map(|p| p.trim().parse().ok()).collect();
    nums.len() == 4 && (nums[2] - nums[0]) >= 80 && (nums[3] - nums[1]) >= 80
}

fn window_tokens(w: &WindowInfo) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let raw = format!("{} {} {}", w.title, w.uwp.as_deref().unwrap_or(""), w.name);
    for part in raw.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '-' | '\u{2013}'
                    | '\u{2014}'
                    | '|'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '<'
                    | '>'
                    | ','
                    | '.'
                    | ';'
                    | ':'
                    | '!'
                    | '?'
                    | '~'
                    | '·'
                    | '：'
                    | '/'
                    | '\\'
            )
    }) {
        let s = part.trim();
        if s.is_empty() {
            continue;
        }
        let len = s.chars().count();
        let ok = if has_cjk(s) { len >= 2 } else { len >= 3 };
        if !ok {
            continue;
        }
        let low = s.to_lowercase();
        if SKIP_TOKENS.contains(&low.as_str()) {
            continue;
        }
        if seen.insert(low) {
            out.push(s.to_string());
        }
    }
    out
}

fn is_ascii_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn spoken_contains(spoken: &str, tok: &str) -> bool {
    if spoken.is_empty() || tok.is_empty() {
        return false;
    }
    if has_cjk(tok) {
        return spoken.contains(tok);
    }
    let low = spoken.to_lowercase();
    let t = tok.to_lowercase();
    let lb = low.as_bytes();
    let tb = t.as_bytes();
    let (Some(&first_b), Some(&last_b)) = (tb.first(), tb.last()) else {
        return false;
    };
    let mut pos = 0;
    while let Some(rel) = low[pos..].find(&t) {
        let idx = pos + rel;
        let end = idx + tb.len();
        let left_ok = !is_ascii_word(first_b) || idx == 0 || !is_ascii_word(lb[idx - 1]);
        let right_ok = !is_ascii_word(last_b) || end >= lb.len() || !is_ascii_word(lb[end]);
        if left_ok && right_ok {
            return true;
        }
        pos = idx + 1;
    }
    false
}

fn match_app_key(w: &WindowInfo, key: &str) -> bool {
    let k = key.trim().to_lowercase();
    if k.chars().count() < 2 {
        return false;
    }
    let hay = format!(
        "{} {} {} {}",
        w.name,
        w.exe,
        w.uwp.as_deref().unwrap_or(""),
        w.title
    )
    .to_lowercase();
    hay.contains(&k)
}

fn window_matches_app(w: &WindowInfo, app: &DefaultApp) -> bool {
    match_app_key(w, &app.name) || match_app_key(w, &app.id)
}

#[derive(Debug, Clone)]
pub struct ResolvedWindow {
    pub window: WindowInfo,
    pub reason: String,
}

pub fn resolve_target_window(
    rows: &[WindowInfo],
    spoken: &str,
    defaults: &HashMap<String, DefaultApp>,
) -> Option<ResolvedWindow> {
    if spoken.trim().is_empty() {
        return None;
    }
    let cur = rows.iter().find(|w| w.active && !w.min);
    let visible: Vec<&WindowInfo> = rows
        .iter()
        .filter(|w| !w.id.is_empty() && !w.min && !w.is_self_window() && has_visible_bounds(w))
        .collect();
    let minimized: Vec<&WindowInfo> = rows
        .iter()
        .filter(|w| !w.id.is_empty() && w.min && !w.is_self_window())
        .collect();

    // 1. Explicit window/app mention
    let cur_matches = cur
        .filter(|c| !c.is_self_window())
        .map(|c| window_tokens(c).iter().any(|t| spoken_contains(spoken, t)))
        .unwrap_or(false);
    if !cur_matches {
        let pick = |list: &[&WindowInfo]| -> Option<WindowInfo> {
            let mut best_len = 0usize;
            let mut winners: Vec<&WindowInfo> = Vec::new();
            for &w in list {
                if w.active {
                    continue;
                }
                let mut max = 0usize;
                for t in window_tokens(w) {
                    if spoken_contains(spoken, &t) {
                        max = max.max(t.chars().count());
                    }
                }
                if max > best_len {
                    best_len = max;
                    winners = vec![w];
                } else if max > 0 && max == best_len {
                    winners.push(w);
                }
            }
            if winners.len() == 1 {
                return Some(winners[0].clone());
            }
            if winners.len() > 1 {
                let exes: HashSet<String> = winners
                    .iter()
                    .map(|w| {
                        if !w.exe.is_empty() {
                            w.exe.to_lowercase()
                        } else {
                            w.name.to_lowercase()
                        }
                    })
                    .filter(|s| !s.is_empty())
                    .collect();
                if exes.len() == 1 {
                    return Some(winners[0].clone());
                }
            }
            None
        };
        if let Some(hit) = pick(&visible).or_else(|| pick(&minimized)) {
            return Some(ResolvedWindow {
                window: hit,
                reason: "mention".into(),
            });
        }
    }

    // 2. Configured defaultApps role match
    for (role, app) in defaults {
        let mut terms: Vec<&str> = vec![role.as_str()];
        terms.extend_from_slice(role_terms(role));
        if !terms.iter().any(|t| spoken_contains(spoken, t)) {
            continue;
        }
        if cur
            .filter(|c| !c.is_self_window())
            .map(|c| window_matches_app(c, app))
            .unwrap_or(false)
        {
            return None;
        }
        let pick_by_app = |list: &[&WindowInfo]| -> Option<WindowInfo> {
            list.iter()
                .find(|w| !w.active && match_app_key(w, &app.name))
                .or_else(|| list.iter().find(|w| !w.active && match_app_key(w, &app.id)))
                .map(|w| (*w).clone())
        };
        if let Some(hit) = pick_by_app(&visible).or_else(|| pick_by_app(&minimized)) {
            return Some(ResolvedWindow {
                window: hit,
                reason: format!("default:{}", role),
            });
        }
    }

    // 3. Foreground is assistant itself: step aside to Z-order topmost normal window behind it
    if cur.is_none() || cur.map(|c| c.is_self_window()).unwrap_or(false) {
        if let Some(behind) = visible.iter().find(|w| !w.active) {
            return Some(ResolvedWindow {
                window: (*behind).clone(),
                reason: "behind".into(),
            });
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_mentioned_and_behind_windows() {
        let self_win = WindowInfo {
            id: "1".into(),
            name: "cmd".into(),
            title: "KV-Dive".into(),
            active: true,
            ..Default::default()
        };
        let notes_win = WindowInfo {
            id: "2".into(),
            name: "EditorApp".into(),
            title: "ProjectNotes - EditorApp".into(),
            active: false,
            bounds: Some("0,0,1200,800".into()),
            ..Default::default()
        };
        let rows = vec![self_win, notes_win];
        let r = resolve_target_window(&rows, "向下滚动一下", &HashMap::new()).unwrap();
        assert_eq!(r.window.id, "2");
        assert_eq!(r.reason, "behind");
    }
}
