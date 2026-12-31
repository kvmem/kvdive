#![cfg(windows)]

use anyhow::Result;
use base64::Engine;
use kv_core::types::{WindowAction, WindowInfo};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{w, Interface, GUID, PCWSTR, PWSTR, VARIANT};
use windows::Win32::Foundation::{BOOL, FILETIME, HWND, LPARAM, MAX_PATH, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IServiceProvider, CLSCTX_LOCAL_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, GetProcessTimes, OpenProcess,
    QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    VK_MENU,
};
use windows::Win32::UI::Shell::PropertiesSystem::{
    IPropertyStore, SHGetPropertyStoreForWindow, PROPERTYKEY,
};
use windows::Win32::UI::Shell::{
    IFolderView, IPersistFolder2, IShellBrowser, IShellItemArray, IShellWindows, IWebBrowserApp,
    SHGetPathFromIDListW, ShellWindows, SIGDN_FILESYSPATH, SVGIO_SELECTION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, EnumChildWindows, EnumWindows, FindWindowExW,
    GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsChild, IsIconic,
    IsWindowVisible, IsZoomed, PostMessageW, SetForegroundWindow, SetWindowPos, ShowWindow,
    SwitchToThisWindow, ASFW_ANY, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, SWP_NOACTIVATE, SWP_NOZORDER,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, WM_CLOSE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

const PKEY_APPUSERMODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 5,
};

const SID_STOPLEVELBROWSER: GUID = GUID::from_u128(0x4C96BE40_915C_11CF_99D3_00AA004AE837);

pub fn is_overlay_title(title: &str) -> bool {
    let t = title.trim();
    t == "KV-Dive HUD" || t == "KV-Dive HUD WebView" || t == "KV-Dive Halo" || t == "KV-Dive Aura"
}

fn normalized_proc_stem(proc_name: &str) -> String {
    let trimmed = proc_name.trim().trim_matches('"');
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let low = base.to_ascii_lowercase();
    low.strip_suffix(".exe").unwrap_or(&low).to_string()
}

/// Windows touch-keyboard, handwriting canvas, and text-input host ghost windows
/// (`TabTip`, `TextInputHost`, `Shell Handwriting Canvas`, etc.) that must never enter
/// switchable, closeable, or foreground window candidate lists.
pub fn is_system_input_ghost_window(proc_name: &str, title: &str, class_name: &str) -> bool {
    let proc_stem = normalized_proc_stem(proc_name);
    if matches!(
        proc_stem.as_str(),
        "tabtip" | "tabtip32" | "textinputhost" | "inputapp"
    ) {
        return true;
    }

    let trimmed_title = title.trim();
    let title_low = trimmed_title.to_ascii_lowercase();
    if matches!(
        title_low.as_str(),
        "shell handwriting canvas"
            | "windows input experience"
            | "windows 输入体验"
            | "microsoft text input application"
            | "tablet pc input panel"
            | "touch keyboard"
            | "tabtip"
            | "popuphost"
    ) || matches!(trimmed_title, "触摸键盘" | "手写面板")
    {
        return true;
    }

    let class_low = class_name.trim().to_ascii_lowercase();
    class_low.starts_with("iptip_main_window")
        || matches!(
            class_low.as_str(),
            "tabtip"
                | "tabletinputpanel"
                | "shellhandwritingcanvas"
                | "shell_handwriting_canvas"
                | "shell_inputswitchtoplevelwindow"
                | "shell_inputswitchdismissoverlay"
                | "xaml_windowedpopupclass"
        )
}

/// Unified window exclusion predicate applied unconditionally across both
/// `foreground_only=true` and `foreground_only=false` window enumeration paths.
pub(crate) fn should_exclude_window(proc_name: &str, title: &str, class_name: &str) -> bool {
    is_overlay_title(title) || is_system_input_ghost_window(proc_name, title, class_name)
}

/// Returns true if a window (including any UWP hosted process) should be kept in
/// `list_windows_sync` results, regardless of `foreground_only`.
pub(crate) fn should_include_listed_window(
    proc_name: &str,
    uwp_name: Option<&str>,
    title: &str,
    class_name: &str,
    _foreground_only: bool,
) -> bool {
    if should_exclude_window(proc_name, title, class_name) {
        return false;
    }
    if let Some(uwp) = uwp_name {
        if is_system_input_ghost_window(uwp, title, class_name) {
            return false;
        }
    }
    true
}

/// Windows that must never be clicked by desktop overlay grounding (assistant UI only).
pub fn is_protected_overlay_title(title: &str) -> bool {
    let t = title.trim();
    is_overlay_title(t) || t == "KV-Dive" || t.contains("KV-Dive.cmd")
}

