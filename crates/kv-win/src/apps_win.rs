#![cfg(windows)]

use crate::windows_win::{bring_to_front, id_to_hwnd, list_windows_sync};
use anyhow::Result;
use kv_core::types::{AppEntry, WindowInfo};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    AssocQueryStringW, BHID_EnumItems, FindExecutableW, IEnumShellItems, IShellItem,
    SHCreateItemFromParsingName, ShellExecuteW, ASSOCF_NONE, ASSOCSTR_EXECUTABLE,
    SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

type AppsFolderCacheEntry = (Instant, Vec<(String, String)>);

static APPS_FOLDER_CACHE: OnceLock<Mutex<Option<AppsFolderCacheEntry>>> = OnceLock::new();
const APPS_FOLDER_CACHE_TTL: Duration = Duration::from_secs(60);

fn enumerate_apps_folder() -> Vec<(String, String)> {
    let cache = APPS_FOLDER_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((at, ref items)) = *guard {
            if at.elapsed() < APPS_FOLDER_CACHE_TTL && !items.is_empty() {
                return items.clone();
            }
        }
    }
    let out = enumerate_apps_folder_uncached();
    if !out.is_empty() {
        if let Ok(mut guard) = cache.lock() {
            *guard = Some((Instant::now(), out.clone()));
        }
    }
    out
}

fn enumerate_apps_folder_uncached() -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = hr.is_ok();
        if let Ok(folder) =
            SHCreateItemFromParsingName::<_, _, IShellItem>(w!("shell:AppsFolder"), None)
        {
            if let Ok(enumerator) =
                folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems)
            {
                loop {
                    let mut items: [Option<IShellItem>; 1] = [None];
                    let mut fetched = 0u32;
                    if enumerator.Next(&mut items, Some(&mut fetched)).is_err() || fetched == 0 {
                        break;
                    }
                    if let Some(item) = items[0].take() {
                        let disp = item
                            .GetDisplayName(SIGDN_NORMALDISPLAY)
                            .ok()
                            .and_then(|p| {
                                let s = p.to_string().ok();
                                windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
                                s
                            })
                            .unwrap_or_default();
                        let aumid = item
                            .GetDisplayName(SIGDN_PARENTRELATIVEPARSING)
                            .ok()
                            .and_then(|p| {
                                let s = p.to_string().ok();
                                windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
                                s
                            })
                            .unwrap_or_default();
                        if !disp.is_empty() && !aumid.is_empty() {
                            out.push((disp, aumid));
                        }
                    }
                }
            }
        }
        if need_uninit {
            CoUninitialize();
        }
    }
    out
}

pub fn list_apps_sync() -> Vec<AppEntry> {
    let running = list_windows_sync(false, false, None);
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for w in &running {
        if w.is_self_window() {
            continue;
        }
        let disp = w.uwp.as_deref().unwrap_or(&w.name).to_string();
        let id = w.app_id.clone().unwrap_or_else(|| w.name.clone());
        if seen.insert(id.to_lowercase()) {
            entries.push(AppEntry {
                id,
                display_name: disp,
                exe: Some(w.exe.clone()),
                is_running: true,
            });
        }
    }
    for (disp, aumid) in enumerate_apps_folder() {
        if seen.insert(aumid.to_lowercase()) {
            entries.push(AppEntry {
                id: aumid,
                display_name: disp,
                exe: None,
                is_running: false,
            });
        }
    }
    entries
}

fn score_match(hay: &str, needle: &str) -> i32 {
    let h = hay.trim().to_lowercase();
    let n = needle.trim().to_lowercase();
    if n.is_empty() || h.is_empty() {
        return 0;
    }
    if h == n {
        return 100;
    }
    if h.starts_with(&n) {
        return 80;
    }
    if h.contains(&n) {
        return 60;
    }
    // Multi-word queries often carry a vendor or OS prefix before the actual app name
    // (e.g. "<Vendor> <App>" matching installed display name "<App>").
    let n_tokens: Vec<&str> = n.split_whitespace().collect();
    if n_tokens.len() >= 2 {
        let h_chars = h.chars().count();
        if h_chars >= 2 && (n.ends_with(&format!(" {}", h)) || n_tokens.iter().any(|t| *t == h)) {
            return 75;
        }
        if n_tokens.iter().all(|t| !t.is_empty() && h.contains(t)) {
            return 70;
        }
    }
    0
}

