use kv_core::types::AppEntry;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

type DesktopCache = Mutex<Option<(Instant, Vec<DesktopAppRecord>)>>;

static DESKTOP_CACHE: OnceLock<DesktopCache> = OnceLock::new();

pub fn cached_desktop_records() -> Vec<DesktopAppRecord> {
    let cell = DESKTOP_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cell.lock() {
        if let Some((ts, recs)) = guard.as_ref() {
            if ts.elapsed() < Duration::from_secs(60) {
                return recs.clone();
            }
        }
    }
    let fresh = scan_desktop_records();
    if let Ok(mut guard) = cell.lock() {
        *guard = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

#[derive(Debug, Clone)]
pub struct DesktopAppRecord {
    pub id: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub exec_cmd: String,
    pub terminal: bool,
}

/// Parse a freedesktop `.desktop` file into a launchable record (OS-agnostic for unit testing).
pub fn parse_desktop_entry(id: &str, content: &str) -> Option<DesktopAppRecord> {
    let mut in_entry = false;
    let mut entry_type = String::new();
    let mut no_display = false;
    let mut hidden = false;
    let mut terminal = false;
    let mut name = String::new();
    let mut exec_cmd = String::new();
    let mut aliases = Vec::new();

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "Type" => entry_type = val.to_string(),
            "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
            "Terminal" => terminal = val.eq_ignore_ascii_case("true"),
            "Name" => {
                if name.is_empty() {
                    name = val.to_string();
                }
                aliases.push(val.to_string());
            }
            "Exec" => exec_cmd = val.to_string(),
            "GenericName" | "Keywords" => {
                for part in val.split(';') {
                    let p = part.trim();
                    if !p.is_empty() {
                        aliases.push(p.to_string());
                    }
                }
            }
            k if (k.starts_with("Name[") || k.starts_with("GenericName[")) && !val.is_empty() => {
                aliases.push(val.to_string());
            }
            _ => {}
        }
    }

    if entry_type != "Application" || no_display || hidden || name.is_empty() || exec_cmd.is_empty()
    {
        return None;
    }
    if let Some(bin) = split_exec_args(&exec_cmd).first() {
        if let Some(stem) = Path::new(bin).file_stem().and_then(|s| s.to_str()) {
            aliases.push(stem.to_string());
        }
    }
    Some(DesktopAppRecord {
        id: id.to_string(),
        name,
        aliases,
        exec_cmd,
        terminal,
    })
}

/// Split a `.desktop` `Exec=` line into argv, stripping freedesktop `%u`/`%F` placeholders.
pub fn split_exec_args(exec_cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in exec_cmd.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args.into_iter()
        .filter(|a| !(a.starts_with('%') && a.len() == 2))
        .collect()
}

fn split_ascii_tokens(s: &str) -> Vec<&str> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Match a normalized query against an alias/id without false mid-word ASCII hits
/// (e.g. preventing a 3-letter acronym from matching inside `"spreadsheet"`).
fn score_alias_match(haystack: &str, query: &str) -> i32 {
    if haystack == query {
        return 110;
    }
    let is_ascii_q = query.is_ascii();
    if is_ascii_q {
        let h_tokens = split_ascii_tokens(haystack);
        let q_tokens = split_ascii_tokens(query);
        if q_tokens.is_empty() {
            return 0;
        }
        if q_tokens.len() == 1 {
            let qt = q_tokens[0];
            if h_tokens.contains(&qt) {
                return 95;
            }
            // Prefix match on a word boundary requires >= 4 chars (e.g. "calc" -> "calculator",
            // "fire" -> "firefox") so short 2-3 char acronyms never hijack unrelated apps.
            if qt.len() >= 4 && h_tokens.iter().any(|ht| ht.starts_with(qt)) {
                return 80;
            }
            return 0;
        }
        // Multi-word ASCII query (e.g. "visual studio code"): require every token to match a word.
        if q_tokens.iter().all(|qt| {
            h_tokens
                .iter()
                .any(|ht| *ht == *qt || (qt.len() >= 4 && ht.starts_with(qt)))
        }) {
            return 90;
        }
        return 0;
    }
    // Non-ASCII / CJK queries have no word spaces; allow prefix or substring matching.
    if haystack.starts_with(query) || (haystack.chars().count() >= 2 && query.starts_with(haystack))
    {
        return 90;
    }
    if haystack.contains(query) || (haystack.chars().count() >= 2 && query.contains(haystack)) {
        return 70;
    }
    0
}