/// Windows that must never receive WM_CLOSE (assistant UI + desktop shell).
pub fn is_protected_title(title: &str) -> bool {
    let t = title.trim();
    is_protected_overlay_title(t) || t == "Program Manager"
}

pub fn hwnd_to_id(hwnd: HWND) -> String {
    (hwnd.0 as isize).to_string()
}

pub fn id_to_hwnd(id: &str) -> Option<HWND> {
    let v: isize = id.trim().parse().ok()?;
    if v == 0 {
        None
    } else {
        Some(HWND(v as *mut core::ffi::c_void))
    }
}

pub fn window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize).min(256) + 1];
        let n = GetWindowTextW(hwnd, &mut buf);
        if n <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

pub fn window_class_name(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut buf);
        if n <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

pub fn is_cloaked(hwnd: HWND) -> bool {
    unsafe {
        let mut val: u32 = 0;
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut val as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        hr.is_ok() && val != 0
    }
}

pub fn window_rect_dpi(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut r = RECT::default();
        let ok = GetWindowRect(hwnd, &mut r).is_ok();
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
        if ok {
            Some(r)
        } else {
            None
        }
    }
}

pub fn process_info(pid: u32) -> Option<(String, String, String)> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size)
                .is_ok();
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let times_ok = GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user).is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(h);
        if !ok || !times_ok || size == 0 {
            return None;
        }
        let exe = OsString::from_wide(&buf[..size as usize])
            .to_string_lossy()
            .into_owned();
        let name = Path::new(&exe)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let ticks = ((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64);
        Some((exe, name, ticks.to_string()))
    }
}

