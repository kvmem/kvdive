#![cfg(windows)]

use crate::windows_win::{bring_to_front, id_to_hwnd, list_windows_sync};
use anyhow::Result;
use kv_core::types::{AppEntry, WindowInfo};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, IEnumShellItems, IShellItem, SHCreateItemFromParsingName, ShellExecuteW,
    SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

fn enumerate_apps_folder() -> Vec<(String, String)> {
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
    0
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

    // 1. Check already-running windows first
    let before = list_windows_sync(false, false, None);
    let mut best_run: Option<(i32, WindowInfo)> = None;
    for w in &before {
        if w.is_self_window() {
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
            std::thread::sleep(Duration::from_millis(120));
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