pub fn score_desktop_app(rec: &DesktopAppRecord, query: &str) -> i32 {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return 0;
    }
    let mut best = 0i32;
    let id_l = rec.id.to_lowercase();
    if id_l == q {
        best = best.max(120);
    } else {
        let id_score = score_alias_match(&id_l, &q);
        if id_score > 0 {
            best = best.max(id_score.min(100));
        }
    }
    if rec.name.to_lowercase() == q {
        best = best.max(115);
    }
    for alias in &rec.aliases {
        let a = alias.to_lowercase();
        best = best.max(score_alias_match(&a, &q));
    }
    // Prefer real GUI desktop apps over `Terminal=true` CLI entries (e.g. `vim.desktop` with
    // `GenericName=Text Editor`) when launching desktop applications without a terminal wrapper.
    if rec.terminal && best > 0 {
        best = (best - 30).max(1);
    }
    best
}

pub fn desktop_app_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        PathBuf::from("/var/lib/snapd/desktop/applications"),
        PathBuf::from("/var/lib/flatpak/exports/share/applications"),
    ];
    if let Ok(home) = std::env::var("HOME") {
        dirs.insert(
            0,
            PathBuf::from(&home).join(".local/share/flatpak/exports/share/applications"),
        );
        dirs.insert(0, PathBuf::from(home).join(".local/share/applications"));
    }
    dirs
}

/// Normalize a POSIX file or directory path for exact equality matching across canonicalized and
/// raw paths (strips quotes and trailing slashes, keeping `/` intact).
pub fn normalize_posix_path_key(raw: &str) -> String {
    let cleaned = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if cleaned.is_empty() {
        return String::new();
    }
    let resolved = Path::new(cleaned)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(cleaned));
    let s = resolved.to_string_lossy();
    if s == "/" {
        "/".to_string()
    } else {
        s.trim_end_matches('/').to_string()
    }
}

/// Resolve an existing local file or folder path from `launch_app` queries (`~/` expanded).
/// Only accepts inputs that explicitly look like POSIX paths (`/`, `~/`, `./`, `../`, or contain
/// `/`) so bare app names never accidentally match a same-named file in the working directory.
pub fn resolve_existing_local_path(queries: &[&str]) -> Option<PathBuf> {
    for raw in queries {
        let cleaned = raw.trim().trim_matches('"').trim_matches('\'').trim();
        if cleaned.is_empty() || cleaned.contains("://") {
            continue;
        }
        let expanded = if let Some(rest) = cleaned.strip_prefix("~/") {
            match std::env::var("HOME") {
                Ok(home) if !home.is_empty() => PathBuf::from(home).join(rest),
                _ => continue,
            }
        } else if cleaned == "~" {
            match std::env::var("HOME") {
                Ok(home) if !home.is_empty() => PathBuf::from(home),
                _ => continue,
            }
        } else if cleaned.contains('/') {
            PathBuf::from(cleaned)
        } else {
            continue;
        };
        if expanded.exists() {
            return Some(expanded);
        }
    }
    None
}