fn resolve_existing_local_path(queries: &[&str]) -> Option<PathBuf> {
    for raw in queries {
        let cleaned = raw.trim().trim_matches('"').trim_matches('\'').trim();
        if cleaned.is_empty() {
            continue;
        }
        // Only treat inputs containing a drive prefix, UNC prefix, or path separator as paths
        // so bare app names never accidentally match a same-named file in CWD.
        let looks_like_path = cleaned.contains('\\')
            || cleaned.contains('/')
            || (cleaned.len() >= 2 && cleaned.as_bytes()[1] == b':');
        if !looks_like_path {
            continue;
        }
        let pb = PathBuf::from(cleaned);
        if pb.exists() {
            return Some(pb);
        }
    }
    None
}

fn path_match_label(path: &Path) -> Option<String> {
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

fn normalize_win_path_key(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn is_transient_splash_title(title: &str) -> bool {
    let t = title.trim().to_ascii_lowercase();
    let base = t.split(" - ").next().unwrap_or(&t).trim();
    t.is_empty()
        || matches!(
            base,
            "" | "untitled" | "about:blank" | "new tab" | "新标签页"
        )
        || t.starts_with("opening")
        || t.starts_with("starting")
        || t.starts_with("loading")
        || t.contains("正在打开")
        || t.contains("正在启动")
        || t.contains("正在加载")
}

/// Ask Windows for the default executable registered to open `local_path` and return its
/// lowercase file stem (e.g. `"soffice"`, `"notepad"`), with zero hardcoded app names.
fn resolve_associated_exe_stem(local_path: &Path) -> Option<String> {
    if local_path.is_dir() {
        return Some("explorer".to_string());
    }
    let path_w = HSTRING::from(local_path.to_string_lossy().as_ref());
    let mut out_buf = [0u16; 260];
    let res = unsafe { FindExecutableW(PCWSTR(path_w.as_ptr()), PCWSTR::null(), &mut out_buf) };
    if (res.0 as isize) <= 32 {
        return None;
    }
    let nul = out_buf.iter().position(|&c| c == 0).unwrap_or(out_buf.len());
    let exe_str = String::from_utf16_lossy(&out_buf[..nul]);
    let stem = Path::new(exe_str.trim())
        .file_stem()
        .and_then(|s| s.to_str())?
        .trim()
        .to_ascii_lowercase();
    if stem.is_empty() {
        None
    } else {
        Some(stem)
    }
}

fn is_valid_associated_exe_path(exe_str: &str) -> bool {
    let trimmed = exe_str.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return false;
    }
    let p = Path::new(trimmed);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if stem.is_empty() || stem == "openwith" || stem == "rundll32" {
        return false;
    }
    // If Windows resolved an explicit absolute executable path (e.g. an uninstalled or
    // other-user binary), verify it actually exists before calling ShellExecuteW.
    if p.is_absolute() && !p.exists() {
        return false;
    }
    true
}

/// Fast Win32 check for whether `local_path`'s extension has a real registered handler
/// (`ASSOCSTR_EXECUTABLE`), rejecting Windows 11's fallback `OpenWith.exe` ("Pick an app")
/// and missing executables so `launch_app` fails in <10ms instead of waiting 18 seconds.
fn has_registered_file_association(local_path: &Path) -> bool {
    if local_path.is_dir() {
        return true;
    }
    let Some(ext) = local_path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    let ext_trimmed = ext.trim();
    if ext_trimmed.is_empty() {
        return false;
    }
    let dot_ext = HSTRING::from(format!(".{}", ext_trimmed));
    let mut out_buf = [0u16; 520];
    let mut out_len: u32 = out_buf.len() as u32;
    let hr = unsafe {
        AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_EXECUTABLE,
            PCWSTR(dot_ext.as_ptr()),
            PCWSTR::null(),
            PWSTR(out_buf.as_mut_ptr()),
            &mut out_len,
        )
    };
    if hr.is_err() || out_len <= 1 {
        return false;
    }
    let nul = out_buf.iter().position(|&c| c == 0).unwrap_or(out_buf.len());
    let exe_str = String::from_utf16_lossy(&out_buf[..nul]);
    is_valid_associated_exe_path(&exe_str)
}