fn hosted_child_pid(hwnd: HWND, owner_pid: u32) -> u32 {
    struct Ctx {
        owner: u32,
        found: u32,
    }
    unsafe extern "system" fn cb(child: HWND, lp: LPARAM) -> BOOL {
        let ctx = &mut *(lp.0 as *mut Ctx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(child, Some(&mut pid));
        if pid != 0 && pid != ctx.owner {
            ctx.found = pid;
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut ctx = Ctx {
        owner: owner_pid,
        found: 0,
    };
    unsafe {
        let _ = EnumChildWindows(hwnd, Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.found
}

fn window_app_id(hwnd: HWND) -> Option<String> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        let pv = store.GetValue(&PKEY_APPUSERMODEL_ID).ok()?;
        let s = pv.to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

/// Generic, app-agnostic extraction of an open local file argument from a process's Win32
/// command line (PEB -> RTL_USER_PROCESS_PARAMETERS -> CommandLine, ~0.05ms, zero subprocesses).
#[cfg(target_pointer_width = "64")]
fn process_open_file_path(pid: u32, title: &str) -> Option<String> {
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(
            process_handle: *mut core::ffi::c_void,
            info_class: u32,
            info: *mut core::ffi::c_void,
            info_len: u32,
            ret_len: *mut u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn ReadProcessMemory(
            h_process: *mut core::ffi::c_void,
            base_address: *const core::ffi::c_void,
            buffer: *mut core::ffi::c_void,
            size: usize,
            bytes_read: *mut usize,
        ) -> i32;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid).ok()?;
        let res = (|| -> Option<String> {
            let mut pbi = [0usize; 6];
            let mut ret_len = 0u32;
            let status = NtQueryInformationProcess(
                h.0,
                0, // ProcessBasicInformation
                pbi.as_mut_ptr() as *mut core::ffi::c_void,
                std::mem::size_of_val(&pbi) as u32,
                &mut ret_len,
            );
            if status != 0 || pbi[1] == 0 {
                return None;
            }
            let peb_addr = pbi[1];
            let mut proc_params = 0usize;
            let mut nread = 0usize;
            if ReadProcessMemory(
                h.0,
                (peb_addr + 0x20) as *const core::ffi::c_void,
                &mut proc_params as *mut usize as *mut core::ffi::c_void,
                std::mem::size_of::<usize>(),
                &mut nread,
            ) == 0
                || proc_params == 0
            {
                return None;
            }
            #[repr(C)]
            struct UnicodeString {
                length: u16,
                max_length: u16,
                _pad: u32,
                buffer: usize,
            }
            let mut cmd_us = UnicodeString {
                length: 0,
                max_length: 0,
                _pad: 0,
                buffer: 0,
            };
            if ReadProcessMemory(
                h.0,
                (proc_params + 0x70) as *const core::ffi::c_void,
                &mut cmd_us as *mut UnicodeString as *mut core::ffi::c_void,
                std::mem::size_of::<UnicodeString>(),
                &mut nread,
            ) == 0
                || cmd_us.length == 0
                || cmd_us.buffer == 0
            {
                return None;
            }
            let byte_len = (cmd_us.length as usize).min(4096);
            let u16_len = byte_len / 2;
            let mut buf = vec![0u16; u16_len];
            if ReadProcessMemory(
                h.0,
                cmd_us.buffer as *const core::ffi::c_void,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                u16_len * 2,
                &mut nread,
            ) == 0
            {
                return None;
            }
            let cmdline = String::from_utf16_lossy(&buf);
            extract_existing_file_arg_for_title(&cmdline, title)
        })();
        let _ = windows::Win32::Foundation::CloseHandle(h);
        res
    }
}

#[cfg(not(target_pointer_width = "64"))]
fn process_open_file_path(_pid: u32, _title: &str) -> Option<String> {
    None
}

fn title_matches_win_file(title: &str, path: &Path) -> bool {
    let t_low = title.to_lowercase();
    if let Some(fname) = path.file_name().and_then(|s| s.to_str()) {
        if fname.chars().count() >= 2 && t_low.contains(&fname.to_lowercase()) {
            return true;
        }
    }
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        if stem.chars().count() >= 2 && t_low.contains(&stem.to_lowercase()) {
            return true;
        }
    }
    false
}

fn extract_existing_file_arg_for_title(cmdline: &str, title: &str) -> Option<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in cmdline.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    let mut candidates = Vec::new();
    for raw in args.into_iter().skip(1) {
        let trimmed = raw.trim().trim_matches('"');
        if trimmed.len() >= 4
            && trimmed.as_bytes()[1] == b':'
            && (trimmed.as_bytes()[2] == b'\\' || trimmed.as_bytes()[2] == b'/')
        {
            let p = Path::new(trimmed);
            if p.is_file() {
                candidates.push(trimmed.to_string());
            }
        }
    }
    if !title.is_empty() {
        return candidates
            .into_iter()
            .rev()
            .find(|s| title_matches_win_file(title, Path::new(s)));
    }
    candidates.pop()
}

struct ShellComQuery {
    hwnd_raw: isize,
    reply: mpsc::SyncSender<(Option<String>, Vec<String>)>,
}

struct ShellComLane {
    tx: Sender<ShellComQuery>,
    busy: Arc<AtomicBool>,
}

struct ShellCacheEntry {
    hwnd_raw: isize,
    title: String,
    at: Instant,
    folder: Option<String>,
    selected_files: Vec<String>,
}

static SHELL_COM_LANE: OnceLock<ShellComLane> = OnceLock::new();
static EXPLORER_FOLDER_CACHE: OnceLock<Mutex<Option<ShellCacheEntry>>> = OnceLock::new();

fn shell_com_lane() -> &'static ShellComLane {
    SHELL_COM_LANE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ShellComQuery>();
        let busy = Arc::new(AtomicBool::new(false));
        let busy_bg = busy.clone();
        std::thread::Builder::new()
            .name("kv-shell-com".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                }
                while let Ok(q) = rx.recv() {
                    busy_bg.store(true, Ordering::Release);
                    let res = explorer_folder_and_selection_raw(HWND(
                        q.hwnd_raw as *mut core::ffi::c_void,
                    ));
                    busy_bg.store(false, Ordering::Release);
                    let _ = q.reply.send(res);
                }
            })
            .expect("spawn kv-shell-com worker");
        ShellComLane { tx, busy }
    })
}

/// Bounded-latency, short-TTL cached Explorer folder + selection query.
/// Prevents out-of-process `ShellWindows` COM RPC stalls (5-12s during modal popups or folder
/// transitions) from freezing repeated `list_windows` / `click_point` calls, while refreshing
/// immediately whenever the Explorer window HWND or title changes.
fn explorer_folder_and_selection_cached(
    target_hwnd: HWND,
    title: &str,
) -> (Option<String>, Vec<String>) {
    let hwnd_raw = target_hwnd.0 as isize;
    let cache = EXPLORER_FOLDER_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some(ref entry) = *guard {
            if entry.hwnd_raw == hwnd_raw
                && entry.title == title
                && entry.at.elapsed() <= Duration::from_millis(1500)
            {
                return (entry.folder.clone(), entry.selected_files.clone());
            }
        }
    }

    let lane = shell_com_lane();
    if lane.busy.load(Ordering::Acquire) {
        if let Ok(guard) = cache.lock() {
            if let Some(ref entry) = *guard {
                if entry.hwnd_raw == hwnd_raw && entry.title == title {
                    return (entry.folder.clone(), entry.selected_files.clone());
                }
            }
        }
        return (None, Vec::new());
    }

    let (rtx, rrx) = mpsc::sync_channel(1);
    if lane.tx.send(ShellComQuery { hwnd_raw, reply: rtx }).is_err() {
        return (None, Vec::new());
    }
    match rrx.recv_timeout(Duration::from_millis(350)) {
        Ok((folder, selected_files)) => {
            if let Ok(mut guard) = cache.lock() {
                *guard = Some(ShellCacheEntry {
                    hwnd_raw,
                    title: title.to_string(),
                    at: Instant::now(),
                    folder: folder.clone(),
                    selected_files: selected_files.clone(),
                });
            }
            (folder, selected_files)
        }
        Err(_) => (None, Vec::new()),
    }
}