pub fn path_match_label(path: &Path) -> Option<String> {
    let raw = if path.is_dir() {
        path.file_name().and_then(|s| s.to_str())
    } else {
        path.file_stem()
            .and_then(|s| s.to_str())
            .or_else(|| path.file_name().and_then(|s| s.to_str()))
    }?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn is_transient_splash_title(title: &str) -> bool {
    let t = title.trim().to_ascii_lowercase();
    t.is_empty()
        || t.starts_with("opening")
        || t.starts_with("starting")
        || t.starts_with("loading")
        || t.contains("正在打开")
        || t.contains("正在启动")
        || t.contains("正在加载")
}

/// Check whether an open Linux desktop window already represents `target_path`.
/// - For directories: requires an exact canonical `w.folder` match (NEVER bare basename fallback
///   which would hijack a stale same-named folder window from another directory).
/// - For files: prefers exact canonical `w.doc_path` equality; when `w.doc_path` is known and
///   points elsewhere, returns `false`; otherwise matches filename/stem cleanly against `w.title`.
pub fn window_matches_local_path(
    w: &kv_core::types::WindowInfo,
    target_path: &Path,
    label: Option<&str>,
) -> bool {
    if w.is_self_window() || w.min {
        return false;
    }
    let want = normalize_posix_path_key(&target_path.to_string_lossy());
    if target_path.is_dir() {
        if let Some(ref folder) = w.folder {
            return normalize_posix_path_key(folder) == want;
        }
        return !want.is_empty() && w.title.contains(&want);
    }
    if let Some(ref dp) = w.doc_path {
        return normalize_posix_path_key(dp) == want;
    }
    let title_low = w.title.to_lowercase();
    if let Some(fname) = target_path.file_name().and_then(|s| s.to_str()) {
        let fl = fname.trim().to_lowercase();
        if fl.len() >= 2 && title_low.contains(&fl) {
            return true;
        }
    }
    if let Some(lbl) = label {
        let ll = lbl.trim().to_lowercase();
        if ll.len() >= 2 && score_alias_match(&title_low, &ll) >= 70 {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn merged_xdg_data_dirs() -> String {
    let base = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    let mut parts: Vec<String> = base
        .split(':')
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .collect();
    for extra in [
        "/var/lib/snapd/desktop",
        "/var/lib/flatpak/exports/share",
    ] {
        if Path::new(extra).is_dir() && !parts.iter().any(|p| p == extra) {
            parts.push(extra.to_string());
        }
    }
    parts.join(":")
}

pub fn scan_desktop_records() -> Vec<DesktopAppRecord> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for dir in desktop_app_dirs() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !seen.insert(stem.to_lowercase()) {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&p) {
                if let Some(rec) = parse_desktop_entry(stem, &raw) {
                    out.push(rec);
                }
            }
        }
    }
    out
}

pub fn records_to_entries(
    records: &[DesktopAppRecord],
    running_exes: &HashSet<String>,
) -> Vec<AppEntry> {
    records
        .iter()
        .map(|r| {
            let bin = split_exec_args(&r.exec_cmd).into_iter().next();
            let is_running = bin
                .as_deref()
                .and_then(|b| Path::new(b).file_name().and_then(|s| s.to_str()))
                .map(|n| running_exes.contains(&n.to_lowercase()))
                .unwrap_or(false);
            AppEntry {
                id: r.id.clone(),
                display_name: r.name.clone(),
                exe: bin,
                is_running,
            }
        })
        .collect()
}

#[cfg(target_os = "linux")]
pub fn list_apps_sync() -> Vec<AppEntry> {
    let running: HashSet<String> = crate::windows_linux::list_windows_sync(false, false)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|w| {
            Path::new(&w.exe)
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_lowercase())
        })
        .collect();
    let recs = cached_desktop_records();
    records_to_entries(&recs, &running)
}

/// Resolve the target window opened or updated by `launch_app_sync` (OS-agnostic for unit tests).
///
/// Priority:
/// 1. Any newly created window ID not present before spawn.
/// 2. Once `allow_reuse` is reached: an existing window whose title changed after spawn
///    (preferring one whose title/name matches `match_tokens`, e.g. web-wrapper `--new-tab`
///    launchers like `dsh-web-open` opening "DeepSeek Harness" inside an existing Firefox window).
/// 3. An existing window matching `match_tokens` (including `.desktop` Name/GenericName aliases).
pub fn find_launched_window(
    before_ids: &HashSet<String>,
    before_titles: &HashMap<String, String>,
    wins: &[kv_core::types::WindowInfo],
    match_tokens: &[String],
    allow_reuse: bool,
) -> Option<kv_core::types::WindowInfo> {
    if let Some(w) = wins.iter().find(|w| !before_ids.contains(&w.id)) {
        return Some(w.clone());
    }
    if !allow_reuse {
        return None;
    }
    let matches_tokens = |w: &kv_core::types::WindowInfo| -> bool {
        let wn = w.name.to_lowercase();
        let we = Path::new(&w.exe)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        let wt = w.title.to_lowercase();
        match_tokens.iter().any(|tok| {
            !tok.is_empty() && (wn.contains(tok) || we.contains(tok) || wt.contains(tok))
        })
    };
    let title_changed = |w: &kv_core::types::WindowInfo| -> bool {
        before_titles
            .get(&w.id)
            .map(|old| old != &w.title)
            .unwrap_or(false)
    };
    if let Some(w) = wins.iter().find(|w| title_changed(w) && matches_tokens(w)) {
        return Some(w.clone());
    }
    if let Some(w) = wins.iter().find(|w| title_changed(w)) {
        return Some(w.clone());
    }
    wins.iter().find(|w| matches_tokens(w)).cloned()
}