fn window_matches_expected_exe(w: &WindowInfo, expected_stem: &str) -> bool {
    let want = expected_stem.trim().to_ascii_lowercase();
    if want.is_empty() {
        return true;
    }
    let name_stem = Path::new(w.name.trim())
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(w.name.trim())
        .to_ascii_lowercase();
    if name_stem == want {
        return true;
    }
    let exe_stem = Path::new(w.exe.trim())
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    !exe_stem.is_empty() && exe_stem == want
}

fn window_matches_local_path(w: &WindowInfo, target_path: &Path, label: Option<&str>) -> bool {
    if w.is_self_window() || w.min {
        return false;
    }
    if target_path.is_dir() {
        let want = normalize_win_path_key(&target_path.to_string_lossy());
        if let Some(ref folder) = w.folder {
            return normalize_win_path_key(folder) == want;
        }
        // Background file-manager windows leave `w.folder` unset; NEVER fall back to bare
        // basename title matching (which would reuse a stale same-named folder window from
        // another path). Only match without `w.folder` when the window title carries the full path.
        return !want.is_empty() && normalize_win_path_key(&w.title).contains(&want);
    }
    if let Some(lbl) = label {
        if score_match(&w.title, lbl) >= 60 {
            return true;
        }
    }
    false
}

pub fn launch_app_sync(query: &str, alt: Option<&str>) -> Result<Option<WindowInfo>> {
    let queries: Vec<&str> = [Some(query), alt]
        .into_iter()
        .flatten()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if queries.is_empty() {
        return Ok(None);
    }

    let before = list_windows_sync(false, false, None);

    // 0. Direct existing local file or folder path: open in its associated desktop app or file
    // manager without accidentally focusing an unrelated already-open document window.
    if let Some(local_path) = resolve_existing_local_path(&queries) {
        let label = path_match_label(&local_path);
        if let Some(existing) = before
            .iter()
            .find(|w| window_matches_local_path(w, &local_path, label.as_deref()))
        {
            if let Some(h) = id_to_hwnd(&existing.id) {
                let _ = bring_to_front(h);
                std::thread::sleep(Duration::from_millis(70));
            }
            return Ok(Some(existing.clone()));
        }
        let before_ids: HashSet<String> = before.iter().map(|w| w.id.clone()).collect();
        let expected_exe_stem = resolve_associated_exe_stem(&local_path)
            .filter(|s| s != "openwith" && s != "rundll32");
        if local_path.is_file()
            && expected_exe_stem.is_none()
            && !has_registered_file_association(&local_path)
        {
            let ext = local_path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{}", s))
                .unwrap_or_else(|| "(no extension)".to_string());
            anyhow::bail!(
                "file '{}' has no default associated application for '{}' on this system; launch a specific editor or viewer application first and open the file there",
                local_path.display(),
                ext
            );
        }
        let target_w = HSTRING::from(local_path.to_string_lossy().as_ref());
        let res = unsafe {
            ShellExecuteW(
                HWND::default(),
                w!("open"),
                PCWSTR(target_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if (res.0 as isize) <= 32 {
            return Ok(None);
        }
        // Heavy office apps cold-starting from scratch routinely need 10-14s before their
        // document title replaces the startup splash; keep polling up to 18s while still
        // returning immediately (<500ms) once the real matching window appears.
        let deadline = Instant::now() + Duration::from_secs(18);
        let mut fallback_new: Option<WindowInfo> = None;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(120));
            let now = list_windows_sync(false, false, None);
            // Prefer a window whose title/folder explicitly matches the opened file/folder
            // (skipping transient empty/loading splash windows while the real document opens).
            if let Some(w) = now.iter().find(|w| {
                !w.is_self_window()
                    && !w.min
                    && !is_transient_splash_title(&w.title)
                    && window_matches_local_path(w, &local_path, label.as_deref())
            }) {
                if let Some(h) = id_to_hwnd(&w.id) {
                    let _ = bring_to_front(h);
                    std::thread::sleep(Duration::from_millis(70));
                }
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
                            && expected_exe_stem
                                .as_deref()
                                .map(|stem| window_matches_expected_exe(w, stem))
                                .unwrap_or(true)
                    })
                    .cloned();
            }
            // If we have a non-splash new window from the associated executable and no label
            // to match (or after 6s grace), return it cleanly without waiting the full 18s.
            if let Some(ref fb) = fallback_new {
                if label.is_none()
                    || deadline.saturating_duration_since(Instant::now()) <= Duration::from_secs(12)
                {
                    if let Some(h) = id_to_hwnd(&fb.id) {
                        let _ = bring_to_front(h);
                        std::thread::sleep(Duration::from_millis(120));
                    }
                    return Ok(Some(fb.clone()));
                }
            }
        }
        return Ok(fallback_new);
    }

    // 1. Check already-running windows first (skipping transient splash/empty windows)
    let mut best_run: Option<(i32, WindowInfo)> = None;
    for w in &before {
        if w.is_self_window() || is_transient_splash_title(&w.title) {
            continue;
        }
        let mut s = 0;
        for q in &queries {
            s = s.max(score_match(&w.name, q));
            if let Some(u) = &w.uwp {
                s = s.max(score_match(u, q));
            }
            s = s.max(score_match(&w.title, q) / 2);
        }
        if s >= 60 && best_run.as_ref().map(|b| s > b.0).unwrap_or(true) {
            best_run = Some((s, w.clone()));
        }
    }
    if let Some((_, win)) = best_run {
        if let Some(h) = id_to_hwnd(&win.id) {
            let _ = bring_to_front(h);
            std::thread::sleep(Duration::from_millis(70));
        }
        return Ok(Some(win));
    }

    // 2. Match installed apps in shell:AppsFolder
    let installed = enumerate_apps_folder();
    let mut best_aumid: Option<(i32, String, String)> = None;
    for (disp, aumid) in &installed {
        let mut s = 0;
        for q in &queries {
            s = s.max(score_match(disp, q));
            s = s.max(score_match(aumid, q) - 10);
        }
        if s >= 50 && best_aumid.as_ref().map(|b| s > b.0).unwrap_or(true) {
            best_aumid = Some((s, disp.clone(), aumid.clone()));
        }
    }

    let before_ids: HashSet<String> = before.iter().map(|w| w.id.clone()).collect();
    let launched = if let Some((_, _disp, aumid)) = &best_aumid {
        let target = HSTRING::from(format!("shell:AppsFolder\\{}", aumid));
        let res = unsafe {
            ShellExecuteW(
                HWND::default(),
                w!("open"),
                w!("explorer.exe"),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        (res.0 as isize) > 32
    } else {
        // Direct ShellExecute fallback (e.g., notepad.exe, calc.exe)
        let exe = HSTRING::from(alt.unwrap_or(query));
        let res = unsafe {
            ShellExecuteW(
                HWND::default(),
                w!("open"),
                PCWSTR(exe.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        (res.0 as isize) > 32
    };

    if !launched {
        return Ok(None);
    }

    // 3. Poll up to 8s for new visible window (including UWP ApplicationFrameHost grace)
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(220));
        let now = list_windows_sync(false, false, None);
        if let Some(w) = now.iter().find(|w| {
            !w.is_self_window()
                && !w.min
                && !is_transient_splash_title(&w.title)
                && (!before_ids.contains(&w.id)
                    || queries.iter().any(|q| {
                        score_match(&w.name, q) >= 60
                            || w.uwp
                                .as_deref()
                                .map(|u| score_match(u, q) >= 60)
                                .unwrap_or(false)
                            || score_match(&w.title, q) >= 60
                    }))
        }) {
            if let Some(h) = id_to_hwnd(&w.id) {
                let _ = bring_to_front(h);
                // UWP show grace
                if w.name.eq_ignore_ascii_case("ApplicationFrameHost") {
                    std::thread::sleep(Duration::from_millis(220));
                    let _ = bring_to_front(h);
                }
            }
            return Ok(Some(w.clone()));
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_match_handles_vendor_prefixed_and_localized_app_names() {
        assert_eq!(score_match("Settings", "Settings"), 100);
        assert_eq!(score_match("Excel", "Microsoft Excel"), 75);
        assert_eq!(score_match("EXCEL", "Microsoft Excel"), 75);
        assert_eq!(score_match("Word", "Microsoft Word"), 75);
        assert_eq!(score_match("File Explorer", "Windows File Explorer"), 75);
        assert_eq!(score_match("设置", "Windows 设置"), 75);
        assert_eq!(score_match("记事本", "Windows 记事本"), 75);
        assert_eq!(score_match("Windows File Explorer", "File Explorer"), 60);
        assert_eq!(score_match("a", "foo a"), 0);
        assert_eq!(score_match("Notepad", "Calculator"), 0);
    }

    #[test]
    fn path_match_helpers_identify_files_and_folders_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "kvdive_apps_win_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("q4_sales.xlsx");
        let _ = std::fs::write(&file, b"demo");

        let found_file = resolve_existing_local_path(&[file.to_str().unwrap()]);
        assert_eq!(found_file.as_deref(), Some(file.as_path()));
        assert_eq!(path_match_label(&file).as_deref(), Some("q4_sales"));

        let found_dir = resolve_existing_local_path(&[dir.to_str().unwrap()]);
        assert_eq!(found_dir.as_deref(), Some(dir.as_path()));
        assert_eq!(
            path_match_label(&dir).as_deref(),
            dir.file_name().and_then(|s| s.to_str())
        );

        // Bare app name without path separators must never resolve as local path
        assert!(resolve_existing_local_path(&["Notepad", "Settings"]).is_none());

        let w_match = WindowInfo {
            id: "1".into(),
            title: "q4_sales - Spreadsheet".into(),
            ..Default::default()
        };
        let w_other = WindowInfo {
            id: "2".into(),
            title: "Q4_Budget - Spreadsheet".into(),
            ..Default::default()
        };
        assert!(window_matches_local_path(&w_match, &file, Some("q4_sales")));
        assert!(!window_matches_local_path(&w_other, &file, Some("q4_sales")));

        let w_folder = WindowInfo {
            id: "3".into(),
            title: "inbox".into(),
            folder: Some(dir.to_string_lossy().into_owned()),
            ..Default::default()
        };
        assert!(window_matches_local_path(&w_folder, &dir, Some("inbox")));

        // Stale same-named folder window pointing to a different path must NEVER match!
        let stale_dir = dir.parent().unwrap().join("old_deleted_run").join("inbox");
        let w_stale_folder = WindowInfo {
            id: "4".into(),
            title: "inbox - File Explorer".into(),
            folder: Some(stale_dir.to_string_lossy().into_owned()),
            ..Default::default()
        };
        assert!(!window_matches_local_path(
            &w_stale_folder,
            &dir,
            Some("inbox")
        ));

        // Background Explorer window with `folder: None` and matching basename must ALSO not match!
        let w_bg_unknown_folder = WindowInfo {
            id: "5".into(),
            title: "inbox - File Explorer".into(),
            folder: None,
            ..Default::default()
        };
        assert!(!window_matches_local_path(
            &w_bg_unknown_folder,
            &dir,
            Some("inbox")
        ));

        assert!(is_transient_splash_title(""));
        assert!(is_transient_splash_title("正在打开 - Document"));
        assert!(is_transient_splash_title("Opening - App"));
        assert!(is_transient_splash_title("Untitled - Google Chrome"));
        assert!(is_transient_splash_title("about:blank - Google Chrome"));
        assert!(!is_transient_splash_title("plan_v1 - Document"));

        let w_excel = WindowInfo {
            id: "6".into(),
            name: "EXCEL".into(),
            exe: r"C:\Program Files\Microsoft Office\root\Office16\EXCEL.EXE".into(),
            title: "paper_tracker - Excel".into(),
            ..Default::default()
        };
        let w_chrome = WindowInfo {
            id: "7".into(),
            name: "chrome".into(),
            exe: r"C:\Program Files\Google\Chrome\Application\chrome.exe".into(),
            title: "arXiv - Google Chrome".into(),
            ..Default::default()
        };
        assert!(window_matches_expected_exe(&w_excel, "excel"));
        assert!(!window_matches_expected_exe(&w_chrome, "excel"));

        assert!(!is_valid_associated_exe_path(
            r"C:\WINDOWS\system32\OpenWith.exe"
        ));
        assert!(!is_valid_associated_exe_path(
            r"C:\Windows\System32\rundll32.exe"
        ));
        assert!(!is_valid_associated_exe_path(""));
        assert!(is_valid_associated_exe_path("notepad.exe"));
        assert!(!is_valid_associated_exe_path(
            r"C:\NonExistent_KV_Dir_12345\MissingApp.exe"
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