/// Query active Explorer folder path AND selected file/folder paths via ShellWindows COM
/// without spawning PowerShell. On Windows 11 tabbed File Explorer, all tabs share the same
/// top-level `CabinetWClass` HWND, so we match `IShellBrowser::GetWindow()` against the
/// active `ShellTabWindowClass` child window (first in Z-order) rather than always returning Tab 1.
fn explorer_folder_and_selection_raw(target_hwnd: HWND) -> (Option<String>, Vec<String>) {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = hr.is_ok();
        let active_tab_hwnd = FindWindowExW(
            target_hwnd,
            HWND::default(),
            w!("ShellTabWindowClass"),
            PCWSTR::null(),
        )
        .ok()
        .filter(|h| !h.0.is_null());
        let res = (|| -> Option<(Option<String>, Vec<String>)> {
            let sw: IShellWindows =
                CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER).ok()?;
            let count = sw.Count().ok()?;
            let mut fallback: Option<(Option<String>, Vec<String>)> = None;
            for i in 0..count {
                let idx = VARIANT::from(i);
                let Ok(disp) = sw.Item(&idx) else { continue };
                let Ok(wb) = disp.cast::<IWebBrowserApp>() else {
                    continue;
                };
                let Ok(h) = wb.HWND() else { continue };
                if h.0 != target_hwnd.0 as isize {
                    continue;
                }
                let Ok(sp) = wb.cast::<IServiceProvider>() else {
                    continue;
                };
                let Ok(browser) = sp.QueryService::<IShellBrowser>(&SID_STOPLEVELBROWSER) else {
                    continue;
                };
                let is_active_tab = match active_tab_hwnd {
                    Some(tab_h) => browser.GetWindow().map(|bh| bh == tab_h).unwrap_or(false),
                    None => true,
                };
                if !is_active_tab && fallback.is_some() {
                    continue;
                }
                let Ok(view) = browser.QueryActiveShellView() else {
                    continue;
                };
                let Ok(fview) = view.cast::<IFolderView>() else {
                    continue;
                };
                let folder = fview.GetFolder::<IPersistFolder2>().ok().and_then(|pf| {
                    let pidl = pf.GetCurFolder().ok()?;
                    let mut buf = [0u16; MAX_PATH as usize];
                    let ok = SHGetPathFromIDListW(pidl, &mut buf).as_bool();
                    windows::Win32::System::Com::CoTaskMemFree(Some(pidl as *const _));
                    if ok {
                        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                        let path = String::from_utf16_lossy(&buf[..end]);
                        if path.len() >= 3 && path.as_bytes()[1] == b':' {
                            return Some(path);
                        }
                    }
                    None
                });
                let mut selected_files = Vec::new();
                if let Ok(arr) = fview.Items::<IShellItemArray>(SVGIO_SELECTION) {
                    if let Ok(sel_count) = arr.GetCount() {
                        for j in 0..sel_count.min(8) {
                            if let Ok(item) = arr.GetItemAt(j) {
                                if let Ok(pw) = item.GetDisplayName(SIGDN_FILESYSPATH) {
                                    if !pw.is_null() {
                                        if let Ok(p) = pw.to_string() {
                                            if (p.len() >= 3 && p.as_bytes()[1] == b':')
                                                || p.starts_with("\\\\")
                                            {
                                                selected_files.push(p);
                                            }
                                        }
                                        windows::Win32::System::Com::CoTaskMemFree(Some(
                                            pw.0 as *const _,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                if is_active_tab {
                    return Some((folder, selected_files));
                }
                if fallback.is_none() {
                    fallback = Some((folder, selected_files));
                }
            }
            fallback
        })();
        if need_uninit {
            CoUninitialize();
        }
        res.unwrap_or((None, Vec::new()))
    }
}

pub fn sample_window_luma_grid(hwnd: HWND, gw: i32, gh: i32) -> Option<String> {
    let [l, t, r, b] = crate::capture_win::clamped_window_rect(hwnd)
        .or_else(|| window_rect_dpi(hwnd).map(|rc| [rc.left, rc.top, rc.right, rc.bottom]))?;
    let w = r - l;
    let h = b - t;
    if w < 8 || h < 8 {
        return None;
    }
    let luma = crate::capture_win::sample_region_luma(l, t, w, h, gw, gh)?;
    Some(base64::engine::general_purpose::STANDARD.encode(luma))
}

/// Keep titled visible windows and untitled interactive modal dialogs (e.g. Electron/Qt/Office
/// unsaved-changes alerts and Windows XAML foreground app-chooser/flyout modals that set
/// `WS_EX_TOOLWINDOW` only to stay off the taskbar), while filtering non-activating floating
/// tool/overlay bars (`WS_EX_NOACTIVATE`), background toolwindows, and tiny helper popups.
pub(crate) fn should_keep_top_level_window(
    title_empty: bool,
    is_fg: bool,
    has_owner: bool,
    is_toolwindow: bool,
    is_noactivate: bool,
    width: i32,
    height: i32,
) -> bool {
    if !title_empty {
        return true;
    }
    if is_noactivate {
        return false;
    }
    if is_toolwindow {
        return is_fg && width >= 180 && height >= 120;
    }
    (is_fg || has_owner) && width >= 120 && height >= 60
}

pub fn enum_visible_hwnds() -> Vec<HWND> {
    struct EnumState {
        fg: HWND,
        out: Vec<HWND>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd).as_bool() && !is_cloaked(hwnd) {
            let state = &mut *(lp.0 as *mut EnumState);
            let title_empty = GetWindowTextLengthW(hwnd) <= 0;
            let title = if title_empty {
                String::new()
            } else {
                window_title(hwnd)
            };
            let class_name = window_class_name(hwnd);
            let keep = if should_exclude_window("", &title, &class_name) {
                false
            } else if !title_empty {
                true
            } else {
                let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                let is_toolwindow = (ex & WS_EX_TOOLWINDOW.0) != 0;
                let is_noactivate = (ex & WS_EX_NOACTIVATE.0) != 0;
                let has_owner = GetWindow(hwnd, GW_OWNER)
                    .map(|h| !h.0.is_null())
                    .unwrap_or(false);
                let (w, h) = window_rect_dpi(hwnd)
                    .map(|r| (r.right - r.left, r.bottom - r.top))
                    .unwrap_or((0, 0));
                should_keep_top_level_window(
                    true,
                    hwnd == state.fg,
                    has_owner,
                    is_toolwindow,
                    is_noactivate,
                    w,
                    h,
                )
            };
            if keep {
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let is_ghost_proc = pid != 0
                    && process_info(pid)
                        .map(|(_, pname, _)| {
                            is_system_input_ghost_window(&pname, &title, &class_name)
                        })
                        .unwrap_or(false);
                if !is_ghost_proc {
                    state.out.push(hwnd);
                }
            }
        }
        BOOL(1)
    }
    let mut state = EnumState {
        fg: unsafe { GetForegroundWindow() },
        out: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut state as *mut EnumState as isize));
    }
    state.out
}

pub fn list_windows_sync(
    foreground_only: bool,
    with_frame: bool,
    focused_control: Option<(u32, String)>,
) -> Vec<WindowInfo> {
    let fg = unsafe { GetForegroundWindow() };
    let handles = if foreground_only {
        if fg.0.is_null() {
            vec![]
        } else {
            vec![fg]
        }
    } else {
        enum_visible_hwnds()
    };

    let self_elevated = crate::win_system::is_current_process_elevated();
    let mut rows = Vec::with_capacity(handles.len());
    for h in handles {
        let title = window_title(h);
        let class_name = window_class_name(h);
        if should_exclude_window("", &title, &class_name) {
            continue;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(h, Some(&mut pid));
        }
        if pid == 0 {
            continue;
        }
        let Some((exe, name, start)) = process_info(pid) else {
            continue;
        };
        if should_exclude_window(&name, &title, &class_name) {
            continue;
        }
        let uwp = if name.eq_ignore_ascii_case("ApplicationFrameHost") {
            let cpid = hosted_child_pid(h, pid);
            if cpid != 0 {
                process_info(cpid).map(|(_, cname, _)| cname)
            } else {
                None
            }
        } else {
            None
        };
        if !should_include_listed_window(
            &name,
            uwp.as_deref(),
            &title,
            &class_name,
            foreground_only,
        ) {
            continue;
        }
        let active = h == fg;
        let min = unsafe { IsIconic(h).as_bool() };
        let bounds = crate::capture_win::clamped_window_rect(h)
            .or_else(|| window_rect_dpi(h).map(|r| [r.left, r.top, r.right, r.bottom]))
            .map(|r| format!("{},{},{},{}", r[0], r[1], r[2], r[3]));
        let app_id = window_app_id(h);
        let (folder, selected_files) =
            if !foreground_only && active && name.eq_ignore_ascii_case("explorer") {
                let (com_folder, sel) = explorer_folder_and_selection_cached(h, &title);
                let resolved_folder = com_folder.or_else(|| {
                    let cand = title.split(" - ").next().unwrap_or("").trim();
                    if cand.len() >= 3 && cand.as_bytes()[1] == b':' && Path::new(cand).is_dir() {
                        Some(cand.to_string())
                    } else {
                        None
                    }
                });
                (resolved_folder, sel)
            } else {
                (None, Vec::new())
            };
        let doc_path = if !foreground_only && !min && !name.eq_ignore_ascii_case("explorer") {
            process_open_file_path(pid, &title)
        } else {
            None
        };
        let elevated = !self_elevated && crate::win_system::is_pid_elevated(pid);
        let control = focused_control
            .as_ref()
            .filter(|(fpid, _)| *fpid == pid)
            .map(|(_, c)| c.clone());
        let frame = if foreground_only && with_frame {
            sample_window_luma_grid(h, 48, 32)
        } else {
            None
        };
        let clip_seq = if foreground_only && with_frame {
            Some(unsafe { GetClipboardSequenceNumber() })
        } else {
            None
        };

        rows.push(WindowInfo {
            id: hwnd_to_id(h),
            pid,
            start,
            exe,
            name,
            uwp,
            app_id,
            title,
            active,
            min,
            bounds,
            control,
            folder,
            doc_path,
            selected_files,
            elevated,
            frame,
            clip_seq,
            ..Default::default()
        });
    }
    rows
}

unsafe fn is_hwnd_foreground(hwnd: HWND) -> bool {
    let fg = GetForegroundWindow();
    fg == hwnd || (!fg.0.is_null() && IsChild(hwnd, fg).as_bool())
}

pub fn bring_to_front(hwnd: HWND) -> bool {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        if is_hwnd_foreground(hwnd) {
            return true;
        }
        let cur = GetCurrentThreadId();
        let fg = GetForegroundWindow();
        let fg_tid = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let target_tid = GetWindowThreadProcessId(hwnd, None);
        // Windows 11 UWP ApplicationFrameHost hosts its active UI inside a child CoreWindow
        // owned by the app process (e.g. CalculatorApp.exe) on a separate thread.
        let core_child = FindWindowExW(
            hwnd,
            HWND::default(),
            w!("Windows.UI.Core.CoreWindow"),
            PCWSTR::null(),
        )
        .ok()
        .filter(|h| !h.0.is_null());
        let core_tid = core_child
            .map(|ch| GetWindowThreadProcessId(ch, None))
            .unwrap_or(0);
        let a1 = fg_tid != 0 && fg_tid != cur && AttachThreadInput(cur, fg_tid, true).as_bool();
        let a2 = target_tid != 0
            && target_tid != cur
            && target_tid != fg_tid
            && AttachThreadInput(cur, target_tid, true).as_bool();
        let a3 = core_tid != 0
            && core_tid != cur
            && core_tid != fg_tid
            && core_tid != target_tid
            && AttachThreadInput(cur, core_tid, true).as_bool();
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if a3 {
            let _ = AttachThreadInput(cur, core_tid, false);
        }
        if a2 {
            let _ = AttachThreadInput(cur, target_tid, false);
        }
        if a1 {
            let _ = AttachThreadInput(cur, fg_tid, false);
        }
        if is_hwnd_foreground(hwnd) {
            return true;
        }
        // Fallback for Windows 11 UWP ApplicationFrameHost / ForegroundLockTimeout:
        // a benign Alt key-up unlocks foreground handoff without activating any app menu.
        let unlock = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_MENU,
                    dwFlags: KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP,
                    dwExtraInfo: crate::KVDIVE_INPUT_EXTRA_INFO,
                    ..Default::default()
                },
            },
        };
        let _ = SendInput(&[unlock], std::mem::size_of::<INPUT>() as i32);
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        SwitchToThisWindow(hwnd, true);
        std::thread::sleep(std::time::Duration::from_millis(30));
        is_hwnd_foreground(hwnd)
    }
}