#[cfg(target_os = "linux")]
pub fn launch_app_sync(
    query: &str,
    alt: Option<&str>,
) -> anyhow::Result<Option<kv_core::types::WindowInfo>> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let queries: Vec<&str> = [Some(query), alt]
        .into_iter()
        .flatten()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if queries.is_empty() {
        return Ok(None);
    }

    let before_wins = crate::windows_linux::list_windows_sync(false, false).unwrap_or_default();
    let before_ids: HashSet<String> = before_wins.iter().map(|w| w.id.clone()).collect();

    // 0. Direct existing local file or folder path: reuse an exact matching open window or launch
    //    via xdg-open with AT-SPI accessibility + Snap/Flatpak XDG_DATA_DIRS enabled.
    if let Some(local_path) = resolve_existing_local_path(&queries) {
        let label = path_match_label(&local_path);
        if let Some(existing) = before_wins
            .iter()
            .find(|w| window_matches_local_path(w, &local_path, label.as_deref()))
        {
            let _ = crate::windows_linux::window_action_sync(
                existing,
                kv_core::types::WindowAction::Focus,
            );
            std::thread::sleep(Duration::from_millis(80));
            return Ok(Some(existing.clone()));
        }

        let mut cmd = Command::new("xdg-open");
        if let Ok(home) = std::env::var("HOME") {
            if Path::new(&home).is_dir() {
                cmd.current_dir(home);
            }
        }
        cmd.arg(&local_path)
            .env("GTK_MODULES", "gail:atk-bridge")
            .env("ACCESSIBILITY_ENABLED", "1")
            .env("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1")
            .env("XDG_DATA_DIRS", merged_xdg_data_dirs())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _child = cmd.spawn()?;

        // Heavy office apps cold-starting a document can take 8-14s before their document title
        // replaces the startup splash; poll up to 16s while returning immediately (<200ms) once
        // the real matching non-splash window appears.
        let deadline = Instant::now() + Duration::from_secs(16);
        let mut fallback_new: Option<kv_core::types::WindowInfo> = None;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(120));
            let Ok(now) = crate::windows_linux::list_windows_sync(false, false) else {
                continue;
            };
            if let Some(w) = now.iter().find(|w| {
                !w.is_self_window()
                    && !w.min
                    && !is_transient_splash_title(&w.title)
                    && window_matches_local_path(w, &local_path, label.as_deref())
            }) {
                let _ = crate::windows_linux::window_action_sync(
                    w,
                    kv_core::types::WindowAction::Focus,
                );
                return Ok(Some(w.clone()));
            }
            if fallback_new.is_none() {
                fallback_new = now
                    .iter()
                    .find(|w| {
                        !w.is_self_window()
                            && !w.min
                            && !before_ids.contains(&w.id)
                            && !is_transient_splash_title(&w.title)
                    })
                    .cloned();
            }
            if let Some(ref fb) = fallback_new {
                if label.is_none()
                    || deadline.saturating_duration_since(Instant::now())
                        <= Duration::from_secs(10)
                {
                    let _ = crate::windows_linux::window_action_sync(
                        fb,
                        kv_core::types::WindowAction::Focus,
                    );
                    return Ok(Some(fb.clone()));
                }
            }
        }
        return Ok(fallback_new);
    }

    let before_titles: HashMap<String, String> = before_wins
        .into_iter()
        .map(|w| (w.id, w.title))
        .collect();

    let records = cached_desktop_records();
    let mut best: Option<(i32, &DesktopAppRecord)> = None;
    for rec in &records {
        let mut s = score_desktop_app(rec, query);
        if let Some(a) = alt {
            s = s.max(score_desktop_app(rec, a));
        }
        if s > best.map(|(bs, _)| bs).unwrap_or(0) {
            best = Some((s, rec));
        }
    }

    let argv = if let Some((_, rec)) = best {
        split_exec_args(&rec.exec_cmd)
    } else {
        // Fallback: allow direct executable name if present on PATH.
        let candidate = alt.unwrap_or(query).trim();
        if candidate.is_empty() || candidate.contains(' ') {
            return Ok(None);
        }
        vec![candidate.to_string()]
    };
    let Some((prog, rest)) = argv.split_first() else {
        return Ok(None);
    };

    let mut cmd = Command::new(prog);
    if let Ok(home) = std::env::var("HOME") {
        if Path::new(&home).is_dir() {
            cmd.current_dir(home);
        }
    }
    cmd.args(rest)
        .env("GTK_MODULES", "gail:atk-bridge")
        .env("ACCESSIBILITY_ENABLED", "1")
        .env("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1")
        .env("XDG_DATA_DIRS", merged_xdg_data_dirs())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _child = cmd.spawn()?;

    let prog_stem = Path::new(prog)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(prog)
        .to_lowercase();
    let mut match_tokens: Vec<String> = Vec::new();
    let mut push_tok = |raw: &str| {
        let low = raw.trim().to_lowercase();
        if low.len() >= 2 && !match_tokens.contains(&low) {
            match_tokens.push(low);
        }
    };
    push_tok(&prog_stem);
    push_tok(query);
    if let Some(a) = alt {
        push_tok(a);
    }
    if let Some((_, rec)) = best {
        push_tok(&rec.id);
        push_tok(&rec.name);
        for alias in &rec.aliases {
            push_tok(alias);
        }
    }

    let deadline = Instant::now() + Duration::from_secs(12);
    let reuse_after = Instant::now() + Duration::from_millis(800);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(60));
        if let Ok(wins) = crate::windows_linux::list_windows_sync(false, false) {
            let allow_reuse = Instant::now() >= reuse_after;
            if let Some(w) =
                find_launched_window(&before_ids, &before_titles, &wins, &match_tokens, allow_reuse)
            {
                let _ = crate::windows_linux::window_action_sync(
                    &w,
                    kv_core::types::WindowAction::Focus,
                );
                return Ok(Some(w));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod launch_match_tests {
    use super::*;
    use kv_core::types::WindowInfo;

    fn win(id: &str, name: &str, title: &str) -> WindowInfo {
        WindowInfo {
            id: id.into(),
            name: name.into(),
            exe: name.into(),
            title: title.into(),
            bounds: Some("0,0,1280,800".into()),
            pid: 1,
            active: true,
            ..WindowInfo::default()
        }
    }

    #[test]
    fn find_launched_window_catches_web_wrapper_tab_title_change() {
        let before_ids: HashSet<String> = ["60817412".into()].into_iter().collect();
        let before_titles: HashMap<String, String> =
            [("60817412".into(), "新标签页 — Mozilla Firefox".into())]
                .into_iter()
                .collect();
        let after = vec![win(
            "60817412",
            "firefox_firefox",
            "DeepSeek Harness — Mozilla Firefox",
        )];
        let tokens = vec!["dsh".into(), "deepseek harness".into()];
        assert!(
            find_launched_window(&before_ids, &before_titles, &after, &tokens, false).is_none()
        );
        let hit = find_launched_window(&before_ids, &before_titles, &after, &tokens, true)
            .expect("must detect tab title change in existing browser window");
        assert_eq!(hit.id, "60817412");
    }

    #[test]
    fn find_launched_window_matches_desktop_generic_name_alias_even_without_title_change() {
        let before_ids: HashSet<String> = ["60817412".into()].into_iter().collect();
        let before_titles: HashMap<String, String> = [(
            "60817412".into(),
            "DeepSeek Harness — Mozilla Firefox".into(),
        )]
        .into_iter()
        .collect();
        let after = vec![win(
            "60817412",
            "firefox_firefox",
            "DeepSeek Harness — Mozilla Firefox",
        )];
        let tokens = vec!["dsh".into(), "deepseek harness".into()];
        let hit = find_launched_window(&before_ids, &before_titles, &after, &tokens, true)
            .expect("must match existing window via .desktop GenericName alias");
        assert_eq!(hit.id, "60817412");
    }

    #[test]
    fn resolve_existing_local_path_requires_path_syntax_and_existing_target() {
        let tmp = std::env::temp_dir().join(format!(
            "kv_linux_path_test_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&tmp);
        let file = tmp.join("budget.xlsx");
        fs::write(&file, b"demo").unwrap();

        let dir_s = tmp.to_string_lossy().replace('\\', "/");
        let file_s = file.to_string_lossy().replace('\\', "/");
        assert_eq!(
            resolve_existing_local_path(&[&dir_s]).as_deref(),
            Some(Path::new(&dir_s))
        );
        assert_eq!(
            resolve_existing_local_path(&[&file_s]).as_deref(),
            Some(Path::new(&file_s))
        );
        assert_eq!(resolve_existing_local_path(&["budget.xlsx"]), None);
        assert_eq!(resolve_existing_local_path(&["https://example.com/a"]), None);
        assert_eq!(
            resolve_existing_local_path(&["/definitely/missing/kv_dive_nope.odt"]),
            None
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn window_matches_local_path_guards_dir_basename_and_doc_path_collisions() {
        let tmp = std::env::temp_dir().join(format!(
            "kv_linux_match_test_{}",
            std::process::id()
        ));
        let dir_a = tmp.join("a/inbox");
        let dir_b = tmp.join("b/inbox");
        let _ = fs::create_dir_all(&dir_a);
        let _ = fs::create_dir_all(&dir_b);
        let file_a = dir_a.join("report.odt");
        let file_b = dir_b.join("report.odt");
        fs::write(&file_a, b"a").unwrap();
        fs::write(&file_b, b"b").unwrap();

        let mut fm_a = win("1", "org.gnome.Nautilus", "inbox");
        fm_a.folder = Some(dir_a.to_string_lossy().into_owned());
        assert!(window_matches_local_path(&fm_a, &dir_a, Some("inbox")));
        assert!(!window_matches_local_path(&fm_a, &dir_b, Some("inbox")));

        // Bare basename title without w.folder must NOT hijack another same-named folder!
        let fm_bare = win("2", "org.gnome.Nautilus", "inbox");
        assert!(!window_matches_local_path(&fm_bare, &dir_a, Some("inbox")));

        // Exact w.doc_path match beats same-filename collision in another directory.
        let mut doc_a = win("3", "soffice.bin", "report.odt — LibreOffice Writer");
        doc_a.doc_path = Some(file_a.to_string_lossy().into_owned());
        assert!(window_matches_local_path(&doc_a, &file_a, Some("report")));
        assert!(!window_matches_local_path(&doc_a, &file_b, Some("report")));

        // When w.doc_path is unset, title match works cleanly unless minimized.
        let doc_title_only = win("4", "soffice.bin", "report.odt — LibreOffice Writer");
        assert!(window_matches_local_path(
            &doc_title_only,
            &file_a,
            Some("report")
        ));
        let mut doc_min = doc_title_only.clone();
        doc_min.min = true;
        assert!(!window_matches_local_path(&doc_min, &file_a, Some("report")));

        assert!(is_transient_splash_title(""));
        assert!(is_transient_splash_title("Loading document..."));
        assert!(!is_transient_splash_title("report.odt — LibreOffice Writer"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn score_desktop_app_prefers_gui_entry_over_terminal_cli_alias_collision() {
        let gedit = parse_desktop_entry(
            "org.gnome.gedit",
            "[Desktop Entry]\nType=Application\nName=Text Editor\nExec=gedit %U\nTerminal=false\n",
        )
        .unwrap();
        let vim = parse_desktop_entry(
            "vim",
            "[Desktop Entry]\nType=Application\nName=Vim\nGenericName=Text Editor\nExec=vim %F\nTerminal=true\n",
        )
        .unwrap();
        assert!(
            score_desktop_app(&gedit, "Text Editor") > score_desktop_app(&vim, "Text Editor"),
            "GUI Text Editor must outrank Terminal=true vim.desktop"
        );
    }
}
