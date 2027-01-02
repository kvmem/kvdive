#![cfg(windows)]

use crate::hud_render::{state_accent, Canvas, Rgba};
use crate::hud_webview::{self, WebViewHudHost};
pub use kv_core::hud_hub::{HudHub, HudSignal};
use kv_core::types::{
    ActivityEvent, ActivityKind, ConfirmDecision, ConfirmRequest, HaloStyle, HaloTarget, HudEvent,
    HudKvMetrics, WorkerHudStatus, HUD_CLICK_PASSTHROUGH_MARGIN_PX, point_overlaps_hud_rect,
    rect_overlaps_hud_rect,
};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    BOOL, COLORREF, HANDLE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
    DrawTextW, GetDC, GetDeviceCaps, GetMonitorInfoW, MonitorFromWindow, ReleaseDC, SelectObject,
    SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    BLENDFUNCTION, DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_EDITCONTROL, DT_END_ELLIPSIS,
    DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, HBITMAP, HDC, HFONT,
    LOGPIXELSX, MONITORINFO, MONITOR_DEFAULTTONEAREST, TRANSPARENT,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_NOREPEAT,
    MOD_SHIFT,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowLongW, GetWindowRect, IsWindow,
    KillTimer, PeekMessageW, PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassW,
    SendMessageTimeoutW, SetForegroundWindow, SetTimer, SetWindowDisplayAffinity, SetWindowLongW,
    SetWindowsHookExW, ShowWindow, SystemParametersInfoW, TrackPopupMenuEx, TranslateMessage,
    UnhookWindowsHookEx, UpdateLayeredWindow, GWL_EXSTYLE, HHOOK, HICON, HTCLIENT, HTTRANSPARENT,
    ICONINFO, KBDLLHOOKSTRUCT, MA_NOACTIVATE, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
    MSLLHOOKSTRUCT, PM_NOREMOVE, SMTO_ABORTIFHUNG, SMTO_BLOCK, SM_CXSCREEN, SM_CYSCREEN,
    SPI_GETWORKAREA, SW_HIDE, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, ULW_ALPHA,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_CONTEXTMENU,
    WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MOUSEACTIVATE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_NULL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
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
const WM_HUD_WHEEL: u32 = WM_APP + 10;
pub(crate) const WM_HUD_SHOW_MENU: u32 = WM_APP + 11;
const WM_HUD_PTT: u32 = WM_APP + 12;
const WM_HUD_VOICE_TOGGLE: u32 = WM_APP + 13;
const WM_HUD_CAPTURE_HIDE: u32 = WM_APP + 14;
const WM_HUD_CLICK_PASSTHROUGH: u32 = WM_APP + 15;
const WM_HOOK_SYNC_MOUSE: u32 = WM_APP + 101;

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
const MENU_TOGGLE_DRAWER: u32 = 1007;
const MENU_SPOTLIGHT: u32 = 1008;
const MENU_AUTOSTART: u32 = 1009;
const MENU_CAPTURE_VISIBLE: u32 = 1010;

const TIMER_ANIM: usize = 101;
const TIMER_PTT_WATCHDOG: usize = 102;
const ANIM_INTERVAL_MS: u32 = 33; // ~30 FPS smooth breathing & ripple animation
const PTT_WATCHDOG_INTERVAL_MS: u32 = 180;
const HALO_DURATION_MS: f32 = 940.0;
const PREVIEW_DURATION_MS: f32 = 760.0;
const ANNOTATE_DURATION_MS: f32 = 3600.0;
const DOUBLE_ESC_WINDOW_MS: u64 = 450;
const COLLAPSE_AFTER_DONE_SECS: u64 = 7;
const MAX_STEP_ROWS: usize = 32;
const MAX_HISTORY_ENTRIES: usize = 6;
const MAX_DRAWER_BODY_CONTENT_DP: f32 = 2400.0;

const VK_MENU_CODE: u32 = 0x12;
const VK_ESCAPE_CODE: u32 = 0x1B;
const VK_SPACE_CODE: u32 = 0x20;
const VK_RCONTROL_CODE: u32 = 0xA3;
const VK_LMENU_CODE: u32 = 0xA4;
const VK_RMENU_CODE: u32 = 0xA5;

/// Parse `DIVE_PTT_KEY` into `(Option<vk_code>, display_label)`.
/// Defaults to Right Ctrl (`0xA3`), which has zero menu-bar focus side effects on Windows.
pub(crate) fn resolve_ptt_key_from_str(raw: &str) -> (Option<u32>, String) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "0" | "disabled" => (None, "未启用".into()),
        "ralt" | "rightalt" | "right_alt" | "right-alt" => (Some(VK_RMENU_CODE), "右Alt".into()),
        "f2" => (Some(0x71), "F2".into()),
        "f8" => (Some(0x77), "F8".into()),
        "f9" => (Some(0x78), "F9".into()),
        "pause" => (Some(0x13), "Pause".into()),
        "scrolllock" | "scroll" => (Some(0x91), "ScrollLock".into()),
        "capslock" | "caps" => (Some(0x14), "CapsLock".into()),
        _ => (Some(VK_RCONTROL_CODE), "右Ctrl".into()),
    }
}

pub(crate) fn resolve_ptt_key_env() -> (Option<u32>, String) {
    let raw = std::env::var("DIVE_PTT_KEY").unwrap_or_default();
    resolve_ptt_key_from_str(&raw)
}

/// Install `WH_KEYBOARD_LL` whenever voice/HUD/takeover is active unless explicitly disabled
/// via `DIVE_LL_HOOKS=0`.
#[inline]
fn should_install_keyboard_hook(
    ll_hooks_enabled: bool,
    takeover_enabled: bool,
    headless: bool,
    ptt_key_enabled: bool,
) -> bool {
    ll_hooks_enabled && (takeover_enabled || !headless || ptt_key_enabled)
}

/// Parse `DIVE_LL_HOOKS` escape hatch (`0`/`false`/`off`/`no`/`disabled` disables low-level hooks).
fn parse_ll_hooks_enabled_from_str(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    !matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no" | "disabled"
    )
}

fn resolve_ll_hooks_enabled_env() -> bool {
    let raw = std::env::var("DIVE_LL_HOOKS").unwrap_or_default();
    parse_ll_hooks_enabled_from_str(&raw)
}

/// Only filter synthetic events injected by KV-Dive itself (`KVDIVE_INPUT_EXTRA_INFO`), so
/// remote-desktop `SendInput()` tools (e.g. UU Remote / ToDesk / RDP) still work with
/// `Alt+V` voice controls, Double-Esc, and active-turn physical takeover.
#[inline]
fn is_self_injected_input(extra_info: usize) -> bool {
    extra_info == crate::KVDIVE_INPUT_EXTRA_INFO
}

/// Emit `WM_PHYSICAL_INPUT` only while takeover is enabled, an agent turn is actively running,
/// and no confirmation dialog is currently waiting on user pointer interaction.
#[inline]
fn should_emit_physical_takeover(
    takeover_enabled: bool,
    agent_active: bool,
    confirm_active: bool,
) -> bool {
    takeover_enabled && agent_active && !confirm_active
}

/// Install `WH_MOUSE_LL` strictly on demand: only when an active turn needs takeover monitoring
/// or when the legacy GDI pinned drawer needs mouse-wheel forwarding.
#[inline]
fn should_install_mouse_hook(
    ll_hooks_enabled: bool,
    takeover_enabled: bool,
    agent_active: bool,
    webview_active: bool,
    drawer_pinned: bool,
) -> bool {
    if !ll_hooks_enabled {
        return false;
    }
    (takeover_enabled && agent_active) || (!webview_active && drawer_pinned)
}

const HK_STOP: i32 = 1;
const HK_MUTE: i32 = 2;
const HK_SPOTLIGHT: i32 = 3;

use crate::hud_state::{
    build_copyable_text, is_active_work_state, is_animated_state, point_in_rect,
    resolve_drawer_view, ConfirmButtonRects, ConfirmOverlayView, HaloAnimState, HistoryEntry,
    HudActionRects, HudVisualState, PendingConfirm, StepRow,
};

struct HudRuntimeWindows {
    halo: HWND,
    edges: [HWND; 4],
    edges_visible: bool,
    halo_visible: bool,
    legacy_hud_visible: bool,
    interactive: bool,
    anim_running: bool,
    tray_added: bool,
    tray_icon: Option<HICON>,
    tray_sig: String,
    boot_at: Instant,
}

static HUD_HWND_ATOMIC: AtomicIsize = AtomicIsize::new(0);
static HALO_HWND_ATOMIC: AtomicIsize = AtomicIsize::new(0);
static EDGE_HWNDS_ATOMIC: [AtomicIsize; 4] = [
    AtomicIsize::new(0),
    AtomicIsize::new(0),
    AtomicIsize::new(0),
    AtomicIsize::new(0),
];
static HUD_SCREEN_RECT_ATOMIC: [AtomicI32; 4] = [
    AtomicI32::new(0),
    AtomicI32::new(0),
    AtomicI32::new(0),
    AtomicI32::new(0),
];
static GLOBAL_HUD_STATE: OnceLock<Mutex<HudVisualState>> = OnceLock::new();
static GLOBAL_HALO_STATE: OnceLock<Mutex<Option<HaloAnimState>>> = OnceLock::new();
static GLOBAL_CONFIRM_STATE: OnceLock<Mutex<Option<PendingConfirm>>> = OnceLock::new();
static GLOBAL_CONFIRM_RECTS: OnceLock<Mutex<ConfirmButtonRects>> = OnceLock::new();
static GLOBAL_ACTION_RECTS: OnceLock<Mutex<HudActionRects>> = OnceLock::new();
static GLOBAL_HUD_HUB: OnceLock<Mutex<Option<HudHub>>> = OnceLock::new();
static GLOBAL_BALLOON: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();

thread_local! {
    static WV_HOST: RefCell<Option<WebViewHudHost>> = const { RefCell::new(None) };
}
static GLOBAL_SIGNAL_TX: OnceLock<Mutex<Option<UnboundedSender<HudSignal>>>> = OnceLock::new();
static GLOBAL_WINDOWS: OnceLock<Mutex<Option<HudRuntimeWindows>>> = OnceLock::new();
static HOOK_BOOT_TIME: OnceLock<Instant> = OnceLock::new();
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static HOOK_SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static LL_HOOKS_ALLOWED: AtomicBool = AtomicBool::new(true);
static AGENT_ACTIVE: AtomicBool = AtomicBool::new(false);
static USER_INTERRUPT_EPOCH: AtomicU64 = AtomicU64::new(0);
static LAST_ESC_MS: AtomicU64 = AtomicU64::new(0);
static TAKEOVER_ENABLED: AtomicBool = AtomicBool::new(false);
static CONFIRM_ACTIVE: AtomicBool = AtomicBool::new(false);
static DRAWER_PINNED: AtomicBool = AtomicBool::new(false);
static HUD_UPDATE_QUEUED: AtomicBool = AtomicBool::new(false);
static PENDING_WHEEL_DELTA: AtomicI32 = AtomicI32::new(0);
/// 0 = disabled (text-only), 1 = session/continuous tap toggle (Alt+V), 2 = hold-to-talk PTT (Alt+V).
static VOICE_HOTKEY_MODE: AtomicU8 = AtomicU8::new(0);
static VOICE_TOGGLE_DOWN: AtomicBool = AtomicBool::new(false);
/// Single-key global hold-to-talk VK code (`DIVE_PTT_KEY`, default `VK_RCONTROL = 0xA3`; `0` = off).
static PTT_VK_CODE: AtomicU32 = AtomicU32::new(VK_RCONTROL_CODE);
/// True while the configured `DIVE_PTT_KEY` single-key PTT is physically held down.
static PTT_HELD: AtomicBool = AtomicBool::new(false);
/// True while the `Alt+V` PTT chord (in `VoiceMode::Ptt`) is held down.
static ALT_V_PTT_HELD: AtomicBool = AtomicBool::new(false);
static HUD_CAPTURE_VISIBLE: AtomicBool = AtomicBool::new(true);
static TEMP_CAPTURE_HIDE_DEPTH: AtomicU32 = AtomicU32::new(0);
static TEMP_CLICK_PASSTHROUGH_DEPTH: AtomicU32 = AtomicU32::new(0);

fn lock_windows() -> std::sync::MutexGuard<'static, Option<HudRuntimeWindows>> {
    GLOBAL_WINDOWS
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn clear_hwnd_atomics(hud_hwnd: HWND) {
    if HUD_HWND_ATOMIC
        .compare_exchange(
            hud_hwnd.0 as isize,
            0,
            Ordering::SeqCst,
            Ordering::Relaxed,
        )
        .is_ok()
    {
        HALO_HWND_ATOMIC.store(0, Ordering::Release);
        for slot in &EDGE_HWNDS_ATOMIC {
            slot.store(0, Ordering::Release);
        }
    }
}

fn request_mouse_hook_sync() {
    let tid = HOOK_THREAD_ID.load(Ordering::Acquire);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_HOOK_SYNC_MOUSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn set_agent_active(active: bool) {
    let prev = AGENT_ACTIVE.swap(active, Ordering::SeqCst);
    if prev != active {
        request_mouse_hook_sync();
    }
}

pub(crate) fn is_agent_active() -> bool {
    AGENT_ACTIVE.load(Ordering::Acquire)
}

pub(crate) fn user_interrupt_epoch() -> u64 {
    USER_INTERRUPT_EPOCH.load(Ordering::Acquire)
}

#[inline]
fn bump_user_interrupt_epoch() {
    USER_INTERRUPT_EPOCH.fetch_add(1, Ordering::SeqCst);
}

fn stop_input_hook_thread() {
    HOOK_SHUTDOWN_REQUESTED.store(true, Ordering::Release);
    let tid = HOOK_THREAD_ID.load(Ordering::Acquire);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe fn sync_mouse_hook_on_thread(hinst: HMODULE, hk_ms: &mut Option<HHOOK>) {
    let want = should_install_mouse_hook(
        LL_HOOKS_ALLOWED.load(Ordering::Acquire),
        TAKEOVER_ENABLED.load(Ordering::Acquire),
        AGENT_ACTIVE.load(Ordering::Acquire),
        hud_webview::is_webview_active(),
        DRAWER_PINNED.load(Ordering::Acquire),
    );
    if want && hk_ms.is_none() {
        *hk_ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), hinst, 0).ok();
    } else if !want {
        if let Some(m) = hk_ms.take() {
            let _ = UnhookWindowsHookEx(m);
        }
    }
}

fn spawn_input_hook_thread() -> Option<std::thread::JoinHandle<()>> {
    HOOK_SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<u32>(1);
    let handle = std::thread::Builder::new()
        .name("kv-input-hook".into())
        .spawn(move || unsafe {
            // Pure minimal Win32 message thread: NO COM, NO WebView2, NO tray/GDI/menu, NO locks.
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
            let tid = GetCurrentThreadId();
            HOOK_THREAD_ID.store(tid, Ordering::Release);
            let _ = ready_tx.send(tid);

            if HOOK_SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                let _ = HOOK_THREAD_ID.compare_exchange(
                    tid,
                    0,
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                );
                return;
            }

            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let hk_kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook), hinst, 0).ok();
            let mut hk_ms: Option<HHOOK> = None;
            sync_mouse_hook_on_thread(hinst, &mut hk_ms);

            while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                if msg.message == WM_HOOK_SYNC_MOUSE {
                    sync_mouse_hook_on_thread(hinst, &mut hk_ms);
                }
            }

            if let Some(m) = hk_ms.take() {
                let _ = UnhookWindowsHookEx(m);
            }
            if let Some(k) = hk_kb {
                let _ = UnhookWindowsHookEx(k);
            }
            let _ =
                HOOK_THREAD_ID.compare_exchange(tid, 0, Ordering::SeqCst, Ordering::Relaxed);
        })
        .ok()?;
    let _ = ready_rx.recv_timeout(Duration::from_millis(500));
    Some(handle)
}

/// Parse `DIVE_HUD_CAPTURE_VISIBLE` / `DIVE_CAPTURE_VISIBLE` (`0`/`false`/`off`/`no`/`disabled`
/// keeps the HUD permanently hidden from screen capture via `WDA_EXCLUDEFROMCAPTURE`).
fn parse_capture_visible_from_str(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    !matches!(low.as_str(), "0" | "false" | "off" | "no" | "disabled")
}

/// Resolve initial HUD capture visibility from `DIVE_HUD_CAPTURE_VISIBLE` (preferred) or
/// `DIVE_CAPTURE_VISIBLE`, defaulting to `true` so OBS / screen recording / remote-desktop tools
/// can see the floating HUD while KV-Dive's own GDI screenshots hide it transiently via RAII.
fn resolve_capture_visible_from_opts(
    hud_capture_visible: Option<&str>,
    capture_visible: Option<&str>,
) -> bool {
    if let Some(v) = hud_capture_visible.map(str::trim).filter(|s| !s.is_empty()) {
        return parse_capture_visible_from_str(v);
    }
    if let Some(v) = capture_visible.map(str::trim).filter(|s| !s.is_empty()) {
        return parse_capture_visible_from_str(v);
    }
    true
}