fn fit_small(hwnd: HWND, owner_pid: u32) {
    unsafe {
        if GetForegroundWindow() != hwnd
            || IsIconic(hwnd).as_bool()
            || IsZoomed(hwnd).as_bool()
            || GetWindow(hwnd, GW_OWNER)
                .map(|w| !w.0.is_null())
                .unwrap_or(false)
        {
            return;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        if (style & 0x50000) != 0x50000 {
            return;
        }
        let prev = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut r = RECT::default();
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if GetWindowRect(hwnd, &mut r).is_ok() && GetMonitorInfoW(mon, &mut info).as_bool() {
            let a = info.rcWork;
            let width = a.right - a.left;
            let height = a.bottom - a.top;
            let mut w = r.right - r.left;
            let mut h = r.bottom - r.top;
            if width > 0
                && height > 0
                && w > 0
                && h > 0
                && !((w as f64) >= width as f64 * 0.70 && (h as f64) >= height as f64 * 0.65)
            {
                w = w.max((width as f64 * 0.86).round() as i32);
                h = h.max((height as f64 * 0.88).round() as i32);
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == owner_pid && GetForegroundWindow() == hwnd {
                    let _ = SetWindowPos(
                        hwnd,
                        HWND::default(),
                        a.left + (width - w) / 2,
                        a.top + (height - h) / 2,
                        w,
                        h,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }
        if !prev.is_invalid() {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
    }
}

pub fn window_action_sync(target: &WindowInfo, action: WindowAction) -> Result<bool> {
    let Some(hwnd) = id_to_hwnd(&target.id) else {
        return Ok(false);
    };
    let title = window_title(hwnd);
    let class_name = window_class_name(hwnd);
    if should_exclude_window("", &title, &class_name) {
        return Ok(false);
    }
    let mut actual_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut actual_pid));
    }
    if actual_pid == 0 || actual_pid != target.pid {
        return Ok(false);
    }
    let Some((exe, proc_name, start)) = process_info(actual_pid) else {
        return Ok(false);
    };
    if should_exclude_window(&proc_name, &title, &class_name) {
        return Ok(false);
    }
    if !target.start.is_empty() && start != target.start {
        return Ok(false);
    }

    match action {
        WindowAction::Focus => {
            if !bring_to_front(hwnd) {
                std::thread::sleep(std::time::Duration::from_millis(80));
                let _ = bring_to_front(hwnd);
            }
            Ok(unsafe { is_hwnd_foreground(hwnd) })
        }
        WindowAction::Fit => {
            fit_small(hwnd, actual_pid);
            Ok(true)
        }
        WindowAction::Minimize => {
            unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
            Ok(true)
        }
        WindowAction::Maximize => {
            unsafe {
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
            }
            Ok(true)
        }
        WindowAction::Restore => {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            if !bring_to_front(hwnd) {
                std::thread::sleep(std::time::Duration::from_millis(80));
                let _ = bring_to_front(hwnd);
            }
            Ok(true)
        }
        WindowAction::Close => {
            if is_protected_title(&title) {
                return Ok(false);
            }
            unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            Ok(true)
        }
        WindowAction::CloseAll => {
            if is_protected_title(&title) {
                return Ok(false);
            }
            for h in enum_visible_hwnds() {
                let t = window_title(h);
                if is_protected_title(&t) {
                    continue;
                }
                let mut hp = 0u32;
                unsafe {
                    GetWindowThreadProcessId(h, Some(&mut hp));
                }
                if let Some((hexe, _, _)) = process_info(hp) {
                    if hexe.eq_ignore_ascii_case(&exe) {
                        unsafe {
                            let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                    }
                }
            }
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_system_input_ghost_window, should_exclude_window, should_include_listed_window,
        should_keep_top_level_window,
    };

    #[test]
    fn untitled_modal_dialog_filter_keeps_active_or_owned_modals_and_drops_tool_overlays() {
        // Normal titled window is always kept
        assert!(should_keep_top_level_window(
            false, false, false, false, false, 800, 600
        ));
        // Untitled foreground or owned modal confirmation dialog (>= 120x60) is kept
        assert!(should_keep_top_level_window(
            true, true, false, false, false, 420, 180
        ));
        assert!(should_keep_top_level_window(
            true, false, true, false, false, 360, 140
        ));
        // Active foreground interactive XAML chooser modal (`WS_EX_TOOLWINDOW`, NOT `WS_EX_NOACTIVATE`) is kept
        assert!(should_keep_top_level_window(
            true, true, false, true, false, 460, 520
        ));
        // Non-activating floating overlay bar (`WS_EX_NOACTIVATE`) is dropped even when foreground
        assert!(!should_keep_top_level_window(
            true, true, true, true, true, 400, 160
        ));
        // Background toolwindow (`!is_fg && WS_EX_TOOLWINDOW`) is dropped
        assert!(!should_keep_top_level_window(
            true, false, true, true, false, 400, 160
        ));
        // Tiny untitled helper popup (< 120x60) or unowned background window is dropped
        assert!(!should_keep_top_level_window(
            true, true, false, false, false, 80, 40
        ));
        assert!(!should_keep_top_level_window(
            true, false, false, false, false, 400, 200
        ));
    }

    #[test]
    fn excludes_tabtip_textinputhost_and_shell_handwriting_regardless_of_foreground_only() {
        let ghosts = [
            // TabTip variants (process stem, .exe, full path, IPTip_Main_Window class)
            ("TabTip", None, "", ""),
            ("TabTip.exe", None, "TabTip", "IPTip_Main_Window"),
            (
                r"C:\Program Files\Common Files\microsoft shared\ink\TabTip.exe",
                None,
                "",
                "",
            ),
            ("explorer", None, "", "IPTip_Main_Window"),
            ("explorer", None, "", "IPTip_Main_Window_Minimal"),
            // TextInputHost / Windows Input Experience (direct & UWP hosted)
            (
                "TextInputHost",
                None,
                "Windows Input Experience",
                "Windows.UI.Core.CoreWindow",
            ),
            ("TextInputHost.exe", None, "", ""),
            (
                "ApplicationFrameHost",
                Some("TextInputHost"),
                "Windows Input Experience",
                "ApplicationFrameWindow",
            ),
            ("explorer", None, "Windows Input Experience", ""),
            // Shell Handwriting Canvas (even when hosted by explorer or another shell host)
            (
                "explorer",
                None,
                "Shell Handwriting Canvas",
                "Windows.UI.Core.CoreWindow",
            ),
            ("", None, "  shell handwriting canvas  ", ""),
            ("explorer", None, "", "ShellHandwritingCanvas"),
            // Touch keyboard / InputApp equivalents
            ("InputApp", None, "Microsoft Text Input Application", ""),
            ("explorer", None, "触摸键盘", ""),
        ];

        for (proc_name, uwp, title, class_name) in ghosts {
            for foreground_only in [false, true] {
                assert!(
                    !should_include_listed_window(
                        proc_name,
                        uwp,
                        title,
                        class_name,
                        foreground_only
                    ),
                    "ghost window must be excluded (foreground_only={foreground_only}): proc={proc_name:?} uwp={uwp:?} title={title:?} class={class_name:?}"
                );
            }
        }

        // KV-Dive overlays are also excluded unconditionally for both modes
        for overlay in ["KV-Dive HUD", "KV-Dive Halo", "KV-Dive Aura"] {
            assert!(should_exclude_window(
                "kv-dive",
                overlay,
                "Chrome_WidgetWin_1"
            ));
            assert!(!should_include_listed_window(
                "kv-dive",
                None,
                overlay,
                "Chrome_WidgetWin_1",
                false
            ));
            assert!(!should_include_listed_window(
                "kv-dive",
                None,
                overlay,
                "Chrome_WidgetWin_1",
                true
            ));
        }
    }

    #[test]
    fn normal_user_windows_are_not_falsely_excluded() {
        let normal_windows = [
            (
                "chrome",
                None,
                "TabTip documentation - Google Chrome",
                "Chrome_WidgetWin_1",
            ),
            (
                "msedge",
                None,
                "Windows Input Experience issue - Microsoft Edge",
                "Chrome_WidgetWin_1",
            ),
            ("mspaint", None, "无标题 - 画图", "MSPaintApp"),
            (
                "ApplicationFrameHost",
                Some("mspaint"),
                "画图",
                "ApplicationFrameWindow",
            ),
            ("Notepad", None, "notes.txt - 记事本", "Notepad"),
            ("vlc", None, "demo.mp4 - VLC media player", "Qt5QWindowIcon"),
            (
                "PotPlayerMini64",
                None,
                "video.mkv - PotPlayer",
                "PotPlayer64",
            ),
            (
                "explorer",
                None,
                "KVMem-Lab - 文件资源管理器",
                "CabinetWClass",
            ),
            (
                "ApplicationFrameHost",
                Some("CalculatorApp"),
                "计算器",
                "ApplicationFrameWindow",
            ),
        ];

        for (proc_name, uwp, title, class_name) in normal_windows {
            assert!(
                !is_system_input_ghost_window(proc_name, title, class_name),
                "normal window falsely flagged as ghost: proc={proc_name:?} title={title:?} class={class_name:?}"
            );
            for foreground_only in [false, true] {
                assert!(
                    should_include_listed_window(
                        proc_name,
                        uwp,
                        title,
                        class_name,
                        foreground_only
                    ),
                    "normal window falsely excluded (foreground_only={foreground_only}): proc={proc_name:?} title={title:?}"
                );
            }
        }

        // WinUI 3 floating PopupHost overlays (e.g., Notepad flyout/menu host) must be excluded.
        assert!(is_system_input_ghost_window(
            "Notepad",
            "PopupHost",
            "Xaml_WindowedPopupClass"
        ));
        assert!(!should_include_listed_window(
            "Notepad",
            None,
            "PopupHost",
            "Xaml_WindowedPopupClass",
            false
        ));
    }
}
