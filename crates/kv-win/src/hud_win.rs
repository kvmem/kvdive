#![cfg(windows)]

use crate::hud_render::{state_accent, Canvas, Rgba};
use kv_core::types::{
    ActivityEvent, ActivityKind, ConfirmDecision, ConfirmRequest, HaloStyle, HaloTarget, HudEvent,
    WorkerHudStatus,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    BOOL, COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
    DrawTextW, GetDC, GetDeviceCaps, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
    HBITMAP, HDC, HFONT, LOGPIXELSX, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_NOREPEAT, MOD_SHIFT,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowLongW, GetWindowRect, KillTimer, PostMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, SetTimer, SetWindowDisplayAffinity,
    SetWindowLongW, SetWindowsHookExW, ShowWindow, SystemParametersInfoW, TrackPopupMenuEx,
    TranslateMessage, UnhookWindowsHookEx, UpdateLayeredWindow, GWL_EXSTYLE, HHOOK, HICON,
    HTCLIENT, HTTRANSPARENT, ICONINFO, KBDLLHOOKSTRUCT, MA_NOACTIVATE, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MSG, MSLLHOOKSTRUCT, SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA,
    SW_HIDE, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_APP, WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_NULL,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const WM_HUD_UPDATE: u32 = WM_APP + 1;
const WM_HUD_QUIT: u32 = WM_APP + 2;
const WM_PHYSICAL_INPUT: u32 = WM_APP + 3;
const WM_HALO_TRIGGER: u32 = WM_APP + 4;
const WM_HALO_CLEAR: u32 = WM_APP + 5;
const WM_DOUBLE_ESC: u32 = WM_APP + 6;
const WM_CONFIRM_START: u32 = WM_APP + 7;
const WM_TRAY_ICON: u32 = WM_APP + 8;
const WM_HUD_BALLOON: u32 = WM_APP + 9;

const WM_POWERBROADCAST_MSG: u32 = 0x0218;
const PBT_APMRESUMESUSPEND_CODE: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC_CODE: usize = 0x0012;

const TRAY_UID: u32 = 1;
const MENU_MUTE: u32 = 1001;
const MENU_STOP: u32 = 1002;
const MENU_CANCEL_WORKER: u32 = 1003;
const MENU_TOGGLE_HUD: u32 = 1004;
const MENU_OPEN_WORKSPACE: u32 = 1005;
const MENU_QUIT: u32 = 1006;

const TIMER_ANIM: usize = 101;
const ANIM_INTERVAL_MS: u32 = 33; // ~30 FPS smooth breathing & ripple animation
const HALO_DURATION_MS: f32 = 760.0;
const PREVIEW_DURATION_MS: f32 = 650.0;
const DOUBLE_ESC_WINDOW_MS: u64 = 450;
const COLLAPSE_AFTER_DONE_SECS: u64 = 7;

const VK_ESCAPE_CODE: u32 = 0x1B;

const HK_STOP: i32 = 1;
const HK_MUTE: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudSignal {
    Stop,
    Mute,
    Takeover,
    CancelWorkers,
    OpenWorkspace,
    PowerResume,
    Quit,
}

#[derive(Clone)]
struct StepRow {
    kind: ActivityKind,
    elapsed_ms: u64,
    summary: String,
    done: bool,
}

#[derive(Clone)]
struct HudVisualState {
    state: String,
    label: String,
    detail: String,
    prompt: String,
    reply: String,
    turn_started: Option<Instant>,
    final_elapsed_ms: Option<u64>,
    finished_at: Option<Instant>,
    steps: VecDeque<StepRow>,
    worker: Option<WorkerHudStatus>,
    user_hidden: bool,
    headless: bool,
    border_alpha: f32,
}

impl Default for HudVisualState {
    fn default() -> Self {
        Self {
            state: "ready".into(),
            label: "KV-Dive 就绪".into(),
            detail: "等待语音指令…".into(),
            prompt: String::new(),
            reply: String::new(),
            turn_started: None,
            final_elapsed_ms: None,
            finished_at: None,
            steps: VecDeque::new(),
            worker: None,
            user_hidden: false,
            headless: false,
            border_alpha: 0.0,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct HudActionRects {
    worker_cancel: [i32; 4],
    worker_cancel_valid: bool,
}

#[derive(Clone)]
struct HaloAnimState {
    target: HaloTarget,
    started_at: Instant,
}

#[derive(Clone)]
struct ConfirmOverlayView {
    action_label: String,
    detail: String,
    deadline: Instant,
}

struct PendingConfirm {
    view: ConfirmOverlayView,
    reply: Option<oneshot::Sender<ConfirmDecision>>,
}

#[derive(Clone, Copy, Default)]
struct ConfirmButtonRects {
    confirm: [i32; 4],
    cancel: [i32; 4],
    stop: [i32; 4],
    win_origin: [i32; 2],
    valid: bool,
}

struct HudRuntimeWindows {
    hud: HWND,
    halo: HWND,
    edges: [HWND; 4],
    edges_visible: bool,
    halo_visible: bool,
    interactive: bool,
    anim_running: bool,
    tray_added: bool,
    tray_icon: Option<HICON>,
    tray_sig: String,
    boot_at: Instant,
}

static GLOBAL_HUD_HWND: OnceLock<Mutex<isize>> = OnceLock::new();
static GLOBAL_HUD_STATE: OnceLock<Mutex<HudVisualState>> = OnceLock::new();
static GLOBAL_HALO_STATE: OnceLock<Mutex<Option<HaloAnimState>>> = OnceLock::new();
static GLOBAL_CONFIRM_STATE: OnceLock<Mutex<Option<PendingConfirm>>> = OnceLock::new();
static GLOBAL_CONFIRM_RECTS: OnceLock<Mutex<ConfirmButtonRects>> = OnceLock::new();
static GLOBAL_ACTION_RECTS: OnceLock<Mutex<HudActionRects>> = OnceLock::new();
static GLOBAL_BALLOON: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();
static GLOBAL_SIGNAL_TX: OnceLock<Mutex<Option<UnboundedSender<HudSignal>>>> = OnceLock::new();
static GLOBAL_WINDOWS: OnceLock<Mutex<Option<HudRuntimeWindows>>> = OnceLock::new();
static HOOK_BOOT_TIME: OnceLock<Instant> = OnceLock::new();
static LAST_ESC_MS: AtomicU64 = AtomicU64::new(0);
static TAKEOVER_ENABLED: AtomicBool = AtomicBool::new(false);
static CONFIRM_ACTIVE: AtomicBool = AtomicBool::new(false);

unsafe impl Send for HudRuntimeWindows {}

fn lock_action_rects() -> std::sync::MutexGuard<'static, HudActionRects> {
    GLOBAL_ACTION_RECTS
        .get_or_init(|| Mutex::new(HudActionRects::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn lock_balloon() -> std::sync::MutexGuard<'static, Option<(String, String)>> {
    GLOBAL_BALLOON
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn emit_hud_signal(sig: HudSignal) {
    if let Some(tx) = GLOBAL_SIGNAL_TX
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|g| g.clone())
    {
        let _ = tx.send(sig);
    }
}

fn write_wide_buf(dst: &mut [u16], text: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max_len = dst.len() - 1;
    for (slot, unit) in dst.iter_mut().take(max_len).zip(text.encode_utf16()) {
        *slot = unit;
    }
}

unsafe fn create_tray_hicon(accent: Rgba, worker_active: bool) -> Option<HICON> {
    const SZ: i32 = 32;
    let mut canvas = Canvas::new(SZ, SZ);
    canvas.draw_tray_badge(accent, worker_active);

    let screen_dc = GetDC(HWND::default());
    if screen_dc.is_invalid() {
        return None;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SZ,
            biHeight: -SZ,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr: *mut core::ffi::c_void = core::ptr::null_mut();
    let Ok(color_bmp) = CreateDIBSection(
        screen_dc,
        &bmi,
        DIB_RGB_COLORS,
        &mut ptr,
        HANDLE::default(),
        0,
    ) else {
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return None;
    };
    let _ = ReleaseDC(HWND::default(), screen_dc);
    if ptr.is_null() {
        let _ = DeleteObject(color_bmp);
        return None;
    }
    std::ptr::copy_nonoverlapping(canvas.pixels.as_ptr(), ptr as *mut u32, (SZ * SZ) as usize);
    let mask_bmp = CreateBitmap(SZ, SZ, 1, 1, None);
    let info = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let hicon = CreateIconIndirect(&info).ok();
    let _ = DeleteObject(color_bmp);
    if !mask_bmp.is_invalid() {
        let _ = DeleteObject(mask_bmp);
    }
    hicon
}

unsafe fn sync_tray_icon(hwnd: HWND, wins: &mut HudRuntimeWindows, st: &HudVisualState) {
    if st.headless {
        return;
    }
    let worker_active = st.worker.is_some();
    let tip = if let Some(ref w) = st.worker {
        let yield_tag = if w.yielded_for_fg {
            " · 让路中"
        } else {
            ""
        };
        format!(
            "KV-Dive · {} | 慢脑 {} ({}s{})",
            st.label, w.job_id, w.elapsed_sec, yield_tag
        )
    } else {
        format!("KV-Dive · {}", st.label)
    };
    let sig = format!("{}|{}|{}", st.state, worker_active, tip);
    if wins.tray_added && wins.tray_sig == sig {
        return;
    }
    let accent = state_accent(&st.state);
    let new_icon = create_tray_hicon(accent, worker_active);
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_MESSAGE
            | NIF_TIP
            | if new_icon.is_some() {
                NIF_ICON
            } else {
                Default::default()
            },
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: new_icon.unwrap_or_default(),
        ..Default::default()
    };
    write_wide_buf(&mut nid.szTip, &tip);
    let ok = if !wins.tray_added {
        Shell_NotifyIconW(NIM_ADD, &nid).as_bool()
    } else {
        Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool()
    };
    if ok {
        wins.tray_added = true;
        wins.tray_sig = sig;
        if let Some(old) = wins.tray_icon.replace(new_icon.unwrap_or_default()) {
            if !old.is_invalid() {
                let _ = DestroyIcon(old);
            }
        }
    } else if let Some(ic) = new_icon {
        if !ic.is_invalid() {
            let _ = DestroyIcon(ic);
        }
    }
}

unsafe fn show_tray_balloon(hwnd: HWND, wins: &HudRuntimeWindows, title: &str, body: &str) {
    if !wins.tray_added {
        return;
    }
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    write_wide_buf(&mut nid.szInfoTitle, title);
    write_wide_buf(&mut nid.szInfo, body);
    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn remove_tray_icon(hwnd: HWND, wins: &mut HudRuntimeWindows) {
    if wins.tray_added {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        wins.tray_added = false;
    }
    if let Some(ic) = wins.tray_icon.take() {
        if !ic.is_invalid() {
            let _ = DestroyIcon(ic);
        }
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let st = lock_state().clone();
    let Ok(hmenu) = CreatePopupMenu() else {
        return;
    };
    let status_text = if let Some(ref w) = st.worker {
        format!(
            "KV-Dive · {} | 慢脑 {} ({}s)",
            st.label, w.job_id, w.elapsed_sec
        )
    } else {
        format!("KV-Dive · {}", st.label)
    };
    let h_status = HSTRING::from(status_text);
    let _ = AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, PCWSTR(h_status.as_ptr()));
    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

    let mute_label = if st.state == "muted" {
        "恢复语音监听 (Alt+Shift+M)"
    } else {
        "静音麦克风 (Alt+Shift+M)"
    };
    let h_mute = HSTRING::from(mute_label);
    let mute_flags = if st.state == "muted" {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let _ = AppendMenuW(
        hmenu,
        mute_flags,
        MENU_MUTE as usize,
        PCWSTR(h_mute.as_ptr()),
    );

    let h_stop = HSTRING::from("紧急停止所有任务 (Alt+Shift+S)");
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_STOP as usize,
        PCWSTR(h_stop.as_ptr()),
    );

    let cancel_w_label = if let Some(ref w) = st.worker {
        format!("取消后台慢脑 ({})", w.job_id)
    } else {
        "取消后台慢脑 (空闲)".to_string()
    };
    let h_cw = HSTRING::from(cancel_w_label);
    let cw_flags = if st.worker.is_some() {
        MF_STRING
    } else {
        MF_STRING | MF_GRAYED
    };
    let _ = AppendMenuW(
        hmenu,
        cw_flags,
        MENU_CANCEL_WORKER as usize,
        PCWSTR(h_cw.as_ptr()),
    );

    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

    let hud_label = if st.user_hidden {
        "显示悬浮胶囊"
    } else {
        "隐藏悬浮胶囊"
    };
    let h_hud = HSTRING::from(hud_label);
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_TOGGLE_HUD as usize,
        PCWSTR(h_hud.as_ptr()),
    );

    let h_ws = HSTRING::from("打开慢脑工作区");
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_OPEN_WORKSPACE as usize,
        PCWSTR(h_ws.as_ptr()),
    );

    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

    let h_quit = HSTRING::from("退出 KV-Dive");
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_QUIT as usize,
        PCWSTR(h_quit.as_ptr()),
    );

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let chosen = TrackPopupMenuEx(
        hmenu,
        (TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY).0,
        pt.x,
        pt.y,
        hwnd,
        None,
    );
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(hmenu);

    match chosen.0 as u32 {
        MENU_MUTE => emit_hud_signal(HudSignal::Mute),
        MENU_STOP => {
            let _ = resolve_active_confirm(ConfirmDecision::Stopped);
            emit_hud_signal(HudSignal::Stop);
            tick_visuals(hwnd);
        }
        MENU_CANCEL_WORKER => emit_hud_signal(HudSignal::CancelWorkers),
        MENU_TOGGLE_HUD => {
            {
                let mut g = lock_state();
                g.user_hidden = !g.user_hidden;
            }
            tick_visuals(hwnd);
        }
        MENU_OPEN_WORKSPACE => emit_hud_signal(HudSignal::OpenWorkspace),
        MENU_QUIT => emit_hud_signal(HudSignal::Quit),
        _ => {}
    }
}

fn lock_state() -> std::sync::MutexGuard<'static, HudVisualState> {
    GLOBAL_HUD_STATE
        .get_or_init(|| Mutex::new(HudVisualState::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn lock_halo() -> std::sync::MutexGuard<'static, Option<HaloAnimState>> {
    GLOBAL_HALO_STATE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn lock_confirm() -> std::sync::MutexGuard<'static, Option<PendingConfirm>> {
    GLOBAL_CONFIRM_STATE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn lock_confirm_rects() -> std::sync::MutexGuard<'static, ConfirmButtonRects> {
    GLOBAL_CONFIRM_RECTS
        .get_or_init(|| Mutex::new(ConfirmButtonRects::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn resolve_active_confirm(decision: ConfirmDecision) -> bool {
    let taken = lock_confirm().take();
    CONFIRM_ACTIVE.store(false, Ordering::SeqCst);
    lock_confirm_rects().valid = false;
    if let Some(mut pc) = taken {
        if let Some(tx) = pc.reply.take() {
            let _ = tx.send(decision);
        }
        {
            let mut st = lock_state();
            match decision {
                ConfirmDecision::Confirmed => {
                    st.state = "acting".into();
                    st.label = "已确认 · 继续执行".into();
                    st.detail = pc.view.action_label;
                }
                ConfirmDecision::Cancelled | ConfirmDecision::TimedOut => {
                    st.state = "takeover".into();
                    st.label = if decision == ConfirmDecision::TimedOut {
                        "已超时取消 · 你已接管".into()
                    } else {
                        "已取消 · 你已接管".into()
                    };
                    st.detail = pc.view.action_label;
                    st.finished_at = Some(Instant::now());
                }
                ConfirmDecision::Stopped => {
                    st.state = "ready".into();
                    st.label = "已停止".into();
                    st.detail = "等待下一条指令".into();
                    st.finished_at = Some(Instant::now());
                }
            }
        }
        *lock_halo() = None;
        true
    } else {
        false
    }
}

fn point_in_rect(x: i32, y: i32, r: [i32; 4]) -> bool {
    x >= r[0] && x <= r[2] && y >= r[1] && y <= r[3]
}

unsafe fn set_hud_interactive(hwnd: HWND, wins: &mut HudRuntimeWindows, interactive: bool) {
    if wins.interactive == interactive {
        return;
    }
    let cur = GetWindowLongW(hwnd, GWL_EXSTYLE);
    let next = if interactive {
        cur & !(WS_EX_TRANSPARENT.0 as i32)
    } else {
        cur | (WS_EX_TRANSPARENT.0 as i32)
    };
    if next != cur {
        let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, next);
    }
    wins.interactive = interactive;
}

unsafe extern "system" fn kb_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == 0 && lp.0 != 0 && (wp.0 as u32 == WM_KEYDOWN || wp.0 as u32 == WM_SYSKEYDOWN) {
        let info = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        let injected = (info.flags.0 & 0x10) != 0;
        if !injected {
            if let Some(h) = GLOBAL_HUD_HWND
                .get()
                .and_then(|m| m.lock().ok())
                .map(|g| *g)
            {
                if h != 0 {
                    // Double-Escape instant stop (Esc x2 within 450 ms)
                    if info.vkCode == VK_ESCAPE_CODE {
                        let now = HOOK_BOOT_TIME
                            .get_or_init(Instant::now)
                            .elapsed()
                            .as_millis() as u64;
                        let prev = LAST_ESC_MS.swap(now, Ordering::SeqCst);
                        if prev > 0 && now.saturating_sub(prev) <= DOUBLE_ESC_WINDOW_MS {
                            LAST_ESC_MS.store(0, Ordering::SeqCst);
                            let _ = PostMessageW(
                                HWND(h as *mut core::ffi::c_void),
                                WM_DOUBLE_ESC,
                                WPARAM(0),
                                LPARAM(0),
                            );
                            return CallNextHookEx(HHOOK::default(), code, wp, lp);
                        }
                    }
                    if TAKEOVER_ENABLED.load(Ordering::Relaxed)
                        && !CONFIRM_ACTIVE.load(Ordering::Relaxed)
                    {
                        let _ = PostMessageW(
                            HWND(h as *mut core::ffi::c_void),
                            WM_PHYSICAL_INPUT,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wp, lp)
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let m = wp.0 as u32;
    if code == 0
        && lp.0 != 0
        && matches!(
            m,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_MOUSEWHEEL
        )
    {
        let info = &*(lp.0 as *const MSLLHOOKSTRUCT);
        let injected = (info.flags & 0x01) != 0;
        if !injected {
            if CONFIRM_ACTIVE.load(Ordering::Relaxed) {
                return CallNextHookEx(HHOOK::default(), code, wp, lp);
            }
            if TAKEOVER_ENABLED.load(Ordering::Relaxed) {
                if let Some(h) = GLOBAL_HUD_HWND
                    .get()
                    .and_then(|m| m.lock().ok())
                    .map(|g| *g)
                {
                    if h != 0 {
                        let _ = PostMessageW(
                            HWND(h as *mut core::ffi::c_void),
                            WM_PHYSICAL_INPUT,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wp, lp)
}

unsafe fn hud_dpi_scale(hwnd: HWND) -> f32 {
    let dpi = if hwnd.0 as isize != 0 {
        GetDpiForWindow(hwnd)
    } else {
        0
    };
    let dpi = if dpi >= 96 {
        dpi
    } else {
        let hdc = GetDC(HWND::default());
        if !hdc.is_invalid() {
            let v = GetDeviceCaps(hdc, LOGPIXELSX);
            let _ = ReleaseDC(HWND::default(), hdc);
            v.max(96) as u32
        } else {
            96
        }
    };
    (dpi as f32 / 96.0).clamp(1.0, 3.0)
}

#[inline]
fn sp(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

unsafe fn primary_work_area() -> RECT {
    let mut work = RECT::default();
    if SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some(&mut work as *mut RECT as *mut core::ffi::c_void),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    )
    .is_ok()
        && work.right > work.left
        && work.bottom > work.top
    {
        work
    } else {
        RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN).max(1280),
            bottom: GetSystemMetrics(SM_CYSCREEN).max(720),
        }
    }
}

/// Draw crisp grayscale anti-aliased text onto a premultiplied `Canvas` via a scratch DIB.
#[allow(clippy::too_many_arguments)]
unsafe fn draw_canvas_text(
    canvas: &mut Canvas,
    scratch_dc: HDC,
    scratch_pixels: &mut [u32],
    font: HFONT,
    rect: RECT,
    text: &str,
    color: Rgba,
    flags: u32,
) {
    if text.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    let x0 = rect.left.max(0).min(canvas.width);
    let y0 = rect.top.max(0).min(canvas.height);
    let x1 = rect.right.max(x0).min(canvas.width);
    let y1 = rect.bottom.max(y0).min(canvas.height);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let w = canvas.width as usize;
    for y in y0..y1 {
        let row = (y as usize) * w;
        scratch_pixels[row + x0 as usize..row + x1 as usize].fill(0);
    }

    let old_font = SelectObject(scratch_dc, font);
    SetBkMode(scratch_dc, TRANSPARENT);
    SetTextColor(scratch_dc, COLORREF(0x00FF_FFFF));
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut r = rect;
    let _ = DrawTextW(
        scratch_dc,
        &mut wide,
        &mut r,
        windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(flags),
    );
    SelectObject(scratch_dc, old_font);

    canvas.composite_text_mask(scratch_pixels, x0, y0, x1, y1, color);
}

unsafe fn make_font(px_height: i32, weight: i32, face: &windows::core::PCWSTR) -> HFONT {
    CreateFontW(
        -px_height.max(10),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        1,
        0,
        0,
        4, // ANTIALIASED_QUALITY: exact grayscale AA coverage with zero RGB fringe
        0,
        *face,
    )
}

/// Push a premultiplied-BGRA `Canvas` atomically to a layered HWND at `(dst_x, dst_y)`.
unsafe fn present_canvas(hwnd: HWND, dst_x: i32, dst_y: i32, canvas: &Canvas) {
    let w = canvas.width;
    let h = canvas.height;
    let screen_dc = GetDC(HWND::default());
    if screen_dc.is_invalid() {
        return;
    }
    let mem_dc = CreateCompatibleDC(screen_dc);
    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let Ok(dib) = CreateDIBSection(
        mem_dc,
        &bi,
        DIB_RGB_COLORS,
        &mut bits_ptr,
        HANDLE::default(),
        0,
    ) else {
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return;
    };
    if !bits_ptr.is_null() {
        let slice = std::slice::from_raw_parts_mut(bits_ptr as *mut u32, canvas.pixels.len());
        slice.copy_from_slice(&canvas.pixels);
    }
    let old_bmp = SelectObject(mem_dc, dib);
    let pt_dst = POINT { x: dst_x, y: dst_y };
    let pt_src = POINT { x: 0, y: 0 };
    let size = SIZE { cx: w, cy: h };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let _ = UpdateLayeredWindow(
        hwnd,
        screen_dc,
        Some(&pt_dst),
        Some(&size),
        mem_dc,
        Some(&pt_src),
        COLORREF(0),
        Some(&blend),
        ULW_ALPHA,
    );
    SelectObject(mem_dc, old_bmp);
    let _ = DeleteObject(dib);
    let _ = DeleteDC(mem_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);
}

unsafe fn create_scratch_dib(screen_dc: HDC, w: i32, h: i32) -> Option<(HDC, HBITMAP, *mut u32)> {
    let dc = CreateCompatibleDC(screen_dc);
    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut ptr, HANDLE::default(), 0).ok()?;
    if ptr.is_null() {
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(dc);
        return None;
    }
    SelectObject(dc, bmp);
    Some((dc, bmp, ptr as *mut u32))
}

fn is_active_work_state(state: &str) -> bool {
    matches!(state, "thinking" | "acting")
}

fn is_animated_state(state: &str) -> bool {
    matches!(
        state,
        "listening" | "preview" | "transcribing" | "thinking" | "acting"
    )
}

unsafe fn render_main_hud(hwnd: HWND, st: &HudVisualState, phase_sec: f32) {
    if st.headless || hwnd.0 as isize == 0 {
        lock_action_rects().worker_cancel_valid = false;
        return;
    }
    if st.user_hidden {
        lock_action_rects().worker_cancel_valid = false;
        let _ = ShowWindow(hwnd, SW_HIDE);
        return;
    }
    let scale = hud_dpi_scale(hwnd);
    let work = primary_work_area();
    let accent = state_accent(&st.state);

    let recently_finished = st
        .finished_at
        .map(|t| t.elapsed() < Duration::from_secs(COLLAPSE_AFTER_DONE_SECS))
        .unwrap_or(false);
    let has_feed = !st.steps.is_empty() || !st.prompt.is_empty() || !st.reply.is_empty();
    let expanded = is_animated_state(&st.state) || (recently_finished && has_feed);
    let has_worker = st.worker.is_some();

    let card_w_dp: f32 = if expanded || has_worker { 436.0 } else { 368.0 };
    let pad_dp: f32 = 14.0;

    let step_count = if expanded { st.steps.len().min(5) } else { 0 };
    let show_prompt = expanded && !st.prompt.is_empty();
    let show_reply = expanded && !st.reply.is_empty() && !is_active_work_state(&st.state);

    let mut card_h_dp: f32 = if expanded { 50.0 } else { 62.0 };
    if show_prompt {
        card_h_dp += 30.0;
    }
    if step_count > 0 {
        card_h_dp += 12.0 + (step_count as f32) * 28.0;
    }
    if show_reply {
        let chars = st.reply.chars().count();
        let lines = ((chars as f32 / 24.0).ceil() as i32).clamp(1, 3);
        card_h_dp += 20.0 + (lines as f32) * 20.0;
    }
    if expanded && !show_prompt && step_count == 0 && !show_reply {
        card_h_dp = 74.0;
    }
    let worker_strip_dp: f32 = if has_worker { 58.0 } else { 0.0 };
    card_h_dp += worker_strip_dp + 10.0;

    let total_w = sp(card_w_dp + pad_dp * 2.0, scale);
    let total_h = sp(card_h_dp + pad_dp * 2.0 + 4.0, scale);
    let card_x = sp(pad_dp, scale) as f32;
    let card_y = sp(pad_dp, scale) as f32;
    let card_w = sp(card_w_dp, scale) as f32;
    let card_h = sp(card_h_dp, scale) as f32;

    let mut canvas = Canvas::new(total_w, total_h);

    // Smooth breathing wave (0.0..1.0) for dot aura & active accent
    let pulse = if is_animated_state(&st.state) {
        0.5 + 0.5 * (phase_sec * 3.8).sin()
    } else {
        0.25
    };

    let dot_cx = card_x + sp(24.0, scale) as f32;
    let dot_cy = card_y + sp(if expanded { 25.0 } else { 31.0 }, scale) as f32;

    canvas.draw_glass_card(
        card_x,
        card_y,
        card_w,
        card_h,
        sp(16.0, scale) as f32,
        sp(12.0, scale) as f32,
        accent,
        dot_cx,
        dot_cy,
        sp(140.0, scale) as f32,
        0.14 + 0.08 * pulse,
    );

    canvas.draw_glow_dot(
        dot_cx,
        dot_cy,
        sp(5.2, scale) as f32,
        sp(13.0 + 4.0 * pulse, scale) as f32,
        accent,
        0.55 + 0.45 * pulse,
    );

    let screen_dc = GetDC(HWND::default());
    if screen_dc.is_invalid() {
        return;
    }
    let Some((scratch_dc, scratch_bmp, scratch_ptr)) =
        create_scratch_dib(screen_dc, total_w, total_h)
    else {
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return;
    };
    let scratch_slice =
        std::slice::from_raw_parts_mut(scratch_ptr, (total_w as usize) * (total_h as usize));

    let yahei = w!("Microsoft YaHei UI");
    let mono = w!("Consolas");
    let f_title = make_font(sp(17.5, scale), 700, &yahei);
    let f_sub = make_font(sp(13.5, scale), 400, &yahei);
    let f_step = make_font(sp(14.0, scale), 400, &yahei);
    let f_step_bold = make_font(sp(14.0, scale), 600, &yahei);
    let f_mono = make_font(sp(12.5, scale), 600, &mono);
    let f_hint = make_font(sp(12.0, scale), 400, &yahei);

    let single_left = (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0;
    let single_right = (DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0;
    let wrap_left = (DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS).0;

    let inner_l = card_x as i32 + sp(16.0, scale);
    let inner_r = (card_x + card_w) as i32 - sp(16.0, scale);
    let text_l = card_x as i32 + sp(42.0, scale);

    if !expanded {
        // Sleek compact idle pill
        let title_r = RECT {
            left: text_l,
            top: card_y as i32 + sp(10.0, scale),
            right: inner_r,
            bottom: card_y as i32 + sp(33.0, scale),
        };
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_title,
            title_r,
            &st.label,
            Rgba::new(248, 250, 252, 255),
            single_left,
        );
        let sub_txt = if st.detail.is_empty() {
            "等待语音指令 · Alt+Shift+M 静音"
        } else {
            &st.detail
        };
        let sub_r = RECT {
            left: text_l,
            top: card_y as i32 + sp(33.0, scale),
            right: inner_r,
            bottom: card_y as i32 + sp(54.0, scale),
        };
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_sub,
            sub_r,
            sub_txt,
            Rgba::new(148, 163, 184, 240),
            single_left,
        );
    } else {
        // Header row: Phase Title + Live Timer Pill + Right Hint
        let header_top = card_y as i32 + sp(12.0, scale);
        let header_bot = card_y as i32 + sp(38.0, scale);

        let title_r = RECT {
            left: text_l,
            top: header_top,
            right: text_l + sp(132.0, scale),
            bottom: header_bot,
        };
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_title,
            title_r,
            &st.label,
            Rgba::new(248, 250, 252, 255),
            single_left,
        );

        // Live elapsed timer pill
        let elapsed_ms = if let Some(t0) = st.turn_started {
            if is_active_work_state(&st.state)
                || matches!(st.state.as_str(), "listening" | "preview" | "transcribing")
            {
                Some(t0.elapsed().as_millis() as u64)
            } else {
                st.final_elapsed_ms
            }
        } else {
            st.final_elapsed_ms
        };
        if let Some(ms) = elapsed_ms {
            let pill_x = text_l + sp(96.0, scale);
            let pill_y = card_y as i32 + sp(15.0, scale);
            let pill_w = sp(56.0, scale);
            let pill_h = sp(21.0, scale);
            canvas.fill_round_rect(
                pill_x as f32,
                pill_y as f32,
                pill_w as f32,
                pill_h as f32,
                sp(10.0, scale) as f32,
                accent.with_alpha(34),
                Some(accent.with_alpha(95)),
            );
            let timer_str = format!("{:.1}s", ms as f64 / 1000.0);
            let tr = RECT {
                left: pill_x + sp(4.0, scale),
                top: pill_y,
                right: pill_x + pill_w - sp(4.0, scale),
                bottom: pill_y + pill_h,
            };
            draw_canvas_text(
                &mut canvas,
                scratch_dc,
                scratch_slice,
                f_mono,
                tr,
                &timer_str,
                accent.with_alpha(245),
                (DT_VCENTER
                    | DT_SINGLELINE
                    | DT_NOPREFIX
                    | windows::Win32::Graphics::Gdi::DT_CENTER)
                    .0,
            );
        }

        let hint_str = if is_active_work_state(&st.state) {
            "Alt+Shift+S 停"
        } else {
            "Alt+Shift+M 静音"
        };
        let hint_r = RECT {
            left: inner_r - sp(120.0, scale),
            top: header_top,
            right: inner_r,
            bottom: header_bot,
        };
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_hint,
            hint_r,
            hint_str,
            Rgba::new(116, 132, 156, 220),
            single_right,
        );

        let mut cursor_y = card_y as i32 + sp(46.0, scale);

        // Prompt quote bar
        if show_prompt {
            let bh = sp(25.0, scale);
            canvas.fill_round_rect(
                inner_l as f32,
                cursor_y as f32,
                (inner_r - inner_l) as f32,
                bh as f32,
                sp(7.0, scale) as f32,
                Rgba::new(255, 255, 255, 11),
                None,
            );
            let pr = RECT {
                left: inner_l + sp(10.0, scale),
                top: cursor_y,
                right: inner_r - sp(10.0, scale),
                bottom: cursor_y + bh,
            };
            let qtxt = format!("“{}”", st.prompt);
            draw_canvas_text(
                &mut canvas,
                scratch_dc,
                scratch_slice,
                f_sub,
                pr,
                &qtxt,
                Rgba::new(186, 204, 224, 235),
                single_left,
            );
            cursor_y += bh + sp(6.0, scale);
        } else if step_count == 0 && !show_reply && !st.detail.is_empty() {
            let dr = RECT {
                left: text_l,
                top: cursor_y - sp(4.0, scale),
                right: inner_r,
                bottom: cursor_y + sp(22.0, scale),
            };
            draw_canvas_text(
                &mut canvas,
                scratch_dc,
                scratch_slice,
                f_sub,
                dr,
                &st.detail,
                Rgba::new(196, 210, 228, 240),
                single_left,
            );
        }

        // Hairline divider before live steps
        if step_count > 0 {
            canvas.fill_round_rect(
                inner_l as f32,
                cursor_y as f32,
                (inner_r - inner_l) as f32,
                sp(1.0, scale).max(1) as f32,
                0.5,
                Rgba::new(255, 255, 255, 18),
                None,
            );
            cursor_y += sp(8.0, scale);

            let skip = st.steps.len().saturating_sub(5);
            for (idx, step) in st.steps.iter().skip(skip).enumerate() {
                let row_h = sp(26.0, scale);
                let is_current = !step.done && idx + 1 == step_count;

                if is_current {
                    // Subtle tinted active step pill + left accent bar
                    canvas.fill_round_rect(
                        inner_l as f32,
                        cursor_y as f32,
                        (inner_r - inner_l) as f32,
                        row_h as f32,
                        sp(7.0, scale) as f32,
                        accent.with_alpha(26),
                        Some(accent.with_alpha(52)),
                    );
                    canvas.fill_round_rect(
                        inner_l as f32 + sp(1.0, scale) as f32,
                        cursor_y as f32 + sp(5.0, scale) as f32,
                        sp(3.0, scale).max(2) as f32,
                        (row_h - sp(10.0, scale)) as f32,
                        sp(2.0, scale) as f32,
                        accent.with_alpha(230),
                        None,
                    );
                }

                // Step icon (emerald ✓ for done, glowing dot for current)
                let icon_cx = inner_l as f32 + sp(14.0, scale) as f32;
                let icon_cy = cursor_y as f32 + (row_h as f32) * 0.5;
                if is_current {
                    let s_col = match step.kind {
                        ActivityKind::Thinking => Rgba::new(167, 139, 250, 255),
                        ActivityKind::Observe => Rgba::new(56, 189, 248, 255),
                        _ => accent,
                    };
                    canvas.draw_glow_dot(
                        icon_cx,
                        icon_cy,
                        sp(3.2, scale) as f32,
                        sp(7.0 + 2.0 * pulse, scale) as f32,
                        s_col,
                        0.75,
                    );
                } else {
                    let check_r = RECT {
                        left: inner_l + sp(6.0, scale),
                        top: cursor_y,
                        right: inner_l + sp(22.0, scale),
                        bottom: cursor_y + row_h,
                    };
                    draw_canvas_text(
                        &mut canvas,
                        scratch_dc,
                        scratch_slice,
                        f_step_bold,
                        check_r,
                        "✓",
                        Rgba::new(52, 211, 153, 225),
                        single_left,
                    );
                }

                // Step timestamp
                let ts_str = format!("{:.1}s", step.elapsed_ms as f64 / 1000.0);
                let ts_r = RECT {
                    left: inner_l + sp(24.0, scale),
                    top: cursor_y,
                    right: inner_l + sp(62.0, scale),
                    bottom: cursor_y + row_h,
                };
                draw_canvas_text(
                    &mut canvas,
                    scratch_dc,
                    scratch_slice,
                    f_mono,
                    ts_r,
                    &ts_str,
                    if is_current {
                        accent.with_alpha(225)
                    } else {
                        Rgba::new(100, 116, 139, 215)
                    },
                    single_left,
                );

                // Step summary text
                let txt_r = RECT {
                    left: inner_l + sp(66.0, scale),
                    top: cursor_y,
                    right: inner_r - sp(8.0, scale),
                    bottom: cursor_y + row_h,
                };
                draw_canvas_text(
                    &mut canvas,
                    scratch_dc,
                    scratch_slice,
                    if is_current { f_step_bold } else { f_step },
                    txt_r,
                    &step.summary,
                    if is_current {
                        Rgba::new(248, 250, 252, 255)
                    } else {
                        Rgba::new(186, 198, 214, 215)
                    },
                    single_left,
                );
                cursor_y += row_h + sp(2.0, scale);
            }
        }

        // Wrapped multi-line reply card when done / clarifying
        if show_reply {
            cursor_y += sp(4.0, scale);
            let worker_reserve = if has_worker {
                sp(worker_strip_dp + 4.0, scale)
            } else {
                0
            };
            let box_bot = (card_y + card_h) as i32 - sp(12.0, scale) - worker_reserve;
            let box_h = (box_bot - cursor_y).max(sp(30.0, scale));
            canvas.fill_round_rect(
                inner_l as f32,
                cursor_y as f32,
                (inner_r - inner_l) as f32,
                box_h as f32,
                sp(9.0, scale) as f32,
                accent.with_alpha(22),
                Some(accent.with_alpha(64)),
            );
            let rr = RECT {
                left: inner_l + sp(11.0, scale),
                top: cursor_y + sp(6.0, scale),
                right: inner_r - sp(11.0, scale),
                bottom: cursor_y + box_h - sp(5.0, scale),
            };
            draw_canvas_text(
                &mut canvas,
                scratch_dc,
                scratch_slice,
                f_step,
                rr,
                &st.reply,
                Rgba::new(236, 244, 252, 250),
                wrap_left,
            );
        }
    }

    // Integrated Slow-Brain Live Dock Strip (always visible when a background worker runs)
    if let Some(ref w) = st.worker {
        let strip_h = sp(48.0, scale);
        let strip_y = (card_y + card_h) as i32 - sp(10.0, scale) - strip_h;
        let strip_x = inner_l;
        let strip_w = inner_r - inner_l;

        // Hairline divider above dock strip
        canvas.fill_round_rect(
            strip_x as f32,
            (strip_y - sp(6.0, scale)) as f32,
            strip_w as f32,
            sp(1.0, scale).max(1) as f32,
            0.5,
            Rgba::new(255, 255, 255, 22),
            None,
        );

        let w_accent = if w.yielded_for_fg {
            Rgba::new(251, 191, 36, 255) // Warm amber when yielding to foreground voice/GUI
        } else {
            Rgba::new(129, 140, 248, 255) // Soft indigo while running
        };
        let w_pulse = 0.5 + 0.5 * (phase_sec * 3.0).sin();
        canvas.fill_round_rect(
            strip_x as f32,
            strip_y as f32,
            strip_w as f32,
            strip_h as f32,
            sp(10.0, scale) as f32,
            w_accent.with_alpha(20),
            Some(w_accent.with_alpha(66)),
        );
        canvas.draw_glow_dot(
            strip_x as f32 + sp(14.0, scale) as f32,
            strip_y as f32 + sp(14.0, scale) as f32,
            sp(3.6, scale) as f32,
            sp(8.0 + 2.5 * w_pulse, scale) as f32,
            w_accent,
            0.70 + 0.30 * w_pulse,
        );

        // Clickable Cancel pill on the right
        let btn_w = sp(48.0, scale);
        let btn_h = sp(24.0, scale);
        let btn_l = strip_x + strip_w - btn_w - sp(8.0, scale);
        let btn_t = strip_y + (strip_h - btn_h) / 2;
        let btn_r = btn_l + btn_w;
        let btn_b = btn_t + btn_h;
        canvas.fill_round_rect(
            btn_l as f32,
            btn_t as f32,
            btn_w as f32,
            btn_h as f32,
            sp(7.0, scale) as f32,
            Rgba::new(251, 113, 133, 38),
            Some(Rgba::new(251, 113, 133, 130)),
        );
        let btn_rect = RECT {
            left: btn_l,
            top: btn_t,
            right: btn_r,
            bottom: btn_b,
        };
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_hint,
            btn_rect,
            "取消",
            Rgba::new(254, 205, 211, 255),
            (DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | windows::Win32::Graphics::Gdi::DT_CENTER).0,
        );
        {
            let mut ar = lock_action_rects();
            ar.worker_cancel = [btn_l, btn_t, btn_r, btn_b];
            ar.worker_cancel_valid = true;
        }

        let extra_cnt = if w.running_count > 1 {
            format!(" (+{})", w.running_count - 1)
        } else {
            String::new()
        };
        let yield_badge = if w.yielded_for_fg {
            " · 让路前台"
        } else {
            ""
        };
        let header_txt = format!(
            "慢脑 {}{} · {}s{}",
            w.job_id, extra_cnt, w.elapsed_sec, yield_badge
        );
        let wh_r = RECT {
            left: strip_x + sp(26.0, scale),
            top: strip_y + sp(4.0, scale),
            right: btn_l - sp(6.0, scale),
            bottom: strip_y + sp(23.0, scale),
        };
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_step_bold,
            wh_r,
            &header_txt,
            Rgba::new(238, 242, 255, 250),
            single_left,
        );

        let detail_txt = if !w.stage.trim().is_empty() {
            w.stage.as_str()
        } else if !w.recent_step.trim().is_empty() {
            w.recent_step.as_str()
        } else {
            w.task_preview.as_str()
        };
        let wd_r = RECT {
            left: strip_x + sp(26.0, scale),
            top: strip_y + sp(24.0, scale),
            right: btn_l - sp(6.0, scale),
            bottom: strip_y + strip_h - sp(4.0, scale),
        };
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_hint,
            wd_r,
            detail_txt,
            Rgba::new(199, 210, 254, 225),
            single_left,
        );
    } else {
        lock_action_rects().worker_cancel_valid = false;
    }

    let _ = DeleteObject(f_title);
    let _ = DeleteObject(f_sub);
    let _ = DeleteObject(f_step);
    let _ = DeleteObject(f_step_bold);
    let _ = DeleteObject(f_mono);
    let _ = DeleteObject(f_hint);
    let _ = DeleteObject(scratch_bmp);
    let _ = DeleteDC(scratch_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);

    let margin = sp(18.0, scale);
    let pad = sp(pad_dp, scale);
    let dst_x = (work.right - (card_w as i32) - margin - pad).max(work.left);
    let dst_y = (work.top + margin - pad).max(0);
    present_canvas(hwnd, dst_x, dst_y, &canvas);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
}

unsafe fn render_confirm_hud(hwnd: HWND, cv: &ConfirmOverlayView, phase_sec: f32) {
    let scale = hud_dpi_scale(hwnd);
    let work = primary_work_area();
    let amber = Rgba::new(245, 158, 11, 255);
    let terracotta = Rgba::new(217, 78, 40, 255);
    let pulse = 0.5 + 0.5 * (phase_sec * 4.5).sin();

    let card_w_dp: f32 = 448.0;
    let card_h_dp: f32 = 136.0;
    let pad_dp: f32 = 14.0;

    let total_w = sp(card_w_dp + pad_dp * 2.0, scale);
    let total_h = sp(card_h_dp + pad_dp * 2.0 + 4.0, scale);
    let card_x = sp(pad_dp, scale) as f32;
    let card_y = sp(pad_dp, scale) as f32;
    let card_w = sp(card_w_dp, scale) as f32;
    let card_h = sp(card_h_dp, scale) as f32;

    let mut canvas = Canvas::new(total_w, total_h);
    let dot_cx = card_x + sp(24.0, scale) as f32;
    let dot_cy = card_y + sp(25.0, scale) as f32;

    canvas.draw_glass_card(
        card_x,
        card_y,
        card_w,
        card_h,
        sp(16.0, scale) as f32,
        sp(12.0, scale) as f32,
        amber,
        dot_cx,
        dot_cy,
        sp(150.0, scale) as f32,
        0.18 + 0.08 * pulse,
    );
    canvas.draw_glow_dot(
        dot_cx,
        dot_cy,
        sp(5.4, scale) as f32,
        sp(14.0 + 4.0 * pulse, scale) as f32,
        amber,
        0.65 + 0.35 * pulse,
    );

    let inner_l = card_x as i32 + sp(16.0, scale);
    let inner_r = (card_x + card_w) as i32 - sp(16.0, scale);
    let text_l = card_x as i32 + sp(42.0, scale);

    let btn_h = sp(34.0, scale);
    let btn_y = (card_y + card_h) as i32 - sp(14.0, scale) - btn_h;
    let gap = sp(10.0, scale);
    let stop_w = sp(78.0, scale);
    let cancel_w = sp(90.0, scale);
    let confirm_w = sp(120.0, scale);

    let stop_x = inner_r - stop_w;
    let cancel_x = stop_x - gap - cancel_w;
    let confirm_x = cancel_x - gap - confirm_w;

    let r_confirm = [confirm_x, btn_y, confirm_x + confirm_w, btn_y + btn_h];
    let r_cancel = [cancel_x, btn_y, cancel_x + cancel_w, btn_y + btn_h];
    let r_stop = [stop_x, btn_y, stop_x + stop_w, btn_y + btn_h];

    let btn_rad = sp(9.0, scale) as f32;
    canvas.fill_round_rect(
        r_confirm[0] as f32,
        r_confirm[1] as f32,
        confirm_w as f32,
        btn_h as f32,
        btn_rad,
        Rgba::new(248, 250, 252, 248),
        Some(Rgba::new(255, 255, 255, 255)),
    );
    canvas.fill_round_rect(
        r_cancel[0] as f32,
        r_cancel[1] as f32,
        cancel_w as f32,
        btn_h as f32,
        btn_rad,
        Rgba::new(30, 41, 59, 235),
        Some(Rgba::new(148, 163, 184, 130)),
    );
    canvas.fill_round_rect(
        r_stop[0] as f32,
        r_stop[1] as f32,
        stop_w as f32,
        btn_h as f32,
        btn_rad,
        terracotta.with_alpha(242),
        Some(Rgba::new(252, 165, 165, 130)),
    );

    let screen_dc = GetDC(HWND::default());
    if !screen_dc.is_invalid() {
        if let Some((sdc, sbmp, sptr)) = create_scratch_dib(screen_dc, total_w, total_h) {
            let sslice =
                std::slice::from_raw_parts_mut(sptr, (total_w as usize) * (total_h as usize));
            let yahei = w!("Microsoft YaHei UI");
            let mono = w!("Consolas");
            let f_title = make_font(sp(17.5, scale), 700, &yahei);
            let f_sub = make_font(sp(13.5, scale), 500, &yahei);
            let f_hint = make_font(sp(12.0, scale), 400, &yahei);
            let f_btn = make_font(sp(13.5, scale), 700, &yahei);
            let f_mono = make_font(sp(12.5, scale), 600, &mono);
            let single_left =
                (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0;
            let single_right =
                (DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0;
            let single_center = (DT_VCENTER
                | DT_SINGLELINE
                | DT_NOPREFIX
                | windows::Win32::Graphics::Gdi::DT_CENTER)
                .0;

            let rem_secs = cv
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f32()
                .ceil()
                .max(0.0) as u64;
            let header_top = card_y as i32 + sp(12.0, scale);
            let header_bot = card_y as i32 + sp(38.0, scale);
            draw_canvas_text(
                &mut canvas,
                sdc,
                sslice,
                f_title,
                RECT {
                    left: text_l,
                    top: header_top,
                    right: inner_r - sp(124.0, scale),
                    bottom: header_bot,
                },
                "确认高危操作？",
                Rgba::new(254, 243, 199, 255),
                single_left,
            );
            draw_canvas_text(
                &mut canvas,
                sdc,
                sslice,
                f_mono,
                RECT {
                    left: inner_r - sp(132.0, scale),
                    top: header_top,
                    right: inner_r,
                    bottom: header_bot,
                },
                &format!("{}s 后自动取消", rem_secs),
                amber.with_alpha(245),
                single_right,
            );
            draw_canvas_text(
                &mut canvas,
                sdc,
                sslice,
                f_sub,
                RECT {
                    left: inner_l,
                    top: card_y as i32 + sp(42.0, scale),
                    right: inner_r,
                    bottom: card_y as i32 + sp(64.0, scale),
                },
                &cv.action_label,
                Rgba::new(248, 250, 252, 255),
                single_left,
            );
            draw_canvas_text(
                &mut canvas,
                sdc,
                sslice,
                f_hint,
                RECT {
                    left: inner_l,
                    top: card_y as i32 + sp(64.0, scale),
                    right: inner_r,
                    bottom: card_y as i32 + sp(84.0, scale),
                },
                &cv.detail,
                Rgba::new(186, 198, 214, 225),
                single_left,
            );
            draw_canvas_text(
                &mut canvas,
                sdc,
                sslice,
                f_hint,
                RECT {
                    left: inner_l,
                    top: btn_y,
                    right: confirm_x - sp(8.0, scale),
                    bottom: btn_y + btn_h,
                },
                "Esc×2 急停",
                Rgba::new(148, 163, 184, 220),
                single_left,
            );
            draw_canvas_text(
                &mut canvas,
                sdc,
                sslice,
                f_btn,
                RECT {
                    left: r_confirm[0],
                    top: r_confirm[1],
                    right: r_confirm[2],
                    bottom: r_confirm[3],
                },
                "确认执行",
                Rgba::new(15, 23, 42, 255),
                single_center,
            );
            draw_canvas_text(
                &mut canvas,
                sdc,
                sslice,
                f_btn,
                RECT {
                    left: r_cancel[0],
                    top: r_cancel[1],
                    right: r_cancel[2],
                    bottom: r_cancel[3],
                },
                "取消",
                Rgba::new(241, 245, 249, 250),
                single_center,
            );
            draw_canvas_text(
                &mut canvas,
                sdc,
                sslice,
                f_btn,
                RECT {
                    left: r_stop[0],
                    top: r_stop[1],
                    right: r_stop[2],
                    bottom: r_stop[3],
                },
                "停止",
                Rgba::new(255, 255, 255, 255),
                single_center,
            );
            let _ = DeleteObject(f_title);
            let _ = DeleteObject(f_sub);
            let _ = DeleteObject(f_hint);
            let _ = DeleteObject(f_btn);
            let _ = DeleteObject(f_mono);
            let _ = DeleteObject(sbmp);
            let _ = DeleteDC(sdc);
        }
        let _ = ReleaseDC(HWND::default(), screen_dc);
    }

    let margin = sp(18.0, scale);
    let pad = sp(pad_dp, scale);
    let dst_x = (work.right - (card_w as i32) - margin - pad).max(work.left);
    let dst_y = (work.top + margin - pad).max(0);
    *lock_confirm_rects() = ConfirmButtonRects {
        confirm: r_confirm,
        cancel: r_cancel,
        stop: r_stop,
        win_origin: [dst_x, dst_y],
        valid: true,
    };
    present_canvas(hwnd, dst_x, dst_y, &canvas);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
}

unsafe fn render_halo(halo_hwnd: HWND, anim: &HaloAnimState) -> bool {
    let elapsed = anim.started_at.elapsed().as_secs_f32() * 1000.0;
    let is_risky = anim.target.style == HaloStyle::Risky;
    let is_preview = anim.target.style == HaloStyle::Preview;
    if !is_risky {
        let dur = if is_preview {
            PREVIEW_DURATION_MS
        } else {
            HALO_DURATION_MS
        };
        if elapsed >= dur {
            let _ = ShowWindow(halo_hwnd, SW_HIDE);
            return false;
        }
    }
    let scale = hud_dpi_scale(halo_hwnd);
    let (ease_out, fade) = if is_risky {
        let pulse = 0.72 + 0.28 * ((elapsed / 1000.0) * 4.5).sin();
        (0.0, pulse)
    } else if is_preview {
        let tt = (elapsed / PREVIEW_DURATION_MS).clamp(0.0, 1.0);
        let f = if tt < 0.15 {
            tt / 0.15
        } else if tt > 0.75 {
            1.0 - (tt - 0.75) / 0.25
        } else {
            1.0
        };
        (0.0, f.clamp(0.0, 1.0))
    } else {
        let tt = (elapsed / HALO_DURATION_MS).clamp(0.0, 1.0);
        let eo = 1.0 - (1.0 - tt).powi(3);
        let f = if tt < 0.12 {
            tt / 0.12
        } else {
            (1.0 - ((tt - 0.12) / 0.88)).powf(1.35)
        };
        (eo, f.clamp(0.0, 1.0))
    };

    let min_box_w = if is_risky {
        sp(64.0, scale)
    } else if is_preview {
        sp(46.0, scale)
    } else {
        0
    };
    let min_box_h = if is_risky || is_preview {
        sp(34.0, scale)
    } else {
        0
    };
    let tw = anim
        .target
        .width
        .unwrap_or(min_box_w)
        .max(min_box_w)
        .clamp(0, sp(420.0, scale));
    let th = anim
        .target
        .height
        .unwrap_or(min_box_h)
        .max(min_box_h)
        .clamp(0, sp(160.0, scale));
    let has_box = is_risky || is_preview || (tw >= sp(28.0, scale) && th >= sp(20.0, scale));

    let pad = sp(44.0, scale);
    let label_h = if anim.target.label.trim().is_empty() {
        0
    } else {
        sp(30.0, scale)
    };
    let label_w = if label_h > 0 {
        sp(
            (anim.target.label.chars().take(20).count() as f32 * 13.0 + 38.0).clamp(104.0, 260.0),
            scale,
        )
    } else {
        0
    };

    let win_w = (tw + pad * 2)
        .max(label_w + sp(24.0, scale))
        .max(sp(120.0, scale));
    let win_h = (th + pad * 2 + label_h).max(sp(120.0, scale));

    let cx = win_w as f32 * 0.5;
    let cy = (win_h - label_h) as f32 * 0.5;

    let mut canvas = Canvas::new(win_w, win_h);
    let accent = if is_risky {
        Rgba::new(217, 78, 40, 255)
    } else {
        Rgba::new(56, 189, 248, 255)
    };
    let white = Rgba::new(248, 250, 252, 255);

    if has_box {
        let expand = ease_out * sp(5.0, scale) as f32;
        let bw = tw as f32 + expand * 2.0;
        let bh = th as f32 + expand * 2.0;
        if is_risky || is_preview {
            canvas.fill_round_rect(
                cx - bw * 0.5,
                cy - bh * 0.5,
                bw,
                bh,
                sp(8.0, scale) as f32,
                accent.with_alpha((if is_risky { 42.0 } else { 28.0 } * fade) as u8),
                None,
            );
        }
        canvas.draw_target_box(
            cx - bw * 0.5,
            cy - bh * 0.5,
            bw,
            bh,
            sp(8.0, scale) as f32,
            sp(if is_risky { 3.0 } else { 2.4 }, scale) as f32,
            accent.with_alpha((240.0 * fade) as u8),
        );
    }

    if !is_risky && !is_preview {
        let r1 = sp(10.0, scale) as f32 + ease_out * sp(26.0, scale) as f32;
        let r2 = sp(6.0, scale) as f32 + ease_out * sp(14.0, scale) as f32;
        canvas.draw_ripple_ring(
            cx,
            cy,
            r1,
            sp(2.6, scale) as f32,
            accent.with_alpha((210.0 * fade) as u8),
        );
        canvas.draw_ripple_ring(
            cx,
            cy,
            r2,
            sp(1.8, scale) as f32,
            white.with_alpha((175.0 * fade) as u8),
        );
        canvas.draw_glow_dot(
            cx,
            cy,
            sp(3.8, scale) as f32,
            sp(12.0, scale) as f32,
            accent.with_alpha((240.0 * fade) as u8),
            fade,
        );
    }

    if label_h > 0 {
        let pill_w = label_w as f32;
        let pill_h = sp(24.0, scale) as f32;
        let pill_x = cx - pill_w * 0.5;
        let pill_y = (win_h - label_h + sp(2.0, scale)) as f32;
        canvas.fill_round_rect(
            pill_x,
            pill_y,
            pill_w,
            pill_h,
            sp(11.0, scale) as f32,
            Rgba::new(15, 20, 32, (232.0 * fade) as u8),
            Some(accent.with_alpha((180.0 * fade) as u8)),
        );

        let screen_dc = GetDC(HWND::default());
        if !screen_dc.is_invalid() {
            if let Some((sdc, sbmp, sptr)) = create_scratch_dib(screen_dc, win_w, win_h) {
                let sslice =
                    std::slice::from_raw_parts_mut(sptr, (win_w as usize) * (win_h as usize));
                let yahei = w!("Microsoft YaHei UI");
                let font = make_font(sp(13.0, scale), 600, &yahei);
                let lbl: String = anim.target.label.chars().take(20).collect();
                let r = RECT {
                    left: pill_x as i32 + sp(8.0, scale),
                    top: pill_y as i32,
                    right: (pill_x + pill_w) as i32 - sp(8.0, scale),
                    bottom: (pill_y + pill_h) as i32,
                };
                draw_canvas_text(
                    &mut canvas,
                    sdc,
                    sslice,
                    font,
                    r,
                    &lbl,
                    Rgba::new(240, 248, 255, (250.0 * fade) as u8),
                    (DT_VCENTER
                        | DT_SINGLELINE
                        | DT_NOPREFIX
                        | DT_END_ELLIPSIS
                        | windows::Win32::Graphics::Gdi::DT_CENTER)
                        .0,
                );
                let _ = DeleteObject(font);
                let _ = DeleteObject(sbmp);
                let _ = DeleteDC(sdc);
            }
            let _ = ReleaseDC(HWND::default(), screen_dc);
        }
    }

    let sw = GetSystemMetrics(SM_CXSCREEN).max(1280);
    let sh = GetSystemMetrics(SM_CYSCREEN).max(720);
    let dst_x = (anim.target.x - (cx as i32)).clamp(0, (sw - win_w).max(0));
    let dst_y = (anim.target.y - (cy as i32)).clamp(0, (sh - win_h).max(0));
    present_canvas(halo_hwnd, dst_x, dst_y, &canvas);
    let _ = ShowWindow(halo_hwnd, SW_SHOWNOACTIVATE);
    true
}

unsafe fn render_edge_aura(wins: &mut HudRuntimeWindows, state: &str, alpha: f32, phase_sec: f32) {
    if alpha <= 0.015 {
        if wins.edges_visible {
            for &eh in &wins.edges {
                let _ = ShowWindow(eh, SW_HIDE);
            }
            wins.edges_visible = false;
        }
        return;
    }
    let scale = hud_dpi_scale(wins.hud);
    let work = primary_work_area();
    let w = (work.right - work.left).max(64);
    let h = (work.bottom - work.top).max(64);
    let thick = sp(9.0, scale).max(6);
    let accent = state_accent(state);
    let breath = 0.65 + 0.35 * (phase_sec * 2.6).sin();
    let inten = (alpha * breath).clamp(0.0, 1.0);

    let specs: [(u8, i32, i32, i32, i32); 4] = [
        (0, work.left, work.top, w, thick),
        (1, work.left, work.bottom - thick, w, thick),
        (
            2,
            work.left,
            work.top + thick,
            thick,
            (h - thick * 2).max(1),
        ),
        (
            3,
            work.right - thick,
            work.top + thick,
            thick,
            (h - thick * 2).max(1),
        ),
    ];
    for (idx, (edge, x, y, cw, ch)) in specs.into_iter().enumerate() {
        let mut c = Canvas::new(cw, ch);
        c.draw_edge_aura(edge, accent, inten);
        present_canvas(wins.edges[idx], x, y, &c);
        if !wins.edges_visible {
            let _ = ShowWindow(wins.edges[idx], SW_SHOWNOACTIVATE);
        }
    }
    wins.edges_visible = true;
}

unsafe fn tick_visuals(hwnd: HWND) {
    let expired = {
        lock_confirm()
            .as_ref()
            .map(|pc| Instant::now() >= pc.view.deadline)
            .unwrap_or(false)
    };
    if expired {
        let _ = resolve_active_confirm(ConfirmDecision::TimedOut);
    }

    let confirm_snap = lock_confirm().as_ref().map(|pc| pc.view.clone());

    let mut st = lock_state();
    let headless = st.headless;
    if headless {
        return;
    }
    let want_border = confirm_snap.is_some() || is_active_work_state(&st.state);
    let target_alpha = if want_border { 1.0 } else { 0.0 };
    if (st.border_alpha - target_alpha).abs() < 0.08 {
        st.border_alpha = target_alpha;
    } else if st.border_alpha < target_alpha {
        st.border_alpha = (st.border_alpha + 0.14).min(1.0);
    } else {
        st.border_alpha = (st.border_alpha - 0.14).max(0.0);
    }
    let st_snap = st.clone();
    drop(st);

    let halo_snap = lock_halo().clone();

    let mut wins_guard = GLOBAL_WINDOWS
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(wins) = wins_guard.as_mut() else {
        return;
    };
    let phase_sec = wins.boot_at.elapsed().as_secs_f32();

    sync_tray_icon(hwnd, wins, &st_snap);
    let worker_interactive =
        confirm_snap.is_none() && st_snap.worker.is_some() && !st_snap.user_hidden;
    set_hud_interactive(hwnd, wins, confirm_snap.is_some() || worker_interactive);
    if let Some(ref cv) = confirm_snap {
        lock_action_rects().worker_cancel_valid = false;
        render_confirm_hud(hwnd, cv, phase_sec);
        render_edge_aura(wins, "transcribing", st_snap.border_alpha, phase_sec);
    } else {
        lock_confirm_rects().valid = false;
        render_main_hud(hwnd, &st_snap, phase_sec);
        render_edge_aura(wins, &st_snap.state, st_snap.border_alpha, phase_sec);
    }

    let mut halo_active = false;
    if let Some(ref ha) = halo_snap {
        halo_active = render_halo(wins.halo, ha);
        wins.halo_visible = halo_active;
        if !halo_active {
            *lock_halo() = None;
        }
    } else if wins.halo_visible {
        let _ = ShowWindow(wins.halo, SW_HIDE);
        wins.halo_visible = false;
    }

    let waiting_collapse = st_snap
        .finished_at
        .map(|t| t.elapsed() < Duration::from_secs(COLLAPSE_AFTER_DONE_SECS + 1))
        .unwrap_or(false);
    let need_timer = confirm_snap.is_some()
        || is_animated_state(&st_snap.state)
        || st_snap.worker.is_some()
        || halo_active
        || st_snap.border_alpha > 0.015
        || waiting_collapse;

    if need_timer && !wins.anim_running {
        let _ = SetTimer(hwnd, TIMER_ANIM, ANIM_INTERVAL_MS, None);
        wins.anim_running = true;
    } else if !need_timer && wins.anim_running {
        let _ = KillTimer(hwnd, TIMER_ANIM);
        wins.anim_running = false;
    }
}

unsafe extern "system" fn passive_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

unsafe extern "system" fn hud_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HUD_UPDATE | WM_HALO_TRIGGER | WM_CONFIRM_START | WM_TIMER => {
            tick_visuals(hwnd);
            LRESULT(0)
        }
        WM_HALO_CLEAR => {
            *lock_halo() = None;
            tick_visuals(hwnd);
            LRESULT(0)
        }
        WM_HUD_BALLOON => {
            if let Some((title, body)) = lock_balloon().take() {
                if let Some(wins) = GLOBAL_WINDOWS
                    .get_or_init(|| Mutex::new(None))
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    show_tray_balloon(hwnd, wins, &title, &body);
                }
            }
            LRESULT(0)
        }
        WM_TRAY_ICON => {
            let ev = (lp.0 as u32) & 0xFFFF;
            if ev == WM_LBUTTONUP {
                {
                    let mut g = lock_state();
                    g.user_hidden = !g.user_hidden;
                }
                tick_visuals(hwnd);
            } else if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                show_tray_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST_MSG => {
            if wp.0 == PBT_APMRESUMEAUTOMATIC_CODE || wp.0 == PBT_APMRESUMESUSPEND_CODE {
                emit_hud_signal(HudSignal::PowerResume);
            }
            LRESULT(1)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => {
            let rects = *lock_confirm_rects();
            let action_rects = *lock_action_rects();
            if rects.valid || action_rects.worker_cancel_valid {
                let sx = (lp.0 as i32 & 0xFFFF) as i16 as i32;
                let sy = ((lp.0 as i32 >> 16) & 0xFFFF) as i16 as i32;
                let mut wr = RECT::default();
                if GetWindowRect(hwnd, &mut wr).is_ok() {
                    let cx = sx - wr.left;
                    let cy = sy - wr.top;
                    if rects.valid
                        && (point_in_rect(cx, cy, rects.confirm)
                            || point_in_rect(cx, cy, rects.cancel)
                            || point_in_rect(cx, cy, rects.stop))
                    {
                        return LRESULT(HTCLIENT as isize);
                    }
                    if action_rects.worker_cancel_valid
                        && point_in_rect(cx, cy, action_rects.worker_cancel)
                    {
                        return LRESULT(HTCLIENT as isize);
                    }
                }
            }
            LRESULT(HTTRANSPARENT as isize)
        }
        WM_LBUTTONUP => {
            let rects = *lock_confirm_rects();
            let action_rects = *lock_action_rects();
            let cx = (lp.0 as i32 & 0xFFFF) as i16 as i32;
            let cy = ((lp.0 as i32 >> 16) & 0xFFFF) as i16 as i32;
            if rects.valid {
                if point_in_rect(cx, cy, rects.confirm) {
                    let _ = resolve_active_confirm(ConfirmDecision::Confirmed);
                    tick_visuals(hwnd);
                } else if point_in_rect(cx, cy, rects.cancel) {
                    let _ = resolve_active_confirm(ConfirmDecision::Cancelled);
                    tick_visuals(hwnd);
                } else if point_in_rect(cx, cy, rects.stop) {
                    let _ = resolve_active_confirm(ConfirmDecision::Stopped);
                    emit_hud_signal(HudSignal::Stop);
                    tick_visuals(hwnd);
                }
            } else if action_rects.worker_cancel_valid
                && point_in_rect(cx, cy, action_rects.worker_cancel)
            {
                emit_hud_signal(HudSignal::CancelWorkers);
            }
            LRESULT(0)
        }
        WM_DOUBLE_ESC => {
            let _ = resolve_active_confirm(ConfirmDecision::Stopped);
            if let Some(tx) = GLOBAL_SIGNAL_TX
                .get()
                .and_then(|m| m.lock().ok())
                .and_then(|g| g.clone())
            {
                let _ = tx.send(HudSignal::Stop);
            }
            tick_visuals(hwnd);
            LRESULT(0)
        }
        WM_HUD_QUIT => {
            let _ = resolve_active_confirm(ConfirmDecision::Cancelled);
            let _ = KillTimer(hwnd, TIMER_ANIM);
            if let Some(mut wins) = GLOBAL_WINDOWS
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                remove_tray_icon(hwnd, &mut wins);
                let _ = DestroyWindow(wins.halo);
                for eh in wins.edges {
                    let _ = DestroyWindow(eh);
                }
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_PHYSICAL_INPUT => {
            if let Some(tx) = GLOBAL_SIGNAL_TX
                .get()
                .and_then(|m| m.lock().ok())
                .and_then(|g| g.clone())
            {
                let _ = tx.send(HudSignal::Takeover);
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            if let Some(tx) = GLOBAL_SIGNAL_TX
                .get()
                .and_then(|m| m.lock().ok())
                .and_then(|g| g.clone())
            {
                match wp.0 as i32 {
                    HK_STOP => {
                        let _ = resolve_active_confirm(ConfirmDecision::Stopped);
                        let _ = tx.send(HudSignal::Stop);
                        tick_visuals(hwnd);
                    }
                    HK_MUTE => {
                        let _ = tx.send(HudSignal::Mute);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[derive(Clone)]
pub struct HudHandle {
    hwnd: Arc<Mutex<isize>>,
}

impl HudHandle {
    pub fn start(headless: bool, takeover: bool, tx: UnboundedSender<HudSignal>) -> Self {
        let hwnd_slot = Arc::new(Mutex::new(0isize));
        let slot_bg = hwnd_slot.clone();

        {
            let mut st = lock_state();
            *st = HudVisualState {
                headless,
                ..Default::default()
            };
        }
        TAKEOVER_ENABLED.store(takeover, Ordering::SeqCst);
        CONFIRM_ACTIVE.store(false, Ordering::SeqCst);
        LAST_ESC_MS.store(0, Ordering::SeqCst);
        let _ = HOOK_BOOT_TIME.get_or_init(Instant::now);
        *lock_halo() = None;
        *lock_confirm() = None;
        *lock_confirm_rects() = ConfirmButtonRects::default();
        *lock_action_rects() = HudActionRects::default();
        *lock_balloon() = None;
        *GLOBAL_SIGNAL_TX
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(tx);

        std::thread::Builder::new()
            .name("kv-hud".into())
            .spawn(move || unsafe {
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let hinst = GetModuleHandleW(None).unwrap_or_default();

                let cls_hud = w!("KvDiveHudGlassClass");
                let wc_hud = WNDCLASSW {
                    lpfnWndProc: Some(hud_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: cls_hud,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc_hud);

                let cls_aux = w!("KvDiveAuxGlassClass");
                let wc_aux = WNDCLASSW {
                    lpfnWndProc: Some(passive_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: cls_aux,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc_aux);

                let ex = WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST;

                let hud_title = HSTRING::from("KV-Dive HUD");
                let Ok(hwnd) = CreateWindowExW(
                    ex,
                    cls_hud,
                    &hud_title,
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    HWND::default(),
                    None,
                    hinst,
                    None,
                ) else {
                    return;
                };
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

                let halo_title = HSTRING::from("KV-Dive Halo");
                let halo_hwnd = CreateWindowExW(
                    ex,
                    cls_aux,
                    &halo_title,
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    HWND::default(),
                    None,
                    hinst,
                    None,
                )
                .unwrap_or_default();
                if halo_hwnd.0 as isize != 0 {
                    let _ = SetWindowDisplayAffinity(halo_hwnd, WDA_EXCLUDEFROMCAPTURE);
                }

                let edge_title = HSTRING::from("KV-Dive Aura");
                let mut edges = [HWND::default(); 4];
                for slot in &mut edges {
                    if let Ok(eh) = CreateWindowExW(
                        ex,
                        cls_aux,
                        &edge_title,
                        WS_POPUP,
                        0,
                        0,
                        1,
                        1,
                        HWND::default(),
                        None,
                        hinst,
                        None,
                    ) {
                        let _ = SetWindowDisplayAffinity(eh, WDA_EXCLUDEFROMCAPTURE);
                        *slot = eh;
                    }
                }

                *GLOBAL_WINDOWS
                    .get_or_init(|| Mutex::new(None))
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(HudRuntimeWindows {
                    hud: hwnd,
                    halo: halo_hwnd,
                    edges,
                    edges_visible: false,
                    halo_visible: false,
                    interactive: false,
                    anim_running: false,
                    tray_added: false,
                    tray_icon: None,
                    tray_sig: String::new(),
                    boot_at: Instant::now(),
                });

                *slot_bg.lock().unwrap_or_else(|e| e.into_inner()) = hwnd.0 as isize;
                *GLOBAL_HUD_HWND
                    .get_or_init(|| Mutex::new(0))
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = hwnd.0 as isize;

                if !headless {
                    tick_visuals(hwnd);
                }

                // Register Alt+Shift+S (stop) and Alt+Shift+M (mute)
                let mods = HOT_KEY_MODIFIERS(MOD_ALT.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0);
                let _ = RegisterHotKey(hwnd, HK_STOP, mods, b'S' as u32);
                let _ = RegisterHotKey(hwnd, HK_MUTE, mods, b'M' as u32);

                let hk_kb = if takeover || !headless {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook), hinst, 0).ok()
                } else {
                    None
                };
                let hk_ms = if takeover {
                    SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), hinst, 0).ok()
                } else {
                    None
                };

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                let _ = UnregisterHotKey(hwnd, HK_STOP);
                let _ = UnregisterHotKey(hwnd, HK_MUTE);
                if let Some(k) = hk_kb {
                    let _ = UnhookWindowsHookEx(k);
                }
                if let Some(m) = hk_ms {
                    let _ = UnhookWindowsHookEx(m);
                }
            })
            .expect("spawn hud thread");

        Self { hwnd: hwnd_slot }
    }

    fn notify(&self, msg: u32) {
        let h = *self.hwnd.lock().unwrap_or_else(|e| e.into_inner());
        if h != 0 {
            unsafe {
                let _ = PostMessageW(HWND(h as *mut core::ffi::c_void), msg, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn update(&self, ev: &HudEvent) {
        {
            let mut st = lock_state();
            st.state = ev.state.clone();
            st.label = ev.label.clone();
            st.detail = ev.detail.clone();
            if matches!(ev.state.as_str(), "listening" | "preview" | "transcribing") {
                st.finished_at = None;
                st.reply.clear();
                if ev.state == "preview" {
                    st.prompt = ev.detail.clone();
                } else if ev.state == "listening" {
                    st.prompt.clear();
                    st.steps.clear();
                    st.turn_started = Some(Instant::now());
                    st.final_elapsed_ms = None;
                }
            } else if matches!(ev.state.as_str(), "muted" | "takeover") {
                st.turn_started = None;
                st.finished_at = None;
                st.steps.clear();
                st.prompt.clear();
                st.reply.clear();
            }
        }
        self.notify(WM_HUD_UPDATE);
    }

    /// Start tracking a new assistant turn in the expanded live activity card.
    pub fn begin_turn(&self, prompt: &str) {
        {
            let mut st = lock_state();
            st.state = "thinking".into();
            st.label = "思考中".into();
            st.detail.clear();
            st.prompt = prompt.trim().chars().take(48).collect();
            st.reply.clear();
            st.steps.clear();
            st.turn_started = Some(Instant::now());
            st.final_elapsed_ms = None;
            st.finished_at = None;
        }
        self.notify(WM_HUD_UPDATE);
    }

    /// Append a live step into the scrolling activity feed (auto-completing the prior step).
    pub fn push_activity(&self, ev: &ActivityEvent) {
        {
            let mut st = lock_state();
            if let Some(prev) = st.steps.back_mut() {
                prev.done = true;
            }
            match ev.kind {
                ActivityKind::Thinking => {
                    st.state = "thinking".into();
                    st.label = "思考中".into();
                }
                ActivityKind::Observe => {
                    st.state = "thinking".into();
                    st.label = "观察界面".into();
                }
                ActivityKind::Action => {
                    st.state = "acting".into();
                    st.label = "操作中".into();
                }
                ActivityKind::Done => {
                    st.state = "ready".into();
                    st.label = "已完成".into();
                }
                ActivityKind::Info => {}
            }
            st.steps.push_back(StepRow {
                kind: ev.kind,
                elapsed_ms: ev.elapsed_ms,
                summary: ev.summary.clone(),
                done: matches!(ev.kind, ActivityKind::Done),
            });
            while st.steps.len() > 8 {
                st.steps.pop_front();
            }
        }
        self.notify(WM_HUD_UPDATE);
    }

    /// Mark the active turn complete, display the wrapped reply card, and schedule auto-collapse.
    pub fn finish_turn(&self, state: &str, label: &str, reply: &str, elapsed_ms: u64) {
        {
            let mut st = lock_state();
            for row in &mut st.steps {
                row.done = true;
            }
            st.state = state.into();
            st.label = label.into();
            st.detail = if reply.is_empty() {
                "等待语音指令…".into()
            } else {
                reply.chars().take(42).collect()
            };
            st.reply = reply.trim().chars().take(180).collect();
            st.final_elapsed_ms = Some(elapsed_ms);
            st.turn_started = None;
            st.finished_at = Some(Instant::now());
        }
        self.notify(WM_HUD_UPDATE);
    }

    /// Update the integrated slow-brain worker dock strip inside the glass capsule HUD
    /// and system tray tooltip/badge.
    pub fn set_worker_status(&self, status: Option<WorkerHudStatus>) {
        let changed = {
            let mut st = lock_state();
            if st.worker == status {
                false
            } else {
                st.worker = status;
                true
            }
        };
        if changed {
            self.notify(WM_HUD_UPDATE);
        }
    }

    /// Show a native Windows system tray balloon notification (e.g., slow-brain job complete).
    pub fn notify_balloon(&self, title: &str, body: &str) {
        if lock_state().headless {
            return;
        }
        *lock_balloon() = Some((
            title.chars().take(60).collect(),
            body.chars().take(240).collect(),
        ));
        self.notify(WM_HUD_BALLOON);
    }

    /// Flash an anti-aliased expanding click-ripple ring + target box + label pill at `(x, y)`.
    pub fn emit_halo(&self, halo: &HaloTarget) {
        *lock_halo() = Some(HaloAnimState {
            target: halo.clone(),
            started_at: Instant::now(),
        });
        self.notify(WM_HALO_TRIGGER);
    }

    /// Clear any active target highlight overlay (e.g. persistent risky confirmation box).
    pub fn clear_halo(&self) {
        *lock_halo() = None;
        self.notify(WM_HALO_CLEAR);
    }

    /// Display a non-focus-stealing local `Confirm action?` overlay on the HUD (kept under
    /// `WDA_EXCLUDEFROMCAPTURE`) and wait for Confirm / Cancel / Stop / timeout.
    pub async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision {
        let h = *self.hwnd.lock().unwrap_or_else(|e| e.into_inner());
        let headless = lock_state().headless;
        if h == 0 || headless {
            return ConfirmDecision::Cancelled;
        }
        let timeout_secs = req.timeout_secs.clamp(2, 60);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = lock_confirm();
            if let Some(mut prev) = guard.take() {
                if let Some(ptx) = prev.reply.take() {
                    let _ = ptx.send(ConfirmDecision::Cancelled);
                }
            }
            *guard = Some(PendingConfirm {
                view: ConfirmOverlayView {
                    action_label: req.action_label.clone(),
                    detail: req.detail.clone(),
                    deadline: Instant::now() + Duration::from_secs(timeout_secs),
                },
                reply: Some(tx),
            });
            CONFIRM_ACTIVE.store(true, Ordering::SeqCst);
        }
        if let Some(ref target) = req.target {
            self.emit_halo(target);
        }
        self.notify(WM_CONFIRM_START);
        match tokio::time::timeout(Duration::from_secs(timeout_secs + 1), rx).await {
            Ok(Ok(dec)) => dec,
            _ => {
                let _ = resolve_active_confirm(ConfirmDecision::TimedOut);
                self.notify(WM_HUD_UPDATE);
                ConfirmDecision::TimedOut
            }
        }
    }

    /// Return current screen-space `[left, top, right, bottom]` rects for `(Confirm, Cancel, Stop)`
    /// while the interactive local Confirm card is visible (for automated Session 1 GUI verification).
    pub fn confirm_button_rects_screen(&self) -> Option<([i32; 4], [i32; 4], [i32; 4])> {
        let r = *lock_confirm_rects();
        if !r.valid {
            return None;
        }
        let [ox, oy] = r.win_origin;
        let shift = |b: [i32; 4]| [b[0] + ox, b[1] + oy, b[2] + ox, b[3] + oy];
        Some((shift(r.confirm), shift(r.cancel), shift(r.stop)))
    }

    pub fn close(&self) {
        self.notify(WM_HUD_QUIT);
    }
}