fn resolve_capture_visible_env() -> bool {
    let hud_val = std::env::var("DIVE_HUD_CAPTURE_VISIBLE").ok();
    let short_val = std::env::var("DIVE_CAPTURE_VISIBLE").ok();
    resolve_capture_visible_from_opts(hud_val.as_deref(), short_val.as_deref())
}

#[inline]
fn should_exclude_hud_from_capture(capture_visible: bool, temp_hide_depth: u32) -> bool {
    !capture_visible || temp_hide_depth > 0
}

pub(crate) fn initial_capture_excluded() -> bool {
    !HUD_CAPTURE_VISIBLE.load(Ordering::Relaxed)
}

unsafe fn apply_hud_display_affinity(excluded: bool) {
    let aff = if excluded {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    let hud_raw = HUD_HWND_ATOMIC.load(Ordering::Acquire);
    if hud_raw != 0 {
        let _ = SetWindowDisplayAffinity(HWND(hud_raw as *mut core::ffi::c_void), aff);
    }
    let halo_raw = HALO_HWND_ATOMIC.load(Ordering::Acquire);
    if halo_raw != 0 {
        let _ = SetWindowDisplayAffinity(HWND(halo_raw as *mut core::ffi::c_void), aff);
    }
    for slot in &EDGE_HWNDS_ATOMIC {
        let eh_raw = slot.load(Ordering::Acquire);
        if eh_raw != 0 {
            let _ = SetWindowDisplayAffinity(HWND(eh_raw as *mut core::ffi::c_void), aff);
        }
    }
    WV_HOST.with(|cell| {
        if let Ok(b) = cell.try_borrow() {
            if let Some(wv) = b.as_ref() {
                wv.set_capture_excluded(excluded);
            }
        }
    });
}

fn post_restore_capture_visibility() {
    let h = HUD_HWND_ATOMIC.load(Ordering::Acquire);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(h as *mut core::ffi::c_void),
                WM_HUD_CAPTURE_HIDE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// RAII guard that briefly applies `WDA_EXCLUDEFROMCAPTURE` to all KV-Dive HUD/overlay windows
/// while our own GDI screen capture reads the desktop, then immediately restores remote-desktop
/// and screen-recording visibility (`WDA_NONE`) when dropped.
pub(crate) struct CaptureExcludeGuard {
    engaged: bool,
    depth: &'static AtomicU32,
    on_restore: fn(),
}

fn begin_capture_exclusion_with(
    capture_visible: bool,
    has_hwnd: bool,
    depth: &'static AtomicU32,
    on_hide: impl FnOnce(),
    on_restore: fn(),
) -> CaptureExcludeGuard {
    if !capture_visible || !has_hwnd {
        return CaptureExcludeGuard {
            engaged: false,
            depth,
            on_restore,
        };
    }
    if depth.fetch_add(1, Ordering::SeqCst) == 0 {
        on_hide();
    }
    CaptureExcludeGuard {
        engaged: true,
        depth,
        on_restore,
    }
}

impl CaptureExcludeGuard {
    pub(crate) fn is_engaged(&self) -> bool {
        self.engaged
    }
}

/// Return the live HUD screen rectangle `[left, top, right, bottom]` when a HUD window exists.
pub(crate) fn current_hud_screen_rect() -> Option<[i32; 4]> {
    if HUD_HWND_ATOMIC.load(Ordering::Acquire) == 0 {
        return None;
    }
    let rect = load_hud_screen_rect();
    if rect[2] > rect[0] && rect[3] > rect[1] {
        Some(rect)
    } else {
        None
    }
}

#[allow(dead_code)]
pub(crate) fn begin_capture_exclusion() -> CaptureExcludeGuard {
    begin_capture_exclusion_for_rect(None)
}

/// Skip the expensive `SendMessageTimeoutW + DwmFlush()` vsync stall (4–17 ms) whenever the
/// requested capture rectangle does not overlap the live HUD window rectangle.
pub(crate) fn begin_capture_exclusion_for_rect(capture_rect: Option<[i32; 4]>) -> CaptureExcludeGuard {
    let capture_visible = HUD_CAPTURE_VISIBLE.load(Ordering::Relaxed);
    let h = HUD_HWND_ATOMIC.load(Ordering::Acquire);
    let overlaps_hud = match (capture_rect, current_hud_screen_rect()) {
        (Some(cr), Some(hr)) => {
            let padded = [hr[0] - 4, hr[1] - 4, hr[2] + 4, hr[3] + 4];
            kv_core::types::rect_intersects(cr, padded)
        }
        _ => true,
    };
    begin_capture_exclusion_with(
        capture_visible && overlaps_hud,
        h != 0,
        &TEMP_CAPTURE_HIDE_DEPTH,
        || unsafe {
            let mut res: usize = 0;
            let _ = SendMessageTimeoutW(
                HWND(h as *mut core::ffi::c_void),
                WM_HUD_CAPTURE_HIDE,
                WPARAM(1),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                120,
                Some(&mut res),
            );
            let _ = DwmFlush();
        },
        post_restore_capture_visibility,
    )
}

impl Drop for CaptureExcludeGuard {
    fn drop(&mut self) {
        if !self.engaged {
            return;
        }
        if self.depth.fetch_sub(1, Ordering::SeqCst) == 1 {
            (self.on_restore)();
        }
    }
}

unsafe fn apply_hud_click_passthrough(hwnd: HWND, active: bool) {
    if hud_webview::is_webview_active() {
        WV_HOST.with(|cell| {
            if let Ok(b) = cell.try_borrow() {
                if let Some(wv) = b.as_ref() {
                    wv.set_click_passthrough(active);
                }
            }
        });
    } else {
        let want_interactive =
            !active && (CONFIRM_ACTIVE.load(Ordering::Acquire) || !lock_state().user_hidden);
        set_hud_interactive(hwnd, want_interactive);
    }
}

fn post_restore_click_passthrough() {
    // Allow the target window a brief settle window to process the final WM_LBUTTONUP /
    // WM_RBUTTONUP from SendInput before restoring the always-on-top HUD card.
    std::thread::sleep(Duration::from_millis(12));
    let h = HUD_HWND_ATOMIC.load(Ordering::Acquire);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(h as *mut core::ffi::c_void),
                WM_HUD_CLICK_PASSTHROUGH,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// RAII guard that temporarily makes KV-Dive's own HUD click-through (or briefly hidden for
/// WebView2) ONLY when an automated click, drag, or stroke overlaps the active HUD screen
/// rectangle (with a small margin), and restores the HUD cleanly on Drop.
///
/// Zero overhead when the pointer target does not overlap the HUD or when headless/hidden.
/// Never bypasses an active Confirm modal (`CONFIRM_ACTIVE`).
pub(crate) struct HudClickPassthroughGuard {
    engaged: bool,
    depth: &'static AtomicU32,
    on_restore: fn(),
}

fn begin_click_passthrough_with(
    overlaps_hud: bool,
    has_hwnd: bool,
    confirm_active: bool,
    depth: &'static AtomicU32,
    on_enter: impl FnOnce(),
    on_restore: fn(),
) -> HudClickPassthroughGuard {
    if !overlaps_hud || !has_hwnd || confirm_active {
        return HudClickPassthroughGuard {
            engaged: false,
            depth,
            on_restore,
        };
    }
    if depth.fetch_add(1, Ordering::SeqCst) == 0 {
        on_enter();
    }
    HudClickPassthroughGuard {
        engaged: true,
        depth,
        on_restore,
    }
}

fn engage_click_passthrough_for_overlap(overlaps_hud: bool) -> HudClickPassthroughGuard {
    let h = HUD_HWND_ATOMIC.load(Ordering::Acquire);
    let confirm_active = CONFIRM_ACTIVE.load(Ordering::Acquire);
    begin_click_passthrough_with(
        overlaps_hud,
        h != 0,
        confirm_active,
        &TEMP_CLICK_PASSTHROUGH_DEPTH,
        || unsafe {
            let mut res: usize = 0;
            let _ = SendMessageTimeoutW(
                HWND(h as *mut core::ffi::c_void),
                WM_HUD_CLICK_PASSTHROUGH,
                WPARAM(1),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                120,
                Some(&mut res),
            );
            let _ = DwmFlush();
            std::thread::sleep(Duration::from_millis(18));
        },
        post_restore_click_passthrough,
    )
}

/// Temporarily pass clicks through the active HUD if screen coordinate `(x, y)` overlaps it.
pub(crate) fn with_hud_click_passthrough_for_point(x: i32, y: i32) -> HudClickPassthroughGuard {
    let overlaps = current_hud_screen_rect().is_some_and(|hr| {
        point_overlaps_hud_rect(x, y, hr, HUD_CLICK_PASSTHROUGH_MARGIN_PX)
    });
    engage_click_passthrough_for_overlap(overlaps)
}

/// Temporarily pass pointer events through the active HUD if drag/stroke bounding box
/// `(x1, y1)..(x2, y2)` overlaps it.
pub(crate) fn with_hud_click_passthrough_for_rect(
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
) -> HudClickPassthroughGuard {
    let overlaps = current_hud_screen_rect().is_some_and(|hr| {
        rect_overlaps_hud_rect(x1, y1, x2, y2, hr, HUD_CLICK_PASSTHROUGH_MARGIN_PX)
    });
    engage_click_passthrough_for_overlap(overlaps)
}

impl Drop for HudClickPassthroughGuard {
    fn drop(&mut self) {
        if !self.engaged {
            return;
        }
        if self.depth.fetch_sub(1, Ordering::SeqCst) == 1 {
            (self.on_restore)();
        }
    }
}

unsafe impl Send for HudRuntimeWindows {}

fn lock_action_rects() -> std::sync::MutexGuard<'static, HudActionRects> {
    GLOBAL_ACTION_RECTS
        .get_or_init(|| Mutex::new(HudActionRects::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn update_hud_screen_rect(rect: [i32; 4]) {
    HUD_SCREEN_RECT_ATOMIC[0].store(rect[0], Ordering::Relaxed);
    HUD_SCREEN_RECT_ATOMIC[1].store(rect[1], Ordering::Relaxed);
    HUD_SCREEN_RECT_ATOMIC[2].store(rect[2], Ordering::Relaxed);
    HUD_SCREEN_RECT_ATOMIC[3].store(rect[3], Ordering::Release);
}

fn load_hud_screen_rect() -> [i32; 4] {
    let b = HUD_SCREEN_RECT_ATOMIC[3].load(Ordering::Acquire);
    let l = HUD_SCREEN_RECT_ATOMIC[0].load(Ordering::Relaxed);
    let t = HUD_SCREEN_RECT_ATOMIC[1].load(Ordering::Relaxed);
    let r = HUD_SCREEN_RECT_ATOMIC[2].load(Ordering::Relaxed);
    [l, t, r, b]
}

pub(crate) fn set_webview_confirm_rects(
    confirm: [i32; 4],
    cancel: [i32; 4],
    stop: [i32; 4],
    win_origin: [i32; 2],
) {
    *lock_confirm_rects() = ConfirmButtonRects {
        confirm,
        cancel,
        stop,
        win_origin,
        valid: true,
    };
}

fn lock_hub() -> std::sync::MutexGuard<'static, Option<HudHub>> {
    GLOBAL_HUD_HUB
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn is_point_in_hud_screen(sx: i32, sy: i32) -> bool {
    let r = load_hud_screen_rect();
    r[2] > r[0] && r[3] > r[1] && point_in_rect(sx, sy, r)
}

pub(crate) unsafe fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * std::mem::size_of::<u16>();
    let mut opened = false;
    for _ in 0..3 {
        if OpenClipboard(hwnd).is_ok() {
            opened = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if !opened {
        return false;
    }
    let ok = (|| -> bool {
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, bytes);
        let _ = GlobalUnlock(hmem);
        SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(hmem.0)).is_ok()
    })();
    let _ = CloseClipboard();
    ok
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

unsafe fn sync_tray_icon(hwnd: HWND, st: &HudVisualState) {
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
    let already_added = {
        let guard = lock_windows();
        let Some(wins) = guard.as_ref() else {
            return;
        };
        if wins.tray_added && wins.tray_sig == sig {
            return;
        }
        wins.tray_added
    };
    // Perform icon creation and cross-process Shell_NotifyIconW with ZERO mutexes held.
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
    let ok = if !already_added {
        Shell_NotifyIconW(NIM_ADD, &nid).as_bool()
    } else {
        Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool()
    };
    let icon_to_destroy = if ok {
        let mut guard = lock_windows();
        if let Some(wins) = guard.as_mut() {
            wins.tray_added = true;
            wins.tray_sig = sig;
            wins.tray_icon.replace(new_icon.unwrap_or_default())
        } else {
            new_icon
        }
    } else {
        new_icon
    };
    if let Some(ic) = icon_to_destroy {
        if !ic.is_invalid() {
            let _ = DestroyIcon(ic);
        }
    }
}

unsafe fn show_tray_balloon(hwnd: HWND, title: &str, body: &str) {
    let tray_added = lock_windows()
        .as_ref()
        .map(|w| w.tray_added)
        .unwrap_or(false);
    if !tray_added {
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

    let h_sp = HSTRING::from("快捷指令栏 (Alt+Space)");
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_SPOTLIGHT as usize,
        PCWSTR(h_sp.as_ptr()),
    );

    let drawer_label = if st.drawer_pinned {
        "收起详情面板"
    } else {
        "展开详情面板"
    };
    let h_drawer = HSTRING::from(drawer_label);
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_TOGGLE_DRAWER as usize,
        PCWSTR(h_drawer.as_ptr()),
    );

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

    let cap_vis = HUD_CAPTURE_VISIBLE.load(Ordering::Relaxed);
    let h_cap_vis = HSTRING::from("允许远程桌面 / 录屏显示浮窗");
    let cap_vis_flags = if cap_vis {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let _ = AppendMenuW(
        hmenu,
        cap_vis_flags,
        MENU_CAPTURE_VISIBLE as usize,
        PCWSTR(h_cap_vis.as_ptr()),
    );

    let h_ws = HSTRING::from("打开慢脑工作区");
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_OPEN_WORKSPACE as usize,
        PCWSTR(h_ws.as_ptr()),
    );

    let auto_on = crate::win_system::is_autostart_enabled();
    let h_auto = HSTRING::from("开机自动启动");
    let auto_flags = if auto_on {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let _ = AppendMenuW(
        hmenu,
        auto_flags,
        MENU_AUTOSTART as usize,
        PCWSTR(h_auto.as_ptr()),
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
    let prev_fg = GetForegroundWindow();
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
    if GetForegroundWindow() == hwnd
        && prev_fg.0 as isize != 0
        && prev_fg != hwnd
        && IsWindow(prev_fg).as_bool()
    {
        let _ = SetForegroundWindow(prev_fg);
    }

    match chosen.0 as u32 {
        MENU_MUTE => emit_hud_signal(HudSignal::Mute),
        MENU_STOP => {
            bump_user_interrupt_epoch();
            set_agent_active(false);
            let _ = resolve_active_confirm(ConfirmDecision::Stopped);
            emit_hud_signal(HudSignal::Stop);
            tick_visuals(hwnd);
        }
        MENU_CANCEL_WORKER => emit_hud_signal(HudSignal::CancelWorkers),
        MENU_SPOTLIGHT => {
            {
                let mut g = lock_state();
                g.user_hidden = false;
            }
            if let Some(hub) = lock_hub().as_ref() {
                hub.toggle_spotlight();
            }
            tick_visuals(hwnd);
        }
        MENU_TOGGLE_DRAWER => {
            let next_open = {
                let mut g = lock_state();
                g.user_hidden = false;
                g.drawer_pinned = !g.drawer_pinned;
                g.scroll_y = 0;
                if !g.drawer_pinned {
                    g.selected_history = None;
                }
                g.drawer_pinned
            };
            if let Some(hub) = lock_hub().as_ref() {
                hub.set_drawer_open(next_open);
            }
            tick_visuals(hwnd);
        }
        MENU_TOGGLE_HUD => {
            {
                let mut g = lock_state();
                g.user_hidden = !g.user_hidden;
            }
            tick_visuals(hwnd);
        }
        MENU_CAPTURE_VISIBLE => {
            let next = !HUD_CAPTURE_VISIBLE.load(Ordering::SeqCst);
            HUD_CAPTURE_VISIBLE.store(next, Ordering::SeqCst);
            let excluded = should_exclude_hud_from_capture(
                next,
                TEMP_CAPTURE_HIDE_DEPTH.load(Ordering::Acquire),
            );
            apply_hud_display_affinity(excluded);
        }
        MENU_OPEN_WORKSPACE => emit_hud_signal(HudSignal::OpenWorkspace),
        MENU_AUTOSTART => emit_hud_signal(HudSignal::ToggleAutostart),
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
    if let Some(hub) = lock_hub().as_ref() {
        hub.clear_confirm();
    }
    if let Some(mut pc) = taken {
        if let Some(tx) = pc.reply.take() {
            let _ = tx.send(decision);
        }
        let (st_str, lbl_str, det_str) = {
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
            (st.state.clone(), st.label.clone(), st.detail.clone())
        };
        set_agent_active(decision == ConfirmDecision::Confirmed);
        if let Some(hub) = lock_hub().as_ref() {
            hub.update(&HudEvent {
                state: st_str,
                label: lbl_str,
                detail: det_str,
                sound: false,
                tts: String::new(),
            });
        }
        *lock_halo() = None;
        true
    } else {
        false
    }
}

unsafe fn set_hud_interactive(hwnd: HWND, interactive: bool) {
    let unchanged = lock_windows()
        .as_ref()
        .map(|w| w.interactive == interactive)
        .unwrap_or(true);
    if unchanged {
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
    if let Some(wins) = lock_windows().as_mut() {
        wins.interactive = interactive;
    }
}

unsafe extern "system" fn kb_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let msg = wp.0 as u32;
    let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
    if code == 0 && lp.0 != 0 && (is_down || is_up) {
        let info = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        if !is_self_injected_input(info.dwExtraInfo) {
            let hud_h = HUD_HWND_ATOMIC.load(Ordering::Acquire);
            if hud_h != 0 {
                let hk_mode = VOICE_HOTKEY_MODE.load(Ordering::Relaxed);
                // Global single-key hold-to-talk (`DIVE_PTT_KEY`, default Right Ctrl = 0xA3).
                // Active in all voice modes (including default Session standby and Ptt),
                // alongside `Alt+V`, without menu-bar focus side effects or takeover interference.
                let ptt_vk = PTT_VK_CODE.load(Ordering::Relaxed);
                if hk_mode != 0 && ptt_vk != 0 && info.vkCode == ptt_vk {
                    if is_down {
                        if !PTT_HELD.swap(true, Ordering::SeqCst)
                            && !ALT_V_PTT_HELD.load(Ordering::Acquire)
                        {
                            let _ = PostMessageW(
                                HWND(hud_h as *mut core::ffi::c_void),
                                WM_HUD_PTT,
                                WPARAM(1),
                                LPARAM(0),
                            );
                        }
                    } else if PTT_HELD.swap(false, Ordering::SeqCst)
                        && !ALT_V_PTT_HELD.load(Ordering::Acquire)
                    {
                        let _ = PostMessageW(
                            HWND(hud_h as *mut core::ffi::c_void),
                            WM_HUD_PTT,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                    return CallNextHookEx(HHOOK::default(), code, wp, lp);
                }

                // Global Alt+V voice hotkey:
                // - mode 1 (session/continuous): single tap toggles voice session (Standby <-> Active).
                // - mode 2 (ptt): hold Alt+V to talk, release to finish (coexists with DIVE_PTT_KEY).
                if hk_mode == 1 {
                    let is_v = info.vkCode == b'V' as u32;
                    let is_alt = matches!(info.vkCode, VK_MENU_CODE | VK_LMENU_CODE | VK_RMENU_CODE);
                    let alt_down = (info.flags.0 & 0x20) != 0;
                    if is_down && is_v && alt_down {
                        if !VOICE_TOGGLE_DOWN.swap(true, Ordering::SeqCst) {
                            let _ = PostMessageW(
                                HWND(hud_h as *mut core::ffi::c_void),
                                WM_HUD_VOICE_TOGGLE,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                        return LRESULT(1);
                    }
                    if is_up && VOICE_TOGGLE_DOWN.load(Ordering::Relaxed) && (is_v || is_alt) {
                        VOICE_TOGGLE_DOWN.store(false, Ordering::SeqCst);
                        if is_v {
                            return LRESULT(1);
                        }
                    }
                } else if hk_mode == 2 {
                    let is_v = info.vkCode == b'V' as u32;
                    let is_alt = matches!(info.vkCode, VK_MENU_CODE | VK_LMENU_CODE | VK_RMENU_CODE);
                    let alt_down = (info.flags.0 & 0x20) != 0;
                    if is_down && is_v && alt_down {
                        if !ALT_V_PTT_HELD.swap(true, Ordering::SeqCst)
                            && !PTT_HELD.load(Ordering::Acquire)
                        {
                            let _ = PostMessageW(
                                HWND(hud_h as *mut core::ffi::c_void),
                                WM_HUD_PTT,
                                WPARAM(1),
                                LPARAM(0),
                            );
                        }
                        return LRESULT(1);
                    }
                    if is_up && ALT_V_PTT_HELD.load(Ordering::Relaxed) && (is_v || is_alt) {
                        if ALT_V_PTT_HELD.swap(false, Ordering::SeqCst)
                            && !PTT_HELD.load(Ordering::Acquire)
                        {
                            let _ = PostMessageW(
                                HWND(hud_h as *mut core::ffi::c_void),
                                WM_HUD_PTT,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                        if is_v {
                            return LRESULT(1);
                        }
                    }
                    if is_down && (is_alt || ALT_V_PTT_HELD.load(Ordering::Relaxed)) {
                        return CallNextHookEx(HHOOK::default(), code, wp, lp);
                    }
                }
                if is_down {
                    // Double-Escape instant stop (Esc x2 within 450 ms)
                    if info.vkCode == VK_ESCAPE_CODE {
                        if let Some(boot) = HOOK_BOOT_TIME.get() {
                            let now = boot.elapsed().as_millis() as u64;
                            let prev = LAST_ESC_MS.swap(now, Ordering::SeqCst);
                            if prev > 0 && now.saturating_sub(prev) <= DOUBLE_ESC_WINDOW_MS {
                                LAST_ESC_MS.store(0, Ordering::SeqCst);
                                bump_user_interrupt_epoch();
                                let _ = PostMessageW(
                                    HWND(hud_h as *mut core::ffi::c_void),
                                    WM_DOUBLE_ESC,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                                return CallNextHookEx(HHOOK::default(), code, wp, lp);
                            }
                        }
                    }
                    if should_emit_physical_takeover(
                        TAKEOVER_ENABLED.load(Ordering::Relaxed),
                        AGENT_ACTIVE.load(Ordering::Relaxed),
                        CONFIRM_ACTIVE.load(Ordering::Relaxed),
                    ) {
                        bump_user_interrupt_epoch();
                        let _ = PostMessageW(
                            HWND(hud_h as *mut core::ffi::c_void),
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
        if !is_self_injected_input(info.dwExtraInfo) {
            // Interactions inside the top-right HUD capsule itself (clicking to expand/copy,
            // rolling the wheel to read details) must NEVER interrupt an active task.
            if is_point_in_hud_screen(info.pt.x, info.pt.y) {
                if hud_webview::is_webview_active() {
                    return CallNextHookEx(HHOOK::default(), code, wp, lp);
                }
                if m == WM_MOUSEWHEEL && DRAWER_PINNED.load(Ordering::Relaxed) {
                    let h = HUD_HWND_ATOMIC.load(Ordering::Acquire);
                    if h != 0 {
                        let delta = ((info.mouseData >> 16) & 0xFFFF) as i16 as i32;
                        if delta != 0 {
                            let prev = PENDING_WHEEL_DELTA.fetch_add(delta, Ordering::AcqRel);
                            if prev == 0 {
                                let _ = PostMessageW(
                                    HWND(h as *mut core::ffi::c_void),
                                    WM_HUD_WHEEL,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                            return LRESULT(1);
                        }
                    }
                }
                return CallNextHookEx(HHOOK::default(), code, wp, lp);
            }
            if should_emit_physical_takeover(
                TAKEOVER_ENABLED.load(Ordering::Relaxed),
                AGENT_ACTIVE.load(Ordering::Relaxed),
                CONFIRM_ACTIVE.load(Ordering::Relaxed),
            ) {
                bump_user_interrupt_epoch();
                let h = HUD_HWND_ATOMIC.load(Ordering::Acquire);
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
    CallNextHookEx(HHOOK::default(), code, wp, lp)
}

pub(crate) unsafe fn hud_dpi_scale(hwnd: HWND) -> f32 {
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

pub(crate) unsafe fn primary_work_area() -> RECT {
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

unsafe fn measure_wrapped_height(dc: HDC, font: HFONT, text: &str, width: i32) -> i32 {
    if text.is_empty() || width <= 8 {
        return 0;
    }
    let old_font = SelectObject(dc, font);
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut r = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: 0,
    };
    let h = DrawTextW(
        dc,
        &mut wide,
        &mut r,
        windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(
            (DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_NOPREFIX | DT_CALCRECT).0,
        ),
    );
    SelectObject(dc, old_font);
    h.max(r.bottom - r.top).max(0)
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_worker_dock_strip(
    canvas: &mut Canvas,
    scratch_dc: HDC,
    scratch_slice: &mut [u32],
    f_step_bold: HFONT,
    f_hint: HFONT,
    w: &WorkerHudStatus,
    inner_l: i32,
    inner_r: i32,
    strip_y: i32,
    strip_h: i32,
    scale: f32,
    phase_sec: f32,
    ar: &mut HudActionRects,
) {
    let single_left = (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0;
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
        Rgba::new(251, 191, 36, 255)
    } else {
        Rgba::new(129, 140, 248, 255)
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
    draw_canvas_text(
        canvas,
        scratch_dc,
        scratch_slice,
        f_hint,
        RECT {
            left: btn_l,
            top: btn_t,
            right: btn_r,
            bottom: btn_b,
        },
        "取消",
        Rgba::new(254, 205, 211, 255),
        (DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_CENTER).0,
    );
    ar.worker_cancel = [btn_l, btn_t, btn_r, btn_b];
    ar.worker_cancel_valid = true;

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
    draw_canvas_text(
        canvas,
        scratch_dc,
        scratch_slice,
        f_step_bold,
        RECT {
            left: strip_x + sp(26.0, scale),
            top: strip_y + sp(4.0, scale),
            right: btn_l - sp(6.0, scale),
            bottom: strip_y + sp(23.0, scale),
        },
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
    draw_canvas_text(
        canvas,
        scratch_dc,
        scratch_slice,
        f_hint,
        RECT {
            left: strip_x + sp(26.0, scale),
            top: strip_y + sp(24.0, scale),
            right: btn_l - sp(6.0, scale),
            bottom: strip_y + strip_h - sp(4.0, scale),
        },
        detail_txt,
        Rgba::new(199, 210, 254, 225),
        single_left,
    );
}

/// Render the pinned, mouse-wheel scrollable dark-glass detail drawer in the top-right corner.
/// Returns `(clamped_scroll_y, max_scroll_y)` so the state stays synchronized.
unsafe fn render_pinned_drawer_hud(
    hwnd: HWND,
    st: &HudVisualState,
    phase_sec: f32,
) -> (i32, i32) {
    let scale = hud_dpi_scale(hwnd);
    let work = primary_work_area();
    let view = resolve_drawer_view(st);
    let accent = state_accent(view.state);
    let has_worker = st.worker.is_some();

    let card_w_dp: f32 = 468.0;
    let pad_dp: f32 = 14.0;
    let header_h_dp: f32 = 44.0;
    let toolbar_h_dp: f32 = 34.0;
    let worker_strip_dp: f32 = if has_worker { 60.0 } else { 0.0 };
    let footer_pad_dp: f32 = 12.0;

    let work_h_dp = ((work.bottom - work.top) as f32 / scale).max(400.0);
    let max_card_h_dp = (work_h_dp * 0.74).clamp(280.0, 580.0);
    let chrome_h_dp = header_h_dp + toolbar_h_dp + worker_strip_dp + footer_pad_dp + 6.0;
    let max_view_h_dp = (max_card_h_dp - chrome_h_dp).max(120.0);

    let screen_dc = GetDC(HWND::default());
    if screen_dc.is_invalid() {
        return (st.scroll_y, st.max_scroll_y);
    }
    let measure_dc = CreateCompatibleDC(screen_dc);
    let calc_dc = if measure_dc.is_invalid() {
        screen_dc
    } else {
        measure_dc
    };

    let yahei = w!("Microsoft YaHei UI");
    let mono = w!("Consolas");
    let f_title = make_font(sp(17.5, scale), 700, &yahei);
    let f_sub = make_font(sp(13.5, scale), 400, &yahei);
    let f_step = make_font(sp(13.8, scale), 400, &yahei);
    let f_step_bold = make_font(sp(13.8, scale), 600, &yahei);
    let f_mono = make_font(sp(12.2, scale), 600, &mono);
    let f_hint = make_font(sp(12.2, scale), 500, &yahei);
    let f_sec = make_font(sp(12.0, scale), 700, &yahei);

    let card_w = sp(card_w_dp, scale);
    let body_l_in_card = sp(16.0, scale);
    let scrollbar_gutter = sp(12.0, scale);
    let body_w = (card_w - body_l_in_card * 2 - scrollbar_gutter).max(sp(200.0, scale));
    let max_content_h = sp(MAX_DRAWER_BODY_CONTENT_DP, scale);

    // Measure every section in the scrollable body using exact Win32 DT_CALCRECT
    let pad_box_x = sp(12.0, scale);
    let pad_box_y = sp(9.0, scale);
    let gap_sec = sp(10.0, scale);
    let sec_lbl_h = sp(18.0, scale);

    let prompt_text = if !view.prompt.trim().is_empty() {
        format!("“{}”", view.prompt.trim())
    } else {
        String::new()
    };
    let prompt_text_h = if !prompt_text.is_empty() {
        measure_wrapped_height(calc_dc, f_sub, &prompt_text, body_w - pad_box_x * 2)
    } else {
        0
    };
    let prompt_box_h = if prompt_text_h > 0 {
        prompt_text_h + pad_box_y * 2
    } else {
        0
    };

    let reply_text = view.reply.trim();
    let reply_text_h = if !reply_text.is_empty() {
        measure_wrapped_height(calc_dc, f_step, reply_text, body_w - pad_box_x * 2 - sp(4.0, scale))
    } else {
        0
    };
    let reply_box_h = if reply_text_h > 0 {
        reply_text_h + pad_box_y * 2
    } else {
        0
    };

    let step_txt_w = (body_w - sp(74.0, scale)).max(sp(120.0, scale));
    let mut step_layouts: Vec<(i32, i32, i32)> = Vec::with_capacity(view.steps.len());
    let mut steps_total_h = 0i32;
    for row in &view.steps {
        let sum_h = measure_wrapped_height(calc_dc, f_step_bold, &row.summary, step_txt_w)
            .max(sp(19.0, scale));
        let det_h = if !row.detail.trim().is_empty() {
            measure_wrapped_height(calc_dc, f_hint, row.detail.trim(), step_txt_w)
                + sp(2.0, scale)
        } else {
            0
        };
        let row_h = (sum_h + det_h + sp(10.0, scale)).max(sp(28.0, scale));
        step_layouts.push((sum_h, det_h, row_h));
        steps_total_h += row_h + sp(4.0, scale);
    }

    let worker_lines: Vec<String> = if let Some(ref w) = st.worker {
        let mut ls = Vec::new();
        if !w.task_preview.trim().is_empty() {
            ls.push(format!("任务：{}", w.task_preview.trim()));
        }
        if !w.stage.trim().is_empty() {
            ls.push(format!("当前阶段：{}", w.stage.trim()));
        }
        for s in w.recent_steps.iter().rev().take(8).rev() {
            if !s.trim().is_empty() {
                ls.push(format!("• {}", s.trim()));
            }
        }
        if ls.len() <= 2 && !w.recent_step.trim().is_empty() {
            ls.push(format!("• {}", w.recent_step.trim()));
        }
        ls
    } else {
        Vec::new()
    };
    let worker_detail_text = worker_lines.join("\n");
    let worker_detail_h = if !worker_detail_text.is_empty() {
        measure_wrapped_height(calc_dc, f_hint, &worker_detail_text, body_w - pad_box_x * 2)
            + pad_box_y * 2
    } else {
        0
    };

    let is_empty_guide = prompt_box_h == 0
        && reply_box_h == 0
        && view.steps.is_empty()
        && worker_detail_h == 0;
    let guide_text = "随时点击右上角胶囊可展开或收起完整详情，支持鼠标滚轮翻看且不抢当前窗口焦点。\n\n• 直接说话下达桌面操作、视觉交互或调研指令\n• Alt+Shift+M 静音 / 恢复语音监听\n• Alt+Shift+S 或连按两次 Esc 立即急停\n• 右键胶囊或系统托盘可打开慢脑工作区与快捷菜单";
    let guide_box_h = if is_empty_guide {
        measure_wrapped_height(calc_dc, f_sub, guide_text, body_w - pad_box_x * 2) + pad_box_y * 2
    } else {
        0
    };
    if !measure_dc.is_invalid() {
        let _ = DeleteDC(measure_dc);
    }

    let mut content_h = sp(4.0, scale);
    if prompt_box_h > 0 {
        content_h += prompt_box_h + gap_sec;
    }
    if reply_box_h > 0 {
        content_h += sec_lbl_h + sp(4.0, scale) + reply_box_h + gap_sec;
    }
    if !view.steps.is_empty() {
        content_h += sec_lbl_h + sp(4.0, scale) + steps_total_h + gap_sec;
    }
    if worker_detail_h > 0 {
        content_h += sec_lbl_h + sp(4.0, scale) + worker_detail_h + gap_sec;
    }
    if guide_box_h > 0 {
        content_h += guide_box_h + gap_sec;
    }
    content_h = content_h.clamp(sp(90.0, scale), max_content_h);

    let max_view_h = sp(max_view_h_dp, scale);
    let view_h = content_h.clamp(sp(110.0, scale), max_view_h);
    let max_scroll = (content_h - view_h).max(0);
    let clamped_scroll = st.scroll_y.clamp(0, max_scroll);

    let card_h = sp(chrome_h_dp, scale) + view_h;
    let total_w = card_w + sp(pad_dp * 2.0, scale);
    let total_h = card_h + sp(pad_dp * 2.0 + 4.0, scale);
    let card_x = sp(pad_dp, scale) as f32;
    let card_y = sp(pad_dp, scale) as f32;

    let mut canvas = Canvas::new(total_w, total_h);
    let pulse = if view.is_live_active {
        0.5 + 0.5 * (phase_sec * 3.8).sin()
    } else {
        0.25
    };
    let dot_cx = card_x + sp(24.0, scale) as f32;
    let dot_cy = card_y + sp(23.0, scale) as f32;

    canvas.draw_glass_card(
        card_x,
        card_y,
        card_w as f32,
        card_h as f32,
        sp(16.0, scale) as f32,
        sp(12.0, scale) as f32,
        accent,
        dot_cx,
        dot_cy,
        sp(160.0, scale) as f32,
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

    let Some((scratch_dc, scratch_bmp, scratch_ptr)) =
        create_scratch_dib(screen_dc, total_w, total_h)
    else {
        let _ = DeleteObject(f_title);
        let _ = DeleteObject(f_sub);
        let _ = DeleteObject(f_step);
        let _ = DeleteObject(f_step_bold);
        let _ = DeleteObject(f_mono);
        let _ = DeleteObject(f_hint);
        let _ = DeleteObject(f_sec);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return (clamped_scroll, max_scroll);
    };
    let scratch_slice =
        std::slice::from_raw_parts_mut(scratch_ptr, (total_w as usize) * (total_h as usize));

    let single_left = (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0;
    let single_center = (DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0;
    let wrap_left = (DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_NOPREFIX).0;

    let inner_l = card_x as i32 + sp(16.0, scale);
    let inner_r = card_x as i32 + card_w - sp(16.0, scale);
    let text_l = card_x as i32 + sp(42.0, scale);

    let mut ar = HudActionRects {
        card: [
            card_x as i32,
            card_y as i32,
            card_x as i32 + card_w,
            card_y as i32 + card_h,
        ],
        card_valid: true,
        ..Default::default()
    };

    // 1. Fixed Header Bar: Title + Elapsed Pill + Collapse ("收起 ▴") button
    let header_top = card_y as i32 + sp(11.0, scale);
    let header_bot = card_y as i32 + sp(37.0, scale);
    let collapse_w = sp(64.0, scale);
    let collapse_h = sp(24.0, scale);
    let collapse_l = inner_r - collapse_w;
    let collapse_t = card_y as i32 + sp(12.0, scale);
    canvas.fill_round_rect(
        collapse_l as f32,
        collapse_t as f32,
        collapse_w as f32,
        collapse_h as f32,
        sp(8.0, scale) as f32,
        Rgba::new(255, 255, 255, 18),
        Some(Rgba::new(255, 255, 255, 48)),
    );
    draw_canvas_text(
        &mut canvas,
        scratch_dc,
        scratch_slice,
        f_hint,
        RECT {
            left: collapse_l,
            top: collapse_t,
            right: collapse_l + collapse_w,
            bottom: collapse_t + collapse_h,
        },
        "收起 ▴",
        Rgba::new(226, 232, 240, 245),
        single_center,
    );
    ar.toggle_drawer = [
        collapse_l,
        collapse_t,
        collapse_l + collapse_w,
        collapse_t + collapse_h,
    ];
    ar.toggle_drawer_valid = true;

    let title_r = RECT {
        left: text_l,
        top: header_top,
        right: (collapse_l - sp(68.0, scale)).max(text_l + sp(90.0, scale)),
        bottom: header_bot,
    };
    let header_title = if view.label.trim().is_empty() {
        "KV-Dive 详情"
    } else {
        view.label
    };
    draw_canvas_text(
        &mut canvas,
        scratch_dc,
        scratch_slice,
        f_title,
        title_r,
        header_title,
        Rgba::new(248, 250, 252, 255),
        single_left,
    );

    if let Some(ms) = view.elapsed_ms {
        let pill_w = sp(56.0, scale);
        let pill_h = sp(21.0, scale);
        let pill_x = collapse_l - sp(10.0, scale) - pill_w;
        let pill_y = card_y as i32 + sp(14.0, scale);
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
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_mono,
            RECT {
                left: pill_x + sp(4.0, scale),
                top: pill_y,
                right: pill_x + pill_w - sp(4.0, scale),
                bottom: pill_y + pill_h,
            },
            &timer_str,
            accent.with_alpha(245),
            single_center,
        );
    }

    // 2. Fixed Toolbar Strip: History Pager (left) + Copy & Workspace buttons (right)
    let bar_y = card_y as i32 + sp(header_h_dp, scale);
    let bar_h = sp(26.0, scale);
    let ws_w = sp(64.0, scale);
    let ws_l = inner_r - ws_w;
    canvas.fill_round_rect(
        ws_l as f32,
        bar_y as f32,
        ws_w as f32,
        bar_h as f32,
        sp(7.0, scale) as f32,
        Rgba::new(255, 255, 255, 13),
        Some(Rgba::new(255, 255, 255, 34)),
    );
    draw_canvas_text(
        &mut canvas,
        scratch_dc,
        scratch_slice,
        f_hint,
        RECT {
            left: ws_l,
            top: bar_y,
            right: ws_l + ws_w,
            bottom: bar_y + bar_h,
        },
        "工作区",
        Rgba::new(203, 213, 225, 235),
        single_center,
    );
    ar.workspace_btn = [ws_l, bar_y, ws_l + ws_w, bar_y + bar_h];
    ar.workspace_btn_valid = true;

    let copy_flashed = st
        .copy_flash_until
        .map(|t| Instant::now() < t)
        .unwrap_or(false);
    let has_copyable = !build_copyable_text(st).is_empty();
    let copy_w = sp(if copy_flashed { 72.0 } else { 58.0 }, scale);
    let copy_l = ws_l - sp(8.0, scale) - copy_w;
    if has_copyable || copy_flashed {
        let (bg, border, fg, lbl) = if copy_flashed {
            (
                Rgba::new(52, 211, 153, 42),
                Rgba::new(52, 211, 153, 145),
                Rgba::new(167, 243, 208, 255),
                "已复制 ✓",
            )
        } else {
            (
                accent.with_alpha(24),
                accent.with_alpha(78),
                Rgba::new(226, 240, 255, 245),
                "复制",
            )
        };
        canvas.fill_round_rect(
            copy_l as f32,
            bar_y as f32,
            copy_w as f32,
            bar_h as f32,
            sp(7.0, scale) as f32,
            bg,
            Some(border),
        );
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_hint,
            RECT {
                left: copy_l,
                top: bar_y,
                right: copy_l + copy_w,
                bottom: bar_y + bar_h,
            },
            lbl,
            fg,
            single_center,
        );
        ar.copy_btn = [copy_l, bar_y, copy_l + copy_w, bar_y + bar_h];
        ar.copy_btn_valid = true;
    }

    // History pager on left of toolbar when >1 records or browsing history while live
    let live_turn_active = is_active_work_state(&st.state)
        || matches!(st.state.as_str(), "listening" | "preview" | "transcribing");
    let can_prev = match view.hist_idx {
        Some(idx) => idx + 1 < view.hist_total,
        None => view.hist_total > 0 && live_turn_active,
    };
    let can_next = match view.hist_idx {
        Some(idx) => idx > 0 || (st.selected_history.is_some() && live_turn_active),
        None => false,
    };
    if view.hist_total > 1 || st.selected_history.is_some() {
        let nav_w = sp(26.0, scale);
        let prev_l = inner_l;
        canvas.fill_round_rect(
            prev_l as f32,
            bar_y as f32,
            nav_w as f32,
            bar_h as f32,
            sp(7.0, scale) as f32,
            Rgba::new(255, 255, 255, if can_prev { 18 } else { 7 }),
            Some(Rgba::new(255, 255, 255, if can_prev { 44 } else { 18 })),
        );
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_step_bold,
            RECT {
                left: prev_l,
                top: bar_y,
                right: prev_l + nav_w,
                bottom: bar_y + bar_h,
            },
            "‹",
            Rgba::new(226, 232, 240, if can_prev { 245 } else { 85 }),
            single_center,
        );
        if can_prev {
            ar.hist_prev = [prev_l, bar_y, prev_l + nav_w, bar_y + bar_h];
            ar.hist_prev_valid = true;
        }

        let badge_l = prev_l + nav_w + sp(4.0, scale);
        let badge_w = sp(72.0, scale);
        let badge_txt = match view.hist_idx {
            Some(idx) => format!("第 {}/{} 轮", view.hist_total.saturating_sub(idx), view.hist_total),
            None => "当前进行中".to_string(),
        };
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_hint,
            RECT {
                left: badge_l,
                top: bar_y,
                right: badge_l + badge_w,
                bottom: bar_y + bar_h,
            },
            &badge_txt,
            Rgba::new(148, 163, 184, 230),
            single_center,
        );

        let next_l = badge_l + badge_w + sp(4.0, scale);
        canvas.fill_round_rect(
            next_l as f32,
            bar_y as f32,
            nav_w as f32,
            bar_h as f32,
            sp(7.0, scale) as f32,
            Rgba::new(255, 255, 255, if can_next { 18 } else { 7 }),
            Some(Rgba::new(255, 255, 255, if can_next { 44 } else { 18 })),
        );
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_step_bold,
            RECT {
                left: next_l,
                top: bar_y,
                right: next_l + nav_w,
                bottom: bar_y + bar_h,
            },
            "›",
            Rgba::new(226, 232, 240, if can_next { 245 } else { 85 }),
            single_center,
        );
        if can_next {
            ar.hist_next = [next_l, bar_y, next_l + nav_w, bar_y + bar_h];
            ar.hist_next_valid = true;
        }
    } else {
        let info_str = if max_scroll > 0 {
            format!("共 {} 步 · 滚轮翻看", view.steps.len())
        } else if !view.steps.is_empty() {
            format!("共 {} 步", view.steps.len())
        } else {
            "点击收起 · 右键更多".to_string()
        };
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_hint,
            RECT {
                left: inner_l,
                top: bar_y,
                right: copy_l - sp(8.0, scale),
                bottom: bar_y + bar_h,
            },
            &info_str,
            Rgba::new(148, 163, 184, 215),
            single_left,
        );
    }

    // Hairline divider between toolbar and scrollable body viewport
    let div_y = bar_y + bar_h + sp(6.0, scale);
    canvas.fill_round_rect(
        inner_l as f32,
        div_y as f32,
        (inner_r - inner_l) as f32,
        sp(1.0, scale).max(1) as f32,
        0.5,
        Rgba::new(255, 255, 255, 22),
        None,
    );

    // 3. Render scrollable content onto an offscreen Canvas and blit the visible slice
    let body_top = div_y + sp(6.0, scale);
    if let Some((body_sdc, body_sbmp, body_sptr)) =
        create_scratch_dib(screen_dc, body_w, content_h)
    {
        let body_sslice = std::slice::from_raw_parts_mut(
            body_sptr,
            (body_w as usize) * (content_h as usize),
        );
        let mut body_canvas = Canvas::new(body_w, content_h);
        let mut cy = sp(2.0, scale);

        // Prompt block
        if prompt_box_h > 0 {
            body_canvas.fill_round_rect(
                0.0,
                cy as f32,
                body_w as f32,
                prompt_box_h as f32,
                sp(9.0, scale) as f32,
                Rgba::new(255, 255, 255, 13),
                Some(Rgba::new(255, 255, 255, 24)),
            );
            draw_canvas_text(
                &mut body_canvas,
                body_sdc,
                body_sslice,
                f_sub,
                RECT {
                    left: pad_box_x,
                    top: cy + pad_box_y,
                    right: body_w - pad_box_x,
                    bottom: cy + prompt_box_h - pad_box_y + sp(2.0, scale),
                },
                &prompt_text,
                Rgba::new(203, 218, 236, 245),
                wrap_left,
            );
            cy += prompt_box_h + gap_sec;
        }

        // Helper closure-style blocks: when finished show Reply first, then Steps; when active show Steps first
        let draw_reply_section = |bc: &mut Canvas,
                                  bsdc: HDC,
                                  bssl: &mut [u32],
                                  cursor: &mut i32| {
            if reply_box_h <= 0 {
                return;
            }
            draw_canvas_text(
                bc,
                bsdc,
                bssl,
                f_sec,
                RECT {
                    left: sp(2.0, scale),
                    top: *cursor,
                    right: body_w,
                    bottom: *cursor + sec_lbl_h,
                },
                "完整回复",
                accent.with_alpha(235),
                single_left,
            );
            *cursor += sec_lbl_h + sp(4.0, scale);
            bc.fill_round_rect(
                0.0,
                *cursor as f32,
                body_w as f32,
                reply_box_h as f32,
                sp(10.0, scale) as f32,
                accent.with_alpha(22),
                Some(accent.with_alpha(66)),
            );
            bc.fill_round_rect(
                sp(2.0, scale) as f32,
                (*cursor + sp(8.0, scale)) as f32,
                sp(3.0, scale).max(2) as f32,
                (reply_box_h - sp(16.0, scale)).max(sp(12.0, scale)) as f32,
                sp(2.0, scale) as f32,
                accent.with_alpha(225),
                None,
            );
            draw_canvas_text(
                bc,
                bsdc,
                bssl,
                f_step,
                RECT {
                    left: pad_box_x + sp(4.0, scale),
                    top: *cursor + pad_box_y,
                    right: body_w - pad_box_x,
                    bottom: *cursor + reply_box_h - pad_box_y + sp(2.0, scale),
                },
                reply_text,
                Rgba::new(241, 247, 254, 252),
                wrap_left,
            );
            *cursor += reply_box_h + gap_sec;
        };

        let draw_steps_section = |bc: &mut Canvas,
                                  bsdc: HDC,
                                  bssl: &mut [u32],
                                  cursor: &mut i32| {
            if view.steps.is_empty() {
                return;
            }
            let sec_title = format!("执行步骤（{}）", view.steps.len());
            draw_canvas_text(
                bc,
                bsdc,
                bssl,
                f_sec,
                RECT {
                    left: sp(2.0, scale),
                    top: *cursor,
                    right: body_w,
                    bottom: *cursor + sec_lbl_h,
                },
                &sec_title,
                Rgba::new(148, 163, 184, 235),
                single_left,
            );
            *cursor += sec_lbl_h + sp(4.0, scale);
            let total_steps = view.steps.len();
            for (idx, (step, &(sum_h, det_h, row_h))) in
                view.steps.iter().zip(step_layouts.iter()).enumerate()
            {
                let is_current = view.is_live_active && !step.done && idx + 1 == total_steps;
                bc.fill_round_rect(
                    0.0,
                    *cursor as f32,
                    body_w as f32,
                    row_h as f32,
                    sp(7.0, scale) as f32,
                    if is_current {
                        accent.with_alpha(26)
                    } else {
                        Rgba::new(255, 255, 255, 7)
                    },
                    if is_current {
                        Some(accent.with_alpha(58))
                    } else {
                        None
                    },
                );
                if is_current {
                    bc.fill_round_rect(
                        sp(1.0, scale) as f32,
                        (*cursor + sp(5.0, scale)) as f32,
                        sp(3.0, scale).max(2) as f32,
                        (row_h - sp(10.0, scale)).max(sp(8.0, scale)) as f32,
                        sp(2.0, scale) as f32,
                        accent.with_alpha(230),
                        None,
                    );
                }

                let top_pad = sp(5.0, scale);
                let icon_cy = (*cursor + top_pad + sp(9.0, scale)) as f32;
                if is_current {
                    let s_col = match step.kind {
                        ActivityKind::Thinking => Rgba::new(167, 139, 250, 255),
                        ActivityKind::Observe => Rgba::new(56, 189, 248, 255),
                        _ => accent,
                    };
                    bc.draw_glow_dot(
                        sp(13.0, scale) as f32,
                        icon_cy,
                        sp(3.2, scale) as f32,
                        sp(7.0 + 2.0 * pulse, scale) as f32,
                        s_col,
                        0.75,
                    );
                } else {
                    draw_canvas_text(
                        bc,
                        bsdc,
                        bssl,
                        f_step_bold,
                        RECT {
                            left: sp(6.0, scale),
                            top: *cursor + top_pad,
                            right: sp(22.0, scale),
                            bottom: *cursor + top_pad + sp(19.0, scale),
                        },
                        "✓",
                        Rgba::new(52, 211, 153, 225),
                        single_left,
                    );
                }

                let ts_str = format!("{:.1}s", step.elapsed_ms as f64 / 1000.0);
                draw_canvas_text(
                    bc,
                    bsdc,
                    bssl,
                    f_mono,
                    RECT {
                        left: sp(24.0, scale),
                        top: *cursor + top_pad,
                        right: sp(64.0, scale),
                        bottom: *cursor + top_pad + sp(19.0, scale),
                    },
                    &ts_str,
                    if is_current {
                        accent.with_alpha(230)
                    } else {
                        Rgba::new(100, 116, 139, 220)
                    },
                    single_left,
                );

                draw_canvas_text(
                    bc,
                    bsdc,
                    bssl,
                    if is_current { f_step_bold } else { f_step },
                    RECT {
                        left: sp(68.0, scale),
                        top: *cursor + top_pad,
                        right: body_w - sp(6.0, scale),
                        bottom: *cursor + top_pad + sum_h + sp(2.0, scale),
                    },
                    &step.summary,
                    if is_current {
                        Rgba::new(248, 250, 252, 255)
                    } else {
                        Rgba::new(208, 220, 234, 232)
                    },
                    wrap_left,
                );
                if det_h > 0 {
                    draw_canvas_text(
                        bc,
                        bsdc,
                        bssl,
                        f_hint,
                        RECT {
                            left: sp(68.0, scale),
                            top: *cursor + top_pad + sum_h + sp(2.0, scale),
                            right: body_w - sp(6.0, scale),
                            bottom: *cursor + row_h - sp(3.0, scale),
                        },
                        step.detail.trim(),
                        Rgba::new(148, 163, 184, 225),
                        wrap_left,
                    );
                }
                *cursor += row_h + sp(4.0, scale);
            }
            *cursor += gap_sec;
        };

        if view.is_live_active {
            draw_steps_section(&mut body_canvas, body_sdc, body_sslice, &mut cy);
            draw_reply_section(&mut body_canvas, body_sdc, body_sslice, &mut cy);
        } else {
            draw_reply_section(&mut body_canvas, body_sdc, body_sslice, &mut cy);
            draw_steps_section(&mut body_canvas, body_sdc, body_sslice, &mut cy);
        }

        // Slow-brain live progress detail block
        if worker_detail_h > 0 {
            draw_canvas_text(
                &mut body_canvas,
                body_sdc,
                body_sslice,
                f_sec,
                RECT {
                    left: sp(2.0, scale),
                    top: cy,
                    right: body_w,
                    bottom: cy + sec_lbl_h,
                },
                "后台慢脑实时详情",
                Rgba::new(165, 180, 252, 240),
                single_left,
            );
            cy += sec_lbl_h + sp(4.0, scale);
            body_canvas.fill_round_rect(
                0.0,
                cy as f32,
                body_w as f32,
                worker_detail_h as f32,
                sp(9.0, scale) as f32,
                Rgba::new(129, 140, 248, 18),
                Some(Rgba::new(129, 140, 248, 56)),
            );
            draw_canvas_text(
                &mut body_canvas,
                body_sdc,
                body_sslice,
                f_hint,
                RECT {
                    left: pad_box_x,
                    top: cy + pad_box_y,
                    right: body_w - pad_box_x,
                    bottom: cy + worker_detail_h - pad_box_y + sp(2.0, scale),
                },
                &worker_detail_text,
                Rgba::new(224, 231, 255, 240),
                wrap_left,
            );
            cy += worker_detail_h + gap_sec;
        }

        // Welcome / shortcuts guide when idle with no history yet
        if guide_box_h > 0 {
            body_canvas.fill_round_rect(
                0.0,
                cy as f32,
                body_w as f32,
                guide_box_h as f32,
                sp(9.0, scale) as f32,
                Rgba::new(255, 255, 255, 10),
                Some(Rgba::new(255, 255, 255, 24)),
            );
            draw_canvas_text(
                &mut body_canvas,
                body_sdc,
                body_sslice,
                f_sub,
                RECT {
                    left: pad_box_x,
                    top: cy + pad_box_y,
                    right: body_w - pad_box_x,
                    bottom: cy + guide_box_h - pad_box_y + sp(2.0, scale),
                },
                guide_text,
                Rgba::new(203, 213, 225, 235),
                wrap_left,
            );
        }

        canvas.blit_premultiplied_subrect(&body_canvas, clamped_scroll, inner_l, body_top, view_h);
        let _ = DeleteObject(body_sbmp);
        let _ = DeleteDC(body_sdc);
    }

    // Sleek slim scrollbar when content exceeds viewport
    if max_scroll > 0 {
        let sb_w = sp(4.0, scale).max(3);
        let sb_x = inner_r - sb_w;
        canvas.fill_round_rect(
            sb_x as f32,
            body_top as f32,
            sb_w as f32,
            view_h as f32,
            (sb_w as f32) * 0.5,
            Rgba::new(255, 255, 255, 18),
            None,
        );
        let thumb_h = ((view_h as f32 * view_h as f32) / content_h.max(1) as f32)
            .clamp(sp(28.0, scale) as f32, view_h as f32);
        let ratio = (clamped_scroll as f32) / (max_scroll as f32);
        let thumb_y = body_top as f32 + ratio * (view_h as f32 - thumb_h);
        canvas.fill_round_rect(
            sb_x as f32,
            thumb_y,
            sb_w as f32,
            thumb_h,
            (sb_w as f32) * 0.5,
            accent.with_alpha(175),
            None,
        );
    }

    // Fixed Slow-Brain Footer Dock (keeps Cancel reachable even when scrolled)
    if let Some(ref w) = st.worker {
        let strip_h = sp(48.0, scale);
        let strip_y = card_y as i32 + card_h - sp(10.0, scale) - strip_h;
        draw_worker_dock_strip(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_step_bold,
            f_hint,
            w,
            inner_l,
            inner_r,
            strip_y,
            strip_h,
            scale,
            phase_sec,
            &mut ar,
        );
    }

    let _ = DeleteObject(f_title);
    let _ = DeleteObject(f_sub);
    let _ = DeleteObject(f_step);
    let _ = DeleteObject(f_step_bold);
    let _ = DeleteObject(f_mono);
    let _ = DeleteObject(f_hint);
    let _ = DeleteObject(f_sec);
    let _ = DeleteObject(scratch_bmp);
    let _ = DeleteDC(scratch_dc);
    let _ = ReleaseDC(HWND::default(), screen_dc);

    let margin = sp(18.0, scale);
    let pad = sp(pad_dp, scale);
    let dst_x = (work.right - card_w - margin - pad).max(work.left);
    let dst_y = (work.top + margin - pad).max(0);
    *lock_action_rects() = ar;
    update_hud_screen_rect([
        dst_x + pad,
        dst_y + pad,
        dst_x + pad + card_w,
        dst_y + pad + card_h,
    ]);
    present_canvas(hwnd, dst_x, dst_y, &canvas);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    (clamped_scroll, max_scroll)
}

unsafe fn render_main_hud(hwnd: HWND, st: &HudVisualState, phase_sec: f32) -> (i32, i32) {
    if st.headless || hwnd.0 as isize == 0 {
        *lock_action_rects() = HudActionRects::default();
        update_hud_screen_rect([0, 0, 0, 0]);
        return (0, 0);
    }
    if st.user_hidden {
        *lock_action_rects() = HudActionRects::default();
        update_hud_screen_rect([0, 0, 0, 0]);
        let _ = ShowWindow(hwnd, SW_HIDE);
        return (0, 0);
    }
    if st.drawer_pinned {
        return render_pinned_drawer_hud(hwnd, st, phase_sec);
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

    let card_w_dp: f32 = if expanded || has_worker { 436.0 } else { 386.0 };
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
        return (0, 0);
    }
    let Some((scratch_dc, scratch_bmp, scratch_ptr)) =
        create_scratch_dib(screen_dc, total_w, total_h)
    else {
        let _ = ReleaseDC(HWND::default(), screen_dc);
        return (0, 0);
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
    let f_hint = make_font(sp(12.0, scale), 500, &yahei);

    let single_left = (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0;
    let single_center = (DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0;
    let wrap_left = (DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS).0;

    let inner_l = card_x as i32 + sp(16.0, scale);
    let inner_r = (card_x + card_w) as i32 - sp(16.0, scale);
    let text_l = card_x as i32 + sp(42.0, scale);

    let mut ar = HudActionRects {
        card: [
            card_x as i32,
            card_y as i32,
            (card_x + card_w) as i32,
            (card_y + card_h) as i32,
        ],
        card_valid: true,
        ..Default::default()
    };

    if !expanded {
        // Sleek compact idle pill + clickable "详情 ▾" badge on the right
        let btn_lbl = if !st.history.is_empty() {
            format!("详情({}) ▾", st.history.len())
        } else {
            "详情 ▾".to_string()
        };
        let btn_w = sp(if !st.history.is_empty() { 76.0 } else { 62.0 }, scale);
        let btn_h = sp(25.0, scale);
        let btn_l = inner_r - btn_w;
        let btn_t = card_y as i32 + sp(18.0, scale);
        canvas.fill_round_rect(
            btn_l as f32,
            btn_t as f32,
            btn_w as f32,
            btn_h as f32,
            sp(8.0, scale) as f32,
            Rgba::new(255, 255, 255, 16),
            Some(Rgba::new(255, 255, 255, 42)),
        );
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_hint,
            RECT {
                left: btn_l,
                top: btn_t,
                right: btn_l + btn_w,
                bottom: btn_t + btn_h,
            },
            &btn_lbl,
            Rgba::new(218, 228, 240, 238),
            single_center,
        );
        ar.toggle_drawer = [btn_l, btn_t, btn_l + btn_w, btn_t + btn_h];
        ar.toggle_drawer_valid = true;

        let text_r = btn_l - sp(8.0, scale);
        let title_r = RECT {
            left: text_l,
            top: card_y as i32 + sp(10.0, scale),
            right: text_r,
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
            "点击查看详情 · Alt+Shift+M 静音"
        } else {
            &st.detail
        };
        let sub_r = RECT {
            left: text_l,
            top: card_y as i32 + sp(33.0, scale),
            right: text_r,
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
        // Header row: Phase Title + Live Timer Pill + Interactive "展开 ▾" button
        let header_top = card_y as i32 + sp(12.0, scale);
        let header_bot = card_y as i32 + sp(38.0, scale);

        let exp_w = sp(64.0, scale);
        let exp_h = sp(23.0, scale);
        let exp_l = inner_r - exp_w;
        let exp_t = card_y as i32 + sp(14.0, scale);
        canvas.fill_round_rect(
            exp_l as f32,
            exp_t as f32,
            exp_w as f32,
            exp_h as f32,
            sp(8.0, scale) as f32,
            Rgba::new(255, 255, 255, 16),
            Some(Rgba::new(255, 255, 255, 42)),
        );
        draw_canvas_text(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_hint,
            RECT {
                left: exp_l,
                top: exp_t,
                right: exp_l + exp_w,
                bottom: exp_t + exp_h,
            },
            "展开 ▾",
            Rgba::new(226, 232, 240, 242),
            single_center,
        );
        ar.toggle_drawer = [exp_l, exp_t, exp_l + exp_w, exp_t + exp_h];
        ar.toggle_drawer_valid = true;

        let title_r = RECT {
            left: text_l,
            top: header_top,
            right: (exp_l - sp(68.0, scale)).max(text_l + sp(132.0, scale)),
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
            let pill_x = exp_l - sp(8.0, scale) - sp(56.0, scale);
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
                single_center,
            );
        }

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
        draw_worker_dock_strip(
            &mut canvas,
            scratch_dc,
            scratch_slice,
            f_step_bold,
            f_hint,
            w,
            inner_l,
            inner_r,
            strip_y,
            strip_h,
            scale,
            phase_sec,
            &mut ar,
        );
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
    *lock_action_rects() = ar;
    update_hud_screen_rect([
        dst_x + pad,
        dst_y + pad,
        dst_x + pad + (card_w as i32),
        dst_y + pad + (card_h as i32),
    ]);
    present_canvas(hwnd, dst_x, dst_y, &canvas);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    (0, 0)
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
    update_hud_screen_rect([
        dst_x + pad,
        dst_y + pad,
        dst_x + pad + (card_w as i32),
        dst_y + pad + (card_h as i32),
    ]);
    present_canvas(hwnd, dst_x, dst_y, &canvas);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
}

unsafe fn render_halo(halo_hwnd: HWND, anim: &HaloAnimState) -> bool {
    let elapsed = anim.started_at.elapsed().as_secs_f32() * 1000.0;
    let is_risky = anim.target.style == HaloStyle::Risky;
    let is_preview = anim.target.style == HaloStyle::Preview;
    let is_annotate = anim.target.style == HaloStyle::Annotate;
    if !is_risky {
        let dur = if is_annotate {
            ANNOTATE_DURATION_MS
        } else if is_preview {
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
    } else if is_annotate {
        let tt = (elapsed / ANNOTATE_DURATION_MS).clamp(0.0, 1.0);
        let f = if tt < 0.08 {
            tt / 0.08
        } else if tt > 0.85 {
            1.0 - (tt - 0.85) / 0.15
        } else {
            0.84 + 0.16 * ((elapsed / 1000.0) * 3.8).sin()
        };
        (0.0, f.clamp(0.0, 1.0))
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
    } else if is_preview || is_annotate {
        sp(46.0, scale)
    } else {
        0
    };
    let min_box_h = if is_risky || is_preview || is_annotate {
        sp(34.0, scale)
    } else {
        0
    };
    let max_box_w = if is_annotate {
        sp(720.0, scale)
    } else {
        sp(420.0, scale)
    };
    let max_box_h = if is_annotate {
        sp(420.0, scale)
    } else {
        sp(160.0, scale)
    };
    let tw = anim
        .target
        .width
        .unwrap_or(min_box_w)
        .max(min_box_w)
        .clamp(0, max_box_w);
    let th = anim
        .target
        .height
        .unwrap_or(min_box_h)
        .max(min_box_h)
        .clamp(0, max_box_h);
    let has_box =
        is_risky || is_preview || is_annotate || (tw >= sp(28.0, scale) && th >= sp(20.0, scale));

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
    } else if is_annotate {
        Rgba::new(6, 182, 212, 255)
    } else {
        Rgba::new(56, 189, 248, 255)
    };
    let white = Rgba::new(248, 250, 252, 255);

    if has_box {
        let expand = ease_out * sp(5.0, scale) as f32;
        let bw = tw as f32 + expand * 2.0;
        let bh = th as f32 + expand * 2.0;
        if is_risky || is_preview || is_annotate {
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
        let pill_h = sp(26.0, scale) as f32;
        let pill_x = cx - pill_w * 0.5;
        let pill_y = (win_h - label_h + sp(2.0, scale)) as f32;
        // Frosted Apple-style dark-glass intent pill with specular rim and leading dot
        canvas.fill_round_rect(
            pill_x,
            pill_y,
            pill_w,
            pill_h,
            pill_h * 0.5,
            Rgba::new(22, 24, 30, (236.0 * fade) as u8),
            Some(Rgba::new(255, 255, 255, (56.0 * fade) as u8)),
        );
        canvas.draw_glow_dot(
            pill_x + sp(12.0, scale) as f32,
            pill_y + pill_h * 0.5,
            sp(3.2, scale) as f32,
            sp(7.5, scale) as f32,
            accent.with_alpha((245.0 * fade) as u8),
            fade,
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
                    left: pill_x as i32 + sp(22.0, scale),
                    top: pill_y as i32,
                    right: (pill_x + pill_w) as i32 - sp(10.0, scale),
                    bottom: (pill_y + pill_h) as i32,
                };
                draw_canvas_text(
                    &mut canvas,
                    sdc,
                    sslice,
                    font,
                    r,
                    &lbl,
                    Rgba::new(248, 250, 252, (248.0 * fade) as u8),
                    (DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS | DT_LEFT).0,
                );
                let _ = DeleteObject(font);
                let _ = DeleteObject(sbmp);
                let _ = DeleteDC(sdc);
            }
            let _ = ReleaseDC(HWND::default(), screen_dc);
        }
    }

    let vdesk = crate::capture_win::virtual_screen_rect();
    let (dst_x, dst_y) = crate::display_geom::clamp_halo_origin(
        anim.target.x,
        anim.target.y,
        cx as i32,
        cy as i32,
        win_w,
        win_h,
        vdesk,
    );
    present_canvas(halo_hwnd, dst_x, dst_y, &canvas);
    let _ = ShowWindow(halo_hwnd, SW_SHOWNOACTIVATE);
    true
}

unsafe fn active_monitor_work_area() -> RECT {
    let fg = GetForegroundWindow();
    if !fg.0.is_null() {
        let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !hmon.is_invalid()
            && GetMonitorInfoW(hmon, &mut info).as_bool()
            && info.rcWork.right > info.rcWork.left
            && info.rcWork.bottom > info.rcWork.top
        {
            return info.rcWork;
        }
    }
    primary_work_area()
}

unsafe fn render_edge_aura(
    hud_hwnd: HWND,
    edges_visible: bool,
    state: &str,
    alpha: f32,
    phase_sec: f32,
) -> bool {
    if alpha <= 0.015 {
        if edges_visible {
            for slot in &EDGE_HWNDS_ATOMIC {
                let raw = slot.load(Ordering::Acquire);
                if raw != 0 {
                    let _ = ShowWindow(HWND(raw as *mut core::ffi::c_void), SW_HIDE);
                }
            }
        }
        return false;
    }
    let scale = hud_dpi_scale(hud_hwnd);
    let work = active_monitor_work_area();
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
        let raw = EDGE_HWNDS_ATOMIC[idx].load(Ordering::Acquire);
        if raw == 0 {
            continue;
        }
        let eh = HWND(raw as *mut core::ffi::c_void);
        let mut c = Canvas::new(cw, ch);
        c.draw_edge_aura(edge, accent, inten);
        present_canvas(eh, x, y, &c);
        if !edges_visible {
            let _ = ShowWindow(eh, SW_SHOWNOACTIVATE);
        }
    }
    true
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

    let st_snap = {
        let mut st = lock_state();
        if st.headless {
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
        st.clone()
    };

    let halo_snap = lock_halo().clone();

    let Some((
        phase_sec,
        halo_hwnd,
        mut edges_visible,
        mut halo_visible,
        mut legacy_hud_visible,
        anim_running,
    )) = lock_windows().as_ref().map(|wins| {
        (
            wins.boot_at.elapsed().as_secs_f32(),
            wins.halo,
            wins.edges_visible,
            wins.halo_visible,
            wins.legacy_hud_visible,
            wins.anim_running,
        )
    })
    else {
        return;
    };
    // ZERO mutexes held across outbound Win32 / Shell / WebView2 / GDI calls.

    sync_tray_icon(hwnd, &st_snap);
    let hud_visible = confirm_snap.is_some() || !st_snap.user_hidden;
    if hud_webview::is_webview_active() {
        // WebView2 macOS glass card owns the top-right HUD; hide legacy GDI card while
        // keeping pure-Rust Halo, Edge Aura, Tray, and Hooks running at 0ms latency.
        if legacy_hud_visible {
            let _ = ShowWindow(hwnd, SW_HIDE);
            legacy_hud_visible = false;
        }
        set_hud_interactive(hwnd, false);
        if DRAWER_PINNED.swap(false, Ordering::SeqCst) {
            request_mouse_hook_sync();
        }
        WV_HOST.with(|cell| {
            if let Ok(b) = cell.try_borrow() {
                if let Some(wv) = b.as_ref() {
                    wv.set_visible(hud_visible);
                }
            }
        });
        if confirm_snap.is_some() {
            edges_visible = render_edge_aura(
                hwnd,
                edges_visible,
                "transcribing",
                st_snap.border_alpha,
                phase_sec,
            );
        } else {
            lock_confirm_rects().valid = false;
            edges_visible = render_edge_aura(
                hwnd,
                edges_visible,
                &st_snap.state,
                st_snap.border_alpha,
                phase_sec,
            );
        }
    } else {
        let click_passthrough =
            TEMP_CLICK_PASSTHROUGH_DEPTH.load(Ordering::Acquire) > 0 && confirm_snap.is_none();
        set_hud_interactive(hwnd, hud_visible && !click_passthrough);
        let next_pinned = confirm_snap.is_none() && !st_snap.user_hidden && st_snap.drawer_pinned;
        if DRAWER_PINNED.swap(next_pinned, Ordering::SeqCst) != next_pinned {
            request_mouse_hook_sync();
        }
        if let Some(ref cv) = confirm_snap {
            *lock_action_rects() = HudActionRects::default();
            render_confirm_hud(hwnd, cv, phase_sec);
            legacy_hud_visible = true;
            edges_visible = render_edge_aura(
                hwnd,
                edges_visible,
                "transcribing",
                st_snap.border_alpha,
                phase_sec,
            );
        } else {
            lock_confirm_rects().valid = false;
            let (clamped_scroll, max_scroll) = render_main_hud(hwnd, &st_snap, phase_sec);
            legacy_hud_visible = !st_snap.user_hidden;
            if clamped_scroll != st_snap.scroll_y || max_scroll != st_snap.max_scroll_y {
                let mut g = lock_state();
                g.scroll_y = clamped_scroll;
                g.max_scroll_y = max_scroll;
            }
            edges_visible = render_edge_aura(
                hwnd,
                edges_visible,
                &st_snap.state,
                st_snap.border_alpha,
                phase_sec,
            );
        }
    }

    let mut halo_active = false;
    if let Some(ref ha) = halo_snap {
        halo_active = render_halo(halo_hwnd, ha);
        halo_visible = halo_active;
        if !halo_active {
            *lock_halo() = None;
        }
    } else if halo_visible {
        let _ = ShowWindow(halo_hwnd, SW_HIDE);
        halo_visible = false;
    }

    let waiting_collapse = !st_snap.drawer_pinned
        && st_snap
            .finished_at
            .map(|t| t.elapsed() < Duration::from_secs(COLLAPSE_AFTER_DONE_SECS + 1))
            .unwrap_or(false);
    let copy_flashing = st_snap
        .copy_flash_until
        .map(|t| Instant::now() < t + Duration::from_millis(200))
        .unwrap_or(false);
    let need_timer = confirm_snap.is_some()
        || is_animated_state(&st_snap.state)
        || st_snap.worker.is_some()
        || halo_active
        || st_snap.border_alpha > 0.015
        || waiting_collapse
        || copy_flashing;

    let mut next_anim_running = anim_running;
    if need_timer && !anim_running {
        let _ = SetTimer(hwnd, TIMER_ANIM, ANIM_INTERVAL_MS, None);
        next_anim_running = true;
    } else if !need_timer && anim_running {
        let _ = KillTimer(hwnd, TIMER_ANIM);
        next_anim_running = false;
    }

    if let Some(wins) = lock_windows().as_mut() {
        wins.edges_visible = edges_visible;
        wins.halo_visible = halo_visible;
        wins.legacy_hud_visible = legacy_hud_visible;
        wins.anim_running = next_anim_running;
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
        WM_HUD_UPDATE | WM_HALO_TRIGGER | WM_CONFIRM_START => {
            if msg == WM_HUD_UPDATE {
                HUD_UPDATE_QUEUED.store(false, Ordering::Release);
            }
            tick_visuals(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            if wp.0 == TIMER_PTT_WATCHDOG {
                let mut released_any = false;
                if PTT_HELD.load(Ordering::Relaxed) {
                    let vk = PTT_VK_CODE.load(Ordering::Relaxed) as i32;
                    if (vk == 0 || (GetAsyncKeyState(vk) as u16 & 0x8000) == 0)
                        && PTT_HELD.swap(false, Ordering::SeqCst)
                    {
                        released_any = true;
                    }
                }
                if ALT_V_PTT_HELD.load(Ordering::Relaxed) {
                    let v_down = (GetAsyncKeyState(b'V' as i32) as u16 & 0x8000) != 0;
                    let alt_down = (GetAsyncKeyState(VK_MENU_CODE as i32) as u16 & 0x8000) != 0
                        || (GetAsyncKeyState(VK_LMENU_CODE as i32) as u16 & 0x8000) != 0
                        || (GetAsyncKeyState(VK_RMENU_CODE as i32) as u16 & 0x8000) != 0;
                    if !(v_down && alt_down) && ALT_V_PTT_HELD.swap(false, Ordering::SeqCst) {
                        released_any = true;
                    }
                }
                let still_held =
                    PTT_HELD.load(Ordering::Acquire) || ALT_V_PTT_HELD.load(Ordering::Acquire);
                if !still_held {
                    let _ = KillTimer(hwnd, TIMER_PTT_WATCHDOG);
                    if released_any {
                        emit_hud_signal(HudSignal::PttState(false));
                    }
                }
            } else {
                tick_visuals(hwnd);
            }
            LRESULT(0)
        }
        WM_HALO_CLEAR => {
            *lock_halo() = None;
            tick_visuals(hwnd);
            LRESULT(0)
        }
        WM_HUD_SHOW_MENU => {
            show_tray_menu(hwnd);
            LRESULT(0)
        }
        WM_HUD_PTT => {
            let active = wp.0 != 0;
            if active {
                let _ = SetTimer(hwnd, TIMER_PTT_WATCHDOG, PTT_WATCHDOG_INTERVAL_MS, None);
            } else if !PTT_HELD.load(Ordering::Acquire) && !ALT_V_PTT_HELD.load(Ordering::Acquire) {
                let _ = KillTimer(hwnd, TIMER_PTT_WATCHDOG);
            }
            emit_hud_signal(HudSignal::PttState(active));
            LRESULT(0)
        }
        WM_HUD_VOICE_TOGGLE => {
            emit_hud_signal(HudSignal::ToggleVoiceSession);
            LRESULT(0)
        }
        WM_HUD_CAPTURE_HIDE => {
            let temp_hide = wp.0 != 0 || TEMP_CAPTURE_HIDE_DEPTH.load(Ordering::Acquire) > 0;
            let excluded = should_exclude_hud_from_capture(
                HUD_CAPTURE_VISIBLE.load(Ordering::Relaxed),
                u32::from(temp_hide),
            );
            apply_hud_display_affinity(excluded);
            LRESULT(0)
        }
        WM_HUD_CLICK_PASSTHROUGH => {
            let active = (wp.0 != 0 || TEMP_CLICK_PASSTHROUGH_DEPTH.load(Ordering::Acquire) > 0)
                && !CONFIRM_ACTIVE.load(Ordering::Acquire);
            apply_hud_click_passthrough(hwnd, active);
            LRESULT(0)
        }
        WM_HUD_BALLOON => {
            if let Some((title, body)) = lock_balloon().take() {
                show_tray_balloon(hwnd, &title, &body);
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
            if rects.valid || action_rects.card_valid {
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
                    if action_rects.card_valid && point_in_rect(cx, cy, action_rects.card) {
                        return LRESULT(HTCLIENT as isize);
                    }
                }
            }
            LRESULT(HTTRANSPARENT as isize)
        }
        WM_HUD_WHEEL | WM_MOUSEWHEEL => {
            let delta = if msg == WM_HUD_WHEEL {
                PENDING_WHEEL_DELTA.swap(0, Ordering::AcqRel)
            } else {
                ((wp.0 >> 16) & 0xFFFF) as i16 as i32
            };
            let scale = hud_dpi_scale(hwnd);
            let step_px = sp(48.0, scale).max(24);
            let moved = {
                let mut g = lock_state();
                if g.drawer_pinned && g.max_scroll_y > 0 && delta != 0 {
                    let raw = (-(delta as f32) / 120.0 * step_px as f32).round() as i32;
                    let delta_px = if raw == 0 {
                        if delta > 0 { -1 } else { 1 }
                    } else {
                        raw
                    };
                    let next = (g.scroll_y + delta_px).clamp(0, g.max_scroll_y);
                    let changed = next != g.scroll_y;
                    g.scroll_y = next;
                    changed
                } else {
                    false
                }
            };
            if moved {
                tick_visuals(hwnd);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let rects = *lock_confirm_rects();
            let action_rects = *lock_action_rects();
            let cx = (lp.0 as i32 & 0xFFFF) as i16 as i32;
            let cy = ((lp.0 as i32 >> 16) & 0xFFFF) as i16 as i32;
            if !rects.valid && action_rects.card_valid && point_in_rect(cx, cy, action_rects.card) {
                show_tray_menu(hwnd);
            }
            LRESULT(0)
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
                    bump_user_interrupt_epoch();
                    let _ = resolve_active_confirm(ConfirmDecision::Stopped);
                    emit_hud_signal(HudSignal::Stop);
                    tick_visuals(hwnd);
                }
            } else if action_rects.worker_cancel_valid
                && point_in_rect(cx, cy, action_rects.worker_cancel)
            {
                emit_hud_signal(HudSignal::CancelWorkers);
            } else if action_rects.copy_btn_valid && point_in_rect(cx, cy, action_rects.copy_btn) {
                let text = {
                    let g = lock_state();
                    build_copyable_text(&g)
                };
                if copy_text_to_clipboard(hwnd, &text) {
                    lock_state().copy_flash_until =
                        Some(Instant::now() + Duration::from_millis(1800));
                    tick_visuals(hwnd);
                }
            } else if action_rects.workspace_btn_valid
                && point_in_rect(cx, cy, action_rects.workspace_btn)
            {
                emit_hud_signal(HudSignal::OpenWorkspace);
            } else if action_rects.hist_prev_valid
                && point_in_rect(cx, cy, action_rects.hist_prev)
            {
                {
                    let mut g = lock_state();
                    let view_idx = resolve_drawer_view(&g).hist_idx;
                    let next_idx = match view_idx {
                        Some(i) => (i + 1).min(g.history.len().saturating_sub(1)),
                        None => 0,
                    };
                    if next_idx < g.history.len() {
                        g.selected_history = Some(next_idx);
                        g.scroll_y = 0;
                    }
                }
                tick_visuals(hwnd);
            } else if action_rects.hist_next_valid
                && point_in_rect(cx, cy, action_rects.hist_next)
            {
                {
                    let mut g = lock_state();
                    if let Some(i) = g.selected_history {
                        if i > 0 {
                            g.selected_history = Some(i - 1);
                        } else {
                            g.selected_history = None;
                        }
                        g.scroll_y = 0;
                    }
                }
                tick_visuals(hwnd);
            } else if action_rects.toggle_drawer_valid
                && point_in_rect(cx, cy, action_rects.toggle_drawer)
            {
                {
                    let mut g = lock_state();
                    g.drawer_pinned = !g.drawer_pinned;
                    g.scroll_y = 0;
                    if !g.drawer_pinned {
                        g.selected_history = None;
                    }
                }
                tick_visuals(hwnd);
            } else if action_rects.card_valid && point_in_rect(cx, cy, action_rects.card) {
                let opened = {
                    let mut g = lock_state();
                    if !g.drawer_pinned {
                        g.drawer_pinned = true;
                        g.scroll_y = 0;
                        true
                    } else {
                        false
                    }
                };
                if opened {
                    tick_visuals(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DOUBLE_ESC => {
            // Epoch was already bumped synchronously in kb_hook right before PostMessageW.
            set_agent_active(false);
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
            bump_user_interrupt_epoch();
            set_agent_active(false);
            stop_input_hook_thread();
            let _ = resolve_active_confirm(ConfirmDecision::Cancelled);
            let _ = KillTimer(hwnd, TIMER_ANIM);
            let _ = KillTimer(hwnd, TIMER_PTT_WATCHDOG);
            PTT_HELD.store(false, Ordering::SeqCst);
            ALT_V_PTT_HELD.store(false, Ordering::SeqCst);
            let wv_opt = WV_HOST.with(|cell| cell.borrow_mut().take());
            if let Some(mut wv) = wv_opt {
                wv.destroy();
            }
            if let Some(hub) = lock_hub().take() {
                hub.shutdown();
            }
            let taken_wins = lock_windows().take();
            clear_hwnd_atomics(hwnd);
            update_hud_screen_rect([0, 0, 0, 0]);
            if let Some(mut wins) = taken_wins {
                remove_tray_icon(hwnd, &mut wins);
                if wins.halo.0 as isize != 0 {
                    let _ = DestroyWindow(wins.halo);
                }
                for eh in wins.edges {
                    if eh.0 as isize != 0 {
                        let _ = DestroyWindow(eh);
                    }
                }
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_PHYSICAL_INPUT => {
            // Epoch was already bumped synchronously in kb_hook/mouse_hook right before PostMessageW.
            set_agent_active(false);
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
            match wp.0 as i32 {
                HK_SPOTLIGHT => {
                    {
                        let mut g = lock_state();
                        g.user_hidden = false;
                    }
                    if let Some(hub) = lock_hub().as_ref() {
                        hub.toggle_spotlight();
                    }
                    tick_visuals(hwnd);
                }
                HK_STOP => {
                    bump_user_interrupt_epoch();
                    set_agent_active(false);
                    let _ = resolve_active_confirm(ConfirmDecision::Stopped);
                    if let Some(tx) = GLOBAL_SIGNAL_TX
                        .get()
                        .and_then(|m| m.lock().ok())
                        .and_then(|g| g.clone())
                    {
                        let _ = tx.send(HudSignal::Stop);
                    }
                    tick_visuals(hwnd);
                }
                HK_MUTE => {
                    if let Some(tx) = GLOBAL_SIGNAL_TX
                        .get()
                        .and_then(|m| m.lock().ok())
                        .and_then(|g| g.clone())
                    {
                        let _ = tx.send(HudSignal::Mute);
                    }
                }
                _ => {}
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
    hwnd: Arc<AtomicIsize>,
    hub: Option<HudHub>,
    ptt_shortcut: Option<String>,
}

impl HudHandle {
    pub fn start(headless: bool, takeover: bool, tx: UnboundedSender<HudSignal>) -> Self {
        let hwnd_slot = Arc::new(AtomicIsize::new(0));
        let slot_bg = hwnd_slot.clone();

        let (ptt_vk_raw, ptt_label_raw) = resolve_ptt_key_env();
        let ll_hooks_allowed = should_install_keyboard_hook(
            resolve_ll_hooks_enabled_env(),
            takeover,
            headless,
            ptt_vk_raw.is_some(),
        );
        let (ptt_vk, ptt_shortcut) = if ll_hooks_allowed {
            (ptt_vk_raw, ptt_vk_raw.map(|_| ptt_label_raw))
        } else {
            (None, None)
        };
        PTT_VK_CODE.store(ptt_vk.unwrap_or(0), Ordering::SeqCst);
        PTT_HELD.store(false, Ordering::SeqCst);
        ALT_V_PTT_HELD.store(false, Ordering::SeqCst);
        HUD_CAPTURE_VISIBLE.store(resolve_capture_visible_env(), Ordering::SeqCst);
        TEMP_CAPTURE_HIDE_DEPTH.store(0, Ordering::SeqCst);

        {
            let mut st = lock_state();
            *st = HudVisualState {
                headless,
                ..Default::default()
            };
        }
        LL_HOOKS_ALLOWED.store(ll_hooks_allowed, Ordering::SeqCst);
        AGENT_ACTIVE.store(false, Ordering::SeqCst);
        TAKEOVER_ENABLED.store(takeover, Ordering::SeqCst);
        CONFIRM_ACTIVE.store(false, Ordering::SeqCst);
        DRAWER_PINNED.store(false, Ordering::SeqCst);
        HUD_UPDATE_QUEUED.store(false, Ordering::SeqCst);
        PENDING_WHEEL_DELTA.store(0, Ordering::SeqCst);
        VOICE_HOTKEY_MODE.store(0, Ordering::SeqCst);
        VOICE_TOGGLE_DOWN.store(false, Ordering::SeqCst);
        LAST_ESC_MS.store(0, Ordering::SeqCst);
        let _ = HOOK_BOOT_TIME.get_or_init(Instant::now);
        *lock_halo() = None;
        *lock_confirm() = None;
        *lock_confirm_rects() = ConfirmButtonRects::default();
        *lock_action_rects() = HudActionRects::default();
        update_hud_screen_rect([0, 0, 0, 0]);
        *lock_balloon() = None;
        *GLOBAL_SIGNAL_TX
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());

        let want_webview =
            !headless && std::env::var("DIVE_HUD_NATIVE").as_deref() != Ok("1");
        let hub = if want_webview {
            tokio::runtime::Handle::try_current().ok().and_then(|rt| {
                let resolver: kv_core::hud_hub::ConfirmResolver = Arc::new(|dec| {
                    if matches!(dec, ConfirmDecision::Stopped | ConfirmDecision::Cancelled) {
                        bump_user_interrupt_epoch();
                        set_agent_active(false);
                    }
                    let _ = resolve_active_confirm(dec);
                    let h = HUD_HWND_ATOMIC.load(Ordering::Acquire);
                    if h != 0 {
                        unsafe {
                            let _ = PostMessageW(
                                HWND(h as *mut core::ffi::c_void),
                                WM_HUD_UPDATE,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                });
                HudHub::start_with_handle(&rt, tx, Some(resolver)).ok()
            })
        } else {
            None
        };
        let wv_url = hub.as_ref().map(|h| h.url_for_platform("win"));
        *lock_hub() = hub.clone();

        std::thread::Builder::new()
            .name("kv-hud".into())
            .spawn(move || unsafe {
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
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
                    if com_ok {
                        CoUninitialize();
                    }
                    return;
                };
                let init_affinity = if initial_capture_excluded() {
                    WDA_EXCLUDEFROMCAPTURE
                } else {
                    WDA_NONE
                };
                let _ = SetWindowDisplayAffinity(hwnd, init_affinity);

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
                    let _ = SetWindowDisplayAffinity(halo_hwnd, init_affinity);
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
                        let _ = SetWindowDisplayAffinity(eh, init_affinity);
                        *slot = eh;
                    }
                }

                HALO_HWND_ATOMIC.store(halo_hwnd.0 as isize, Ordering::Release);
                for (i, eh) in edges.iter().enumerate() {
                    EDGE_HWNDS_ATOMIC[i].store(eh.0 as isize, Ordering::Release);
                }
                HUD_HWND_ATOMIC.store(hwnd.0 as isize, Ordering::Release);

                *lock_windows() = Some(HudRuntimeWindows {
                    halo: halo_hwnd,
                    edges,
                    edges_visible: false,
                    halo_visible: false,
                    legacy_hud_visible: false,
                    interactive: false,
                    anim_running: false,
                    tray_added: false,
                    tray_icon: None,
                    tray_sig: String::new(),
                    boot_at: Instant::now(),
                });

                slot_bg.store(hwnd.0 as isize, Ordering::Release);

                if let Some(url) = wv_url {
                    let hwnd_ready = hwnd;
                    if let Some(host) = WebViewHudHost::create(hwnd, url, move || {
                        let _ = PostMessageW(hwnd_ready, WM_HUD_UPDATE, WPARAM(0), LPARAM(0));
                    }) {
                        WV_HOST.with(|cell| {
                            *cell.borrow_mut() = Some(host);
                        });
                    }
                }

                if !headless {
                    tick_visuals(hwnd);
                }

                // Register Alt+Shift+S (stop), Alt+Shift+M (mute), and Spotlight (Alt+Space, fallback Alt+Shift+Space)
                let mods = HOT_KEY_MODIFIERS(MOD_ALT.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0);
                let _ = RegisterHotKey(hwnd, HK_STOP, mods, b'S' as u32);
                let _ = RegisterHotKey(hwnd, HK_MUTE, mods, b'M' as u32);
                let alt_only = HOT_KEY_MODIFIERS(MOD_ALT.0 | MOD_NOREPEAT.0);
                let spotlight_sc = if RegisterHotKey(hwnd, HK_SPOTLIGHT, alt_only, VK_SPACE_CODE).is_ok() {
                    "Alt+Space"
                } else if RegisterHotKey(hwnd, HK_SPOTLIGHT, mods, VK_SPACE_CODE).is_ok() {
                    "Alt+Shift+Space"
                } else {
                    "Alt+Space"
                };
                if let Some(hub) = lock_hub().as_ref() {
                    hub.set_spotlight_shortcut(spotlight_sc);
                }

                // Run WH_KEYBOARD_LL (and on-demand WH_MOUSE_LL) on a dedicated minimal Win32
                // thread completely isolated from WebView2 COM STA, tray, and GDI rendering.
                let hook_join = if ll_hooks_allowed {
                    spawn_input_hook_thread()
                } else {
                    None
                };

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                stop_input_hook_thread();
                let wv_opt = WV_HOST.with(|cell| cell.borrow_mut().take());
                if let Some(mut wv) = wv_opt {
                    wv.destroy();
                }
                let _ = UnregisterHotKey(hwnd, HK_STOP);
                let _ = UnregisterHotKey(hwnd, HK_MUTE);
                let _ = UnregisterHotKey(hwnd, HK_SPOTLIGHT);
                clear_hwnd_atomics(hwnd);
                if let Some(jh) = hook_join {
                    let _ = jh.join();
                }
                if com_ok {
                    CoUninitialize();
                }
            })
            .expect("spawn hud thread");

        Self {
            hwnd: hwnd_slot,
            hub,
            ptt_shortcut,
        }
    }

    /// Return the configured single-key global push-to-talk display label on Windows
    /// (e.g. `Some("右Ctrl")` for default `DIVE_PTT_KEY=rctrl`), or `None` when disabled
    /// via `DIVE_PTT_KEY=off` or `DIVE_LL_HOOKS=0`.
    pub fn ptt_shortcut_label(&self) -> Option<String> {
        self.ptt_shortcut.clone()
    }

    pub fn hud_url(&self) -> Option<String> {
        self.hub.as_ref().map(|h| h.url_for_platform("browser"))
    }

    fn notify(&self, msg: u32) {
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 {
            if msg == WM_HUD_UPDATE && HUD_UPDATE_QUEUED.swap(true, Ordering::AcqRel) {
                return;
            }
            unsafe {
                let _ = PostMessageW(HWND(h as *mut core::ffi::c_void), msg, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Explicitly mark whether an agent turn / MCP actuation is currently running so
    /// physical takeover (`WH_MOUSE_LL` + `WM_PHYSICAL_INPUT`) is armed only when needed.
    pub fn set_takeover_active(&self, active: bool) {
        set_agent_active(active);
    }

    pub fn update(&self, ev: &HudEvent) {
        if let Some(ref hub) = self.hub {
            hub.update(ev);
        }
        if is_active_work_state(&ev.state) {
            set_agent_active(true);
        } else if matches!(
            ev.state.as_str(),
            "ready" | "standby" | "muted" | "takeover" | "error"
        ) {
            set_agent_active(false);
        }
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
                    st.selected_history = None;
                    st.scroll_y = 0;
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

    /// Push live microphone RMS audio level (`0.0..1.0`) for the Dynamic Island voice waveform.
    pub fn set_audio_level(&self, level: f32) {
        if let Some(ref hub) = self.hub {
            hub.set_audio_level(level);
        }
    }

    /// Push live per-turn KV-cache hit % and step progress to the HUD.
    pub fn set_kv_metrics(&self, metrics: HudKvMetrics) {
        if let Some(ref hub) = self.hub {
            hub.set_kv_metrics(metrics);
        }
    }

    /// Sync procedural chime sound toggle state to the HUD UI.
    pub fn set_sound_enabled(&self, enabled: bool) {
        if let Some(ref hub) = self.hub {
            hub.set_sound_enabled(enabled);
        }
    }

    /// Sync soft voice-pause state during HUD interaction to the HUD UI.
    pub fn set_hud_paused(&self, paused: bool) {
        if let Some(ref hub) = self.hub {
            hub.set_hud_paused(paused);
        }
    }

    /// Push live runtime settings & health state to the HUD Settings drawer.
    pub fn set_settings(&self, settings: kv_core::hud_hub::HudSettingsState) {
        if let Some(ref hub) = self.hub {
            hub.set_settings(settings);
        }
    }

    /// Push live in-Settings voice calibration / ASR self-test state to the HUD.
    pub fn set_voice_test(&self, state: Option<kv_core::hud_hub::HudVoiceTestState>) {
        if let Some(ref hub) = self.hub {
            hub.set_voice_test(state);
        }
    }

    /// Push discovered built-in and custom routines to the HUD quick-workflow panel.
    pub fn set_routines(&self, routines: Vec<kv_core::hud_hub::HudRoutineView>) {
        if let Some(ref hub) = self.hub {
            hub.set_routines(routines);
        }
    }

    /// Push recent pre-edit rollback snapshots to the HUD Undo panel.
    pub fn set_undo_snapshots(&self, snapshots: Vec<kv_core::hud_hub::HudUndoSnapshotView>) {
        if let Some(ref hub) = self.hub {
            hub.set_undo_snapshots(snapshots);
        }
    }

    /// Push inline restore feedback to the HUD Undo panel.
    pub fn set_undo_feedback(&self, feedback: Option<kv_core::hud_hub::HudUndoFeedback>) {
        if let Some(ref hub) = self.hub {
            hub.set_undo_feedback(feedback);
        }
    }

    /// Push sanitized recent audit trail entries to the HUD Safety/Undo panel.
    pub fn set_audit_entries(&self, entries: Vec<kv_core::hud_hub::HudAuditEntryView>) {
        if let Some(ref hub) = self.hub {
            hub.set_audit_entries(entries);
        }
    }

    /// Configure global voice hotkeys in the Windows keyboard hook:
    /// `"off"` (disabled), `"session"` / `"continuous"` (`Alt+V` tap toggle + `DIVE_PTT_KEY` hold-to-talk),
    /// or `"ptt"` (both `DIVE_PTT_KEY` and `Alt+V` hold-to-talk).
    pub fn set_voice_hotkey_mode(&self, mode: &str) {
        let code = match mode.trim().to_ascii_lowercase().as_str() {
            "ptt" => 2,
            "session" | "continuous" | "toggle" => 1,
            _ => 0,
        };
        VOICE_HOTKEY_MODE.store(code, Ordering::SeqCst);
        if code != 1 {
            VOICE_TOGGLE_DOWN.store(false, Ordering::SeqCst);
        }
        let mut need_release = false;
        if code != 2 && ALT_V_PTT_HELD.swap(false, Ordering::SeqCst) {
            need_release = !PTT_HELD.load(Ordering::Acquire);
        }
        if code == 0 && PTT_HELD.swap(false, Ordering::SeqCst) {
            need_release = true;
        }
        if need_release {
            let h = self.hwnd.load(Ordering::Acquire);
            if h != 0 {
                unsafe {
                    let _ = PostMessageW(
                        HWND(h as *mut core::ffi::c_void),
                        WM_HUD_PTT,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    }

    /// Enable or disable global `Alt+V` Push-to-Talk key capture in the Windows keyboard hook.
    pub fn set_ptt_mode(&self, enabled: bool) {
        self.set_voice_hotkey_mode(if enabled { "ptt" } else { "off" });
    }

    /// Start tracking a new assistant turn in the expanded live activity card.
    pub fn begin_turn(&self, prompt: &str) {
        set_agent_active(true);
        if let Some(ref hub) = self.hub {
            hub.begin_turn(prompt);
        }
        {
            let mut st = lock_state();
            st.state = "thinking".into();
            st.label = "思考中".into();
            st.detail.clear();
            st.prompt = prompt.trim().chars().take(300).collect();
            st.reply.clear();
            st.steps.clear();
            st.selected_history = None;
            st.scroll_y = 0;
            st.turn_started = Some(Instant::now());
            st.final_elapsed_ms = None;
            st.finished_at = None;
        }
        self.notify(WM_HUD_UPDATE);
    }

    /// Append a live step into the scrolling activity feed (auto-completing the prior step).
    pub fn push_activity(&self, ev: &ActivityEvent) {
        if let Some(ref hub) = self.hub {
            hub.push_activity(ev);
        }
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
                detail: ev.detail.trim().chars().take(240).collect(),
                done: matches!(ev.kind, ActivityKind::Done),
            });
            while st.steps.len() > MAX_STEP_ROWS {
                st.steps.pop_front();
            }
        }
        match ev.kind {
            ActivityKind::Thinking | ActivityKind::Observe | ActivityKind::Action => {
                set_agent_active(true);
            }
            ActivityKind::Done => set_agent_active(false),
            ActivityKind::Info => {}
        }
        self.notify(WM_HUD_UPDATE);
    }

    /// Mark the active turn complete, store full reply/steps into history, display the
    /// wrapped reply card, and schedule auto-collapse (unless the drawer is pinned open).
    pub fn finish_turn(&self, state: &str, label: &str, reply: &str, elapsed_ms: u64) {
        self.finish_turn_with_artifacts(state, label, reply, elapsed_ms, &[]);
    }

    /// Variant of `finish_turn` that also attaches explicit generated file paths as clickable chips.
    pub fn finish_turn_with_artifacts(
        &self,
        state: &str,
        label: &str,
        reply: &str,
        elapsed_ms: u64,
        artifacts: &[String],
    ) {
        set_agent_active(false);
        if let Some(ref hub) = self.hub {
            hub.finish_turn(state, label, reply, elapsed_ms, artifacts);
        }
        {
            let mut st = lock_state();
            for row in &mut st.steps {
                row.done = true;
            }
            let full_reply: String = reply.trim().chars().take(4000).collect();
            let first_line = full_reply
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            st.state = state.into();
            st.label = label.into();
            st.detail = if first_line.is_empty() {
                "点击查看详情 · 等待语音指令…".into()
            } else {
                first_line.chars().take(48).collect()
            };
            st.reply = full_reply.clone();
            st.final_elapsed_ms = Some(elapsed_ms);
            st.turn_started = None;
            st.finished_at = Some(Instant::now());
            if !st.prompt.is_empty() || !full_reply.is_empty() || !st.steps.is_empty() {
                let entry = HistoryEntry {
                    state: state.into(),
                    label: label.into(),
                    prompt: st.prompt.clone(),
                    reply: full_reply,
                    elapsed_ms: Some(elapsed_ms),
                    steps: st.steps.iter().cloned().collect(),
                };
                st.history.push_front(entry);
                while st.history.len() > MAX_HISTORY_ENTRIES {
                    st.history.pop_back();
                }
                st.selected_history = None;
                st.scroll_y = 0;
            }
        }
        self.notify(WM_HUD_UPDATE);
    }

    /// Programmatically pin or collapse the expandable top-right detail drawer.
    pub fn set_drawer_pinned(&self, pinned: bool) {
        if let Some(ref hub) = self.hub {
            hub.set_drawer_open(pinned);
        }
        {
            let mut st = lock_state();
            st.drawer_pinned = pinned;
            st.scroll_y = 0;
            if !pinned {
                st.selected_history = None;
            }
        }
        self.notify(WM_HUD_UPDATE);
    }

    /// Scroll the pinned detail drawer by a pixel delta (positive = down, negative = up).
    pub fn scroll_drawer_by(&self, delta_px: i32) {
        {
            let mut st = lock_state();
            if st.drawer_pinned && st.max_scroll_y > 0 {
                st.scroll_y = (st.scroll_y + delta_px).clamp(0, st.max_scroll_y);
            }
        }
        self.notify(WM_HUD_UPDATE);
    }

    /// Return `(drawer_pinned, scroll_y, max_scroll_y, history_len)` for integration testing.
    pub fn drawer_metrics(&self) -> (bool, i32, i32, usize) {
        let st = lock_state();
        if let Some(ref hub) = self.hub {
            if hud_webview::is_webview_active() {
                return (hub.is_drawer_open(), st.scroll_y, st.max_scroll_y, hub.history_len());
            }
        }
        (st.drawer_pinned, st.scroll_y, st.max_scroll_y, st.history.len())
    }

    /// Whether the WebView2 macOS glass frontend is currently active.
    pub fn is_webview_active(&self) -> bool {
        hud_webview::is_webview_active()
    }

    /// Update the integrated slow-brain worker dock strip inside the glass capsule HUD
    /// and system tray tooltip/badge.
    pub fn set_worker_status(&self, status: Option<WorkerHudStatus>) {
        if let Some(ref hub) = self.hub {
            hub.set_worker_status(status.clone());
        }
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
        let h = self.hwnd.load(Ordering::Acquire);
        let headless = lock_state().headless;
        if h == 0 || headless {
            return ConfirmDecision::Cancelled;
        }
        let timeout_secs = req.timeout_secs.clamp(2, 60);
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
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
                    deadline,
                },
                reply: Some(tx),
            });
            CONFIRM_ACTIVE.store(true, Ordering::SeqCst);
        }
        if let Some(ref hub) = self.hub {
            hub.set_confirm(&req.action_label, &req.detail, deadline);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_step(summary: &str, detail: &str, ms: u64) -> StepRow {
        StepRow {
            kind: ActivityKind::Action,
            elapsed_ms: ms,
            summary: summary.into(),
            detail: detail.into(),
            done: true,
        }
    }

    #[test]
    fn drawer_view_falls_back_to_latest_history_when_live_cleared() {
        let mut st = HudVisualState::default();
        st.history.push_front(HistoryEntry {
            state: "ready".into(),
            label: "已完成".into(),
            prompt: "帮我查一下今天的日程".into(),
            reply: "今天下午 3 点有例会，5 点有评审。".into(),
            elapsed_ms: Some(2450),
            steps: vec![sample_step("读取日历", "2 条日程", 1200)],
        });
        let view = resolve_drawer_view(&st);
        assert_eq!(view.prompt, "帮我查一下今天的日程");
        assert_eq!(view.reply, "今天下午 3 点有例会，5 点有评审。");
        assert_eq!(view.hist_idx, Some(0));
        assert_eq!(view.hist_total, 1);
        assert!(!view.is_live_active);
        assert_eq!(build_copyable_text(&st), "今天下午 3 点有例会，5 点有评审。");
    }

    #[test]
    fn build_copyable_text_formats_steps_and_worker_when_reply_empty() {
        let mut st = HudVisualState {
            state: "acting".into(),
            label: "操作中".into(),
            prompt: "整理下载目录".into(),
            ..Default::default()
        };
        st.steps.push_back(sample_step("扫描文件", "12 个文件", 450));
        st.worker = Some(WorkerHudStatus {
            running_count: 1,
            job_id: "bg-7".into(),
            task_preview: "行业调研".into(),
            stage: "汇总结论".into(),
            elapsed_sec: 18,
            recent_step: "写入 markdown".into(),
            recent_steps: vec!["搜索竞品".into(), "写入 markdown".into()],
            yielded_for_fg: false,
        });
        let txt = build_copyable_text(&st);
        assert!(txt.contains("指令：整理下载目录"));
        assert!(txt.contains("[0.5s] 扫描文件 — 12 个文件"));
        assert!(txt.contains("慢脑 bg-7 (18s)：汇总结论"));
        assert!(txt.contains("写入 markdown"));
    }

    #[test]
    fn resolves_default_and_custom_ptt_keys() {
        // Default & explicit Right Ctrl (0xA3)
        assert_eq!(
            resolve_ptt_key_from_str(""),
            (Some(VK_RCONTROL_CODE), "右Ctrl".into())
        );
        assert_eq!(
            resolve_ptt_key_from_str("rctrl"),
            (Some(VK_RCONTROL_CODE), "右Ctrl".into())
        );
        assert_eq!(
            resolve_ptt_key_from_str("  RCTRL "),
            (Some(VK_RCONTROL_CODE), "右Ctrl".into())
        );
        assert_eq!(
            resolve_ptt_key_from_str("unknown_fallback"),
            (Some(VK_RCONTROL_CODE), "右Ctrl".into())
        );

        // Supported custom single-key PTT bindings
        for ralt in ["ralt", "RightAlt", "right_alt", "right-alt"] {
            assert_eq!(
                resolve_ptt_key_from_str(ralt),
                (Some(VK_RMENU_CODE), "右Alt".into())
            );
        }
        assert_eq!(resolve_ptt_key_from_str("f2"), (Some(0x71), "F2".into()));
        assert_eq!(resolve_ptt_key_from_str("F8"), (Some(0x77), "F8".into()));
        assert_eq!(resolve_ptt_key_from_str("f9"), (Some(0x78), "F9".into()));
        assert_eq!(
            resolve_ptt_key_from_str("pause"),
            (Some(0x13), "Pause".into())
        );
        assert_eq!(
            resolve_ptt_key_from_str("scrolllock"),
            (Some(0x91), "ScrollLock".into())
        );
        assert_eq!(
            resolve_ptt_key_from_str("scroll"),
            (Some(0x91), "ScrollLock".into())
        );
        assert_eq!(
            resolve_ptt_key_from_str("capslock"),
            (Some(0x14), "CapsLock".into())
        );
        assert_eq!(
            resolve_ptt_key_from_str("caps"),
            (Some(0x14), "CapsLock".into())
        );

        // Explicit disable values
        for off in ["off", "OFF", "none", "0", "disabled"] {
            assert_eq!(resolve_ptt_key_from_str(off), (None, "未启用".into()));
        }
    }

    #[test]
    fn keyboard_hook_installs_for_voice_or_hud_unless_ll_hooks_disabled() {
        // Default non-headless HUD (even in idle/standby with takeover off and PTT off) -> installed
        assert!(should_install_keyboard_hook(true, false, false, false));
        assert!(should_install_keyboard_hook(true, true, false, true));
        // Headless with default Right Ctrl PTT enabled -> still installed
        assert!(should_install_keyboard_hook(true, false, true, true));
        // Headless with takeover on -> installed
        assert!(should_install_keyboard_hook(true, true, true, false));
        // Headless with both takeover and single-key PTT off -> not needed
        assert!(!should_install_keyboard_hook(true, false, true, false));
        // DIVE_LL_HOOKS=0 disables unconditionally
        assert!(!should_install_keyboard_hook(false, true, false, true));
    }

    #[test]
    fn parses_ll_hooks_escape_hatch() {
        assert!(parse_ll_hooks_enabled_from_str(""));
        assert!(parse_ll_hooks_enabled_from_str("1"));
        assert!(parse_ll_hooks_enabled_from_str("true"));
        assert!(!parse_ll_hooks_enabled_from_str("0"));
        assert!(!parse_ll_hooks_enabled_from_str("false"));
        assert!(!parse_ll_hooks_enabled_from_str("OFF"));
        assert!(!parse_ll_hooks_enabled_from_str("no"));
        assert!(!parse_ll_hooks_enabled_from_str("disabled"));
    }

    #[test]
    fn self_injected_filter_only_blocks_kvdive_magic_tag() {
        assert!(is_self_injected_input(crate::KVDIVE_INPUT_EXTRA_INFO));
        assert!(!is_self_injected_input(0));
        // Third-party SendInput (e.g. UU Remote / ToDesk / RDP) passes through cleanly
        assert!(!is_self_injected_input(0x1234_5678));
    }

    #[test]
    fn physical_takeover_and_mouse_hook_are_gated_on_active_turn_or_gdi_drawer() {
        // Idle WebView2 HUD: never emit takeover, never install WH_MOUSE_LL
        assert!(!should_emit_physical_takeover(true, false, false));
        assert!(!should_install_mouse_hook(true, true, false, true, false));
        assert!(!should_install_mouse_hook(true, true, false, true, true));

        // Active agent turn with takeover enabled: both takeover and WH_MOUSE_LL armed
        assert!(should_emit_physical_takeover(true, true, false));
        assert!(should_install_mouse_hook(true, true, true, true, false));
        // Confirm overlay active suppresses physical takeover signal
        assert!(!should_emit_physical_takeover(true, true, true));
        // Takeover disabled: never emit takeover, no mouse hook unless GDI drawer pinned
        assert!(!should_emit_physical_takeover(false, true, false));
        assert!(!should_install_mouse_hook(true, false, true, true, false));

        // Legacy GDI HUD with pinned drawer installs WH_MOUSE_LL for wheel scrolling
        assert!(should_install_mouse_hook(true, false, false, false, true));
        assert!(!should_install_mouse_hook(true, false, false, false, false));

        // DIVE_LL_HOOKS=0 disables WH_MOUSE_LL unconditionally
        assert!(!should_install_mouse_hook(false, true, true, false, true));
    }

    #[test]
    fn parses_capture_visible_env_with_default_true_and_both_var_names() {
        // Default: visible to OBS / remote desktop, transiently excluded during own GDI capture
        assert!(resolve_capture_visible_from_opts(None, None));
        assert!(resolve_capture_visible_from_opts(Some(""), Some("")));
        assert!(resolve_capture_visible_from_opts(Some("1"), None));
        assert!(resolve_capture_visible_from_opts(None, Some("true")));

        // Either DIVE_HUD_CAPTURE_VISIBLE=0 or DIVE_CAPTURE_VISIBLE=0 disables capture visibility
        for off in ["0", "false", "OFF", "no", "disabled"] {
            assert!(!resolve_capture_visible_from_opts(Some(off), None));
            assert!(!resolve_capture_visible_from_opts(None, Some(off)));
        }

        // DIVE_HUD_CAPTURE_VISIBLE takes precedence when both are set
        assert!(!resolve_capture_visible_from_opts(Some("0"), Some("1")));
        assert!(resolve_capture_visible_from_opts(Some("1"), Some("0")));

        // Effective affinity predicate
        assert!(should_exclude_hud_from_capture(false, 0));
        assert!(should_exclude_hud_from_capture(false, 1));
        assert!(!should_exclude_hud_from_capture(true, 0));
        assert!(should_exclude_hud_from_capture(true, 1));
    }

    #[test]
    fn capture_exclude_guard_raii_handles_nesting_and_disabled_modes() {
        static TEST_DEPTH: AtomicU32 = AtomicU32::new(0);
        static RESTORE_COUNT: AtomicU32 = AtomicU32::new(0);
        fn count_restore() {
            RESTORE_COUNT.fetch_add(1, Ordering::SeqCst);
        }

        TEST_DEPTH.store(0, Ordering::SeqCst);
        RESTORE_COUNT.store(0, Ordering::SeqCst);
        let mut hide_count = 0u32;

        // Permanently excluded (capture_visible=false) or headless (has_hwnd=false): no-op guard
        {
            let _g1 = begin_capture_exclusion_with(
                false,
                true,
                &TEST_DEPTH,
                || hide_count += 1,
                count_restore,
            );
            let _g2 = begin_capture_exclusion_with(
                true,
                false,
                &TEST_DEPTH,
                || hide_count += 1,
                count_restore,
            );
            assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 0);
        }
        assert_eq!(hide_count, 0);
        assert_eq!(RESTORE_COUNT.load(Ordering::SeqCst), 0);

        // Nested active capture guards hide once on 0->1 and restore once on 1->0
        {
            let outer = begin_capture_exclusion_with(
                true,
                true,
                &TEST_DEPTH,
                || hide_count += 1,
                count_restore,
            );
            assert_eq!(hide_count, 1);
            assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 1);
            assert_eq!(RESTORE_COUNT.load(Ordering::SeqCst), 0);

            {
                let inner = begin_capture_exclusion_with(
                    true,
                    true,
                    &TEST_DEPTH,
                    || hide_count += 1,
                    count_restore,
                );
                assert_eq!(hide_count, 1, "nested guard must not re-hide");
                assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 2);
                drop(inner);
            }

            assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 1);
            assert_eq!(
                RESTORE_COUNT.load(Ordering::SeqCst),
                0,
                "dropping inner guard must not restore while outer capture is active"
            );
            drop(outer);
        }
        assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 0);
        assert_eq!(RESTORE_COUNT.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn click_passthrough_guard_raii_handles_overlap_confirm_and_nesting() {
        static TEST_DEPTH: AtomicU32 = AtomicU32::new(0);
        static RESTORE_COUNT: AtomicU32 = AtomicU32::new(0);
        fn count_restore() {
            RESTORE_COUNT.fetch_add(1, Ordering::SeqCst);
        }

        TEST_DEPTH.store(0, Ordering::SeqCst);
        RESTORE_COUNT.store(0, Ordering::SeqCst);
        let mut enter_count = 0u32;

        // Non-overlapping, headless, or active Confirm modal -> zero-overhead no-op
        {
            let _g1 = begin_click_passthrough_with(
                false,
                true,
                false,
                &TEST_DEPTH,
                || enter_count += 1,
                count_restore,
            );
            let _g2 = begin_click_passthrough_with(
                true,
                false,
                false,
                &TEST_DEPTH,
                || enter_count += 1,
                count_restore,
            );
            let _g3 = begin_click_passthrough_with(
                true,
                true,
                true,
                &TEST_DEPTH,
                || enter_count += 1,
                count_restore,
            );
            assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 0);
        }
        assert_eq!(enter_count, 0);
        assert_eq!(RESTORE_COUNT.load(Ordering::SeqCst), 0);

        // Overlapping click/drag with nested guard enters once on 0->1 and restores once on 1->0
        {
            let outer = begin_click_passthrough_with(
                true,
                true,
                false,
                &TEST_DEPTH,
                || enter_count += 1,
                count_restore,
            );
            assert_eq!(enter_count, 1);
            assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 1);
            {
                let inner = begin_click_passthrough_with(
                    true,
                    true,
                    false,
                    &TEST_DEPTH,
                    || enter_count += 1,
                    count_restore,
                );
                assert_eq!(enter_count, 1);
                assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 2);
                drop(inner);
            }
            assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 1);
            assert_eq!(RESTORE_COUNT.load(Ordering::SeqCst), 0);
            drop(outer);
        }
        assert_eq!(TEST_DEPTH.load(Ordering::SeqCst), 0);
        assert_eq!(RESTORE_COUNT.load(Ordering::SeqCst), 1);
    }
}
