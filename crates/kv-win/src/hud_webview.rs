//! Thin native Win32 + WebView2 Acrylic host for the cross-platform macOS-style HUD frontend.
//! Runs in software-composited mode (`+0 MiB` VRAM, ~87 MB private RAM), keeps `WS_EX_NOACTIVATE`
//! by default (only allowing focus on-demand when typing in the composer/settings), and stays
//! visible to screen recording / remote desktop while transiently applying `WDA_EXCLUDEFROMCAPTURE`
//! during KV-Dive's own GDI screenshots (configurable via `DIVE_HUD_CAPTURE_VISIBLE` / `DIVE_CAPTURE_VISIBLE`).

#![cfg(windows)]

use serde::Deserialize;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller,
    ICoreWebView2Controller2, ICoreWebView2EnvironmentOptions, COREWEBVIEW2_COLOR,
    COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
};
use webview2_com::{
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, WebMessageReceivedEventHandler,
};
use windows::core::{w, Interface, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId,
};
use windows::Win32::System::WinRT::EventRegistrationToken;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos,
    GetForegroundWindow, GetSystemMetrics, GetWindow, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsChild, IsWindow, KillTimer, PostMessageW, RegisterClassW,
    SetForegroundWindow, SetTimer, SetWindowDisplayAffinity, SetWindowLongW, SetWindowPos,
    ShowWindow, ASFW_ANY, GWL_EXSTYLE, GW_OWNER, HWND_TOPMOST, MA_NOACTIVATE, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, WA_INACTIVE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    WM_ACTIVATE, WM_MOUSEACTIVATE, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::hud_win::{
    copy_text_to_clipboard, hud_dpi_scale, initial_capture_excluded, primary_work_area,
    set_webview_confirm_rects, update_hud_screen_rect, WM_HUD_SHOW_MENU,
};

static WEBVIEW_ACTIVE: AtomicBool = AtomicBool::new(false);
static WEBVIEW_FOCUSABLE: AtomicBool = AtomicBool::new(false);
static WEBVIEW_BROWSER_PID: AtomicU32 = AtomicU32::new(0);
const TIMER_GUARD_NOACTIVATE: usize = 201;
// Safety fallback well above software-composited WebView2's ~100-150ms cross-process activation
// + IPC round-trip so clicking non-input HUD buttons returns focus to the prior foreground app
// while clicking composer / spotlight / settings inputs still cancels the timer cleanly.
const NOACTIVATE_GUARD_MS: u32 = 220;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DockCorner {
    #[default]
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
}

impl DockCorner {
    fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "top-left" | "top_left" | "topleft" | "tl" => Self::TopLeft,
            "bottom-right" | "bottom_right" | "bottomright" | "br" => Self::BottomRight,
            "bottom-left" | "bottom_left" | "bottomleft" | "bl" => Self::BottomLeft,
            _ => Self::TopRight,
        }
    }
}

pub(crate) fn compute_dock_origin(
    work: [i32; 4],
    w: i32,
    h: i32,
    margin: i32,
    corner: DockCorner,
) -> (i32, i32) {
    let raw = match corner {
        DockCorner::TopRight => (work[2] - w - margin, work[1] + margin),
        DockCorner::TopLeft => (work[0] + margin, work[1] + margin),
        DockCorner::BottomRight => (work[2] - w - margin, work[3] - h - margin),
        DockCorner::BottomLeft => (work[0] + margin, work[3] - h - margin),
    };
    let nx = raw.0.clamp(work[0], (work[2] - w).max(work[0]));
    let ny = raw.1.clamp(work[1], (work[3] - h).max(work[1]));
    (nx, ny)
}

#[derive(Default)]
struct WebViewGeoState {
    hud_owner_hwnd: isize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    user_dragged: bool,
    dock_corner: DockCorner,
    hidden: bool,
    click_passthrough: bool,
    prev_fg: isize,
}

static WV_GEO: OnceLock<Mutex<WebViewGeoState>> = OnceLock::new();

fn lock_geo() -> std::sync::MutexGuard<'static, WebViewGeoState> {
    WV_GEO
        .get_or_init(|| Mutex::new(WebViewGeoState::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn is_webview_active() -> bool {
    WEBVIEW_ACTIVE.load(Ordering::Relaxed)
}

#[inline]
fn should_skip_redundant_focusable_true(already_focusable: bool, is_foreground: bool) -> bool {
    already_focusable && is_foreground
}

#[inline]
fn should_move_focus_to_webview(cur_fg: isize, self_hwnd: isize, cur_focus: isize) -> bool {
    cur_fg != self_hwnd || cur_focus == self_hwnd
}

#[inline]
fn should_restore_prev_foreground(prev_fg: isize, self_hwnd: isize, cur_fg: isize) -> bool {
    prev_fg != 0 && prev_fg != self_hwnd && cur_fg == self_hwnd
}

#[inline]
fn should_arm_noactivate_guard(active_state: u32, is_focusable: bool) -> bool {
    active_state != WA_INACTIVE && !is_focusable
}

/// Keep the HUD host focusable across `WM_ACTIVATE(WA_INACTIVE)` when deactivation goes to
/// an owned/child popup or a WebView2 browser-process window (`msedgewebview2.exe`, which hosts
/// Chromium's native `<select>` dropdown `Chrome_WidgetWin_*` popups), while still revoking
/// focusability cleanly when the user clicks an unrelated external application.
#[inline]
fn should_keep_focusable_on_deactivate(
    target_owned_by_hud: bool,
    target_pid: u32,
    current_pid: u32,
    webview_browser_pid: u32,
) -> bool {
    target_owned_by_hud
        || (target_pid != 0
            && (target_pid == current_pid
                || (webview_browser_pid != 0 && target_pid == webview_browser_pid)))
}

#[inline]
fn record_prev_fg_on_activate(
    existing_prev_fg: isize,
    deactivated_hwnd: isize,
    self_hwnd: isize,
) -> isize {
    if existing_prev_fg == 0 && deactivated_hwnd != 0 && deactivated_hwnd != self_hwnd {
        deactivated_hwnd
    } else {
        existing_prev_fg
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostMsg {
    Resize {
        w: f32,
        h: f32,
        #[serde(default)]
        centered: bool,
    },
    MoveBy {
        dx: f32,
        dy: f32,
    },
    SetFocusable {
        value: bool,
    },
    SetTheme {
        theme: String,
    },
    SetDockCorner {
        corner: String,
    },
    CopyText {
        text: String,
    },
    ContextMenu,
    ConfirmRects {
        confirm: [i32; 4],
        cancel: [i32; 4],
        stop: [i32; 4],
    },
}

pub struct WebViewHudHost {
    hwnd: HWND,
    controller: Rc<RefCell<Option<ICoreWebView2Controller>>>,
}

unsafe fn set_noactivate_style(hwnd: HWND, noactivate: bool) {
    let cur = GetWindowLongW(hwnd, GWL_EXSTYLE);
    let next = if noactivate {
        cur | (WS_EX_NOACTIVATE.0 as i32)
    } else {
        cur & !(WS_EX_NOACTIVATE.0 as i32)
    };
    if next != cur {
        let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, next);
    }
}

const WM_DPICHANGED_MSG: u32 = 0x02E0;

thread_local! {
    static ACTIVE_WV_CTRL: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
}

unsafe extern "system" fn wv_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            if WEBVIEW_FOCUSABLE.load(Ordering::Relaxed) {
                DefWindowProcW(hwnd, msg, wp, lp)
            } else {
                LRESULT(MA_NOACTIVATE as isize)
            }
        }
        WM_ACTIVATE => {
            let active_state = (wp.0 & 0xFFFF) as u32;
            if active_state == WA_INACTIVE {
                // Chromium's native `<select>` dropdown popup (`Chrome_WidgetWin_*`) runs inside
                // `msedgewebview2.exe`, so cross-process `WM_ACTIVATE(WA_INACTIVE)` may arrive
                // with `lParam == 0` while `GetForegroundWindow()` holds the popup HWND.
                let mut target = HWND(lp.0 as *mut core::ffi::c_void);
                if target.0.is_null() {
                    let fg = GetForegroundWindow();
                    if !fg.0.is_null() && fg != hwnd {
                        target = fg;
                    }
                }
                let mut target_pid: u32 = 0;
                let target_owned_by_hud = if !target.0.is_null() {
                    let _ = GetWindowThreadProcessId(target, Some(&mut target_pid));
                    let owner = GetWindow(target, GW_OWNER).unwrap_or_default();
                    owner == hwnd || IsChild(hwnd, target).as_bool()
                } else {
                    false
                };
                if WEBVIEW_FOCUSABLE.load(Ordering::Acquire)
                    && should_keep_focusable_on_deactivate(
                        target_owned_by_hud,
                        target_pid,
                        GetCurrentProcessId(),
                        WEBVIEW_BROWSER_PID.load(Ordering::Relaxed),
                    )
                {
                    let _ = KillTimer(hwnd, TIMER_GUARD_NOACTIVATE);
                    DefWindowProcW(hwnd, msg, wp, lp)
                } else {
                    let _ = KillTimer(hwnd, TIMER_GUARD_NOACTIVATE);
                    lock_geo().prev_fg = 0;
                    if WEBVIEW_FOCUSABLE.swap(false, Ordering::SeqCst) {
                        set_noactivate_style(hwnd, true);
                    }
                    DefWindowProcW(hwnd, msg, wp, lp)
                }
            } else if should_arm_noactivate_guard(
                active_state,
                WEBVIEW_FOCUSABLE.load(Ordering::Relaxed),
            ) {
                // Chromium's child window can briefly activate our WS_EX_NOACTIVATE host on
                // click. Record the prior foreground window and arm a 220ms fallback guard timer:
                // - If the user clicked a composer, spotlight, or settings input/select, JS
                //   pointerdown sends SetFocusable(true) within ~100-150ms, cancels the timer,
                //   and inherits prev_fg with zero focus bounce.
                // - If the user clicked a non-input HUD button, the 220ms timer restores the
                //   previous foreground app cleanly without stealing focus.
                set_noactivate_style(hwnd, true);
                {
                    let mut g = lock_geo();
                    g.prev_fg = record_prev_fg_on_activate(g.prev_fg, lp.0, hwnd.0 as isize);
                }
                let _ = SetTimer(hwnd, TIMER_GUARD_NOACTIVATE, NOACTIVATE_GUARD_MS, None);
                DefWindowProcW(hwnd, msg, wp, lp)
            } else {
                let _ = KillTimer(hwnd, TIMER_GUARD_NOACTIVATE);
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
        WM_TIMER => {
            if wp.0 == TIMER_GUARD_NOACTIVATE {
                let _ = KillTimer(hwnd, TIMER_GUARD_NOACTIVATE);
                if !WEBVIEW_FOCUSABLE.load(Ordering::Acquire) {
                    set_noactivate_style(hwnd, true);
                    let prev = {
                        let mut g = lock_geo();
                        let p = g.prev_fg;
                        g.prev_fg = 0;
                        p
                    };
                    let cur_fg = GetForegroundWindow();
                    if should_restore_prev_foreground(prev, hwnd.0 as isize, cur_fg.0 as isize) {
                        let prev_hwnd = HWND(prev as *mut core::ffi::c_void);
                        if IsWindow(prev_hwnd).as_bool() {
                            let _ = SetForegroundWindow(prev_hwnd);
                        }
                    }
                }
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
        WM_DPICHANGED_MSG if lp.0 != 0 => {
            // Re-scale HUD window cleanly when dragged between monitors with different DPI scaling
            // (e.g., 150% laptop screen <-> 100% external monitor).
            let suggested = &*(lp.0 as *const RECT);
            let w = (suggested.right - suggested.left).max(120);
            let h = (suggested.bottom - suggested.top).max(32);
            let x = suggested.left;
            let y = suggested.top;
            {
                let mut g = lock_geo();
                g.x = x;
                g.y = y;
                g.w = w;
                g.h = h;
            }
            ACTIVE_WV_CTRL.with(|cell| {
                let b = cell.borrow();
                apply_window_bounds(hwnd, b.as_ref(), x, y, w, h);
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn apply_window_bounds(
    hwnd: HWND,
    ctrl: Option<&ICoreWebView2Controller>,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) {
    let _ = SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        x,
        y,
        w,
        h,
        SWP_NOACTIVATE | SWP_NOZORDER,
    );
    if let Some(c) = ctrl {
        let _ = c.SetBounds(RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        });
    }
    update_hud_screen_rect([x, y, x + w, y + h]);
}

unsafe fn monitor_work_and_scale_for_point(pt: POINT, fallback_hwnd: HWND) -> (RECT, f32) {
    let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let work = if !hmon.is_invalid()
        && GetMonitorInfoW(hmon, &mut info).as_bool()
        && info.rcWork.right > info.rcWork.left
        && info.rcWork.bottom > info.rcWork.top
    {
        info.rcWork
    } else {
        primary_work_area()
    };
    let mut dpi_x: u32 = 0;
    let mut dpi_y: u32 = 0;
    let scale = if !hmon.is_invalid()
        && GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
        && dpi_x >= 96
    {
        (dpi_x as f32 / 96.0).clamp(1.0, 3.0)
    } else {
        hud_dpi_scale(fallback_hwnd)
    };
    (work, scale)
}

unsafe fn virtual_desktop_bounds() -> RECT {
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    if vw > 0 && vh > 0 {
        RECT {
            left: vx,
            top: vy,
            right: vx + vw,
            bottom: vy + vh,
        }
    } else {
        primary_work_area()
    }
}

unsafe fn handle_host_message(
    hwnd: HWND,
    ctrl_holder: &Rc<RefCell<Option<ICoreWebView2Controller>>>,
    wv_opt: Option<&ICoreWebView2>,
    raw: &str,
) {
    let Ok(msg) = serde_json::from_str::<HostMsg>(raw) else {
        return;
    };
    let base_scale = hud_dpi_scale(hwnd);

    match msg {
        HostMsg::Resize { w, h, centered } => {
            let (work, scale) = if centered {
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() {
                    monitor_work_and_scale_for_point(pt, hwnd)
                } else {
                    (primary_work_area(), base_scale)
                }
            } else {
                let g = lock_geo();
                if g.user_dragged {
                    let center = POINT {
                        x: g.x + g.w / 2,
                        y: g.y + g.h / 2,
                    };
                    drop(g);
                    monitor_work_and_scale_for_point(center, hwnd)
                } else {
                    (primary_work_area(), base_scale)
                }
            };
            let margin = (18.0 * scale).round() as i32;
            let phys_w = (w * scale).round().clamp(120.0, 960.0) as i32;
            let phys_h = (h * scale).round().clamp(32.0, 1080.0) as i32;
            let work_w = (work.right - work.left).max(640);
            let work_h = (work.bottom - work.top).max(480);
            let (nx, ny, hidden) = {
                let mut g = lock_geo();
                let (raw_x, raw_y) = if centered {
                    (
                        work.left + (work_w - phys_w) / 2,
                        work.top + ((work_h as f32) * 0.17).round() as i32,
                    )
                } else if g.user_dragged {
                    (g.x, g.y)
                } else {
                    compute_dock_origin(
                        [work.left, work.top, work.right, work.bottom],
                        phys_w,
                        phys_h,
                        margin,
                        g.dock_corner,
                    )
                };
                let nx = raw_x.clamp(work.left, (work.right - phys_w).max(work.left));
                let ny = raw_y.clamp(work.top, (work.bottom - phys_h).max(work.top));
                if !centered {
                    g.x = nx;
                    g.y = ny;
                }
                g.w = phys_w;
                g.h = phys_h;
                (nx, ny, g.hidden)
            };
            let ctrl_ref = ctrl_holder.borrow();
            apply_window_bounds(hwnd, ctrl_ref.as_ref(), nx, ny, phys_w, phys_h);
            if hidden {
                update_hud_screen_rect([0, 0, 0, 0]);
            }
        }
        HostMsg::MoveBy { dx, dy } => {
            let pdx = (dx * base_scale).round() as i32;
            let pdy = (dy * base_scale).round() as i32;
            if pdx == 0 && pdy == 0 {
                return;
            }
            let vdesk = virtual_desktop_bounds();
            let (nx, ny, w, h) = {
                let mut g = lock_geo();
                g.user_dragged = true;
                g.x = (g.x + pdx).clamp(vdesk.left, (vdesk.right - g.w).max(vdesk.left));
                g.y = (g.y + pdy).clamp(vdesk.top, (vdesk.bottom - g.h).max(vdesk.top));
                (g.x, g.y, g.w, g.h)
            };
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                nx,
                ny,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
            );
            update_hud_screen_rect([nx, ny, nx + w, ny + h]);
        }
        HostMsg::SetFocusable { value } => {
            let _ = KillTimer(hwnd, TIMER_GUARD_NOACTIVATE);
            if value {
                let cur_fg = GetForegroundWindow();
                if should_skip_redundant_focusable_true(
                    WEBVIEW_FOCUSABLE.load(Ordering::Acquire),
                    cur_fg == hwnd,
                ) {
                    // Already focusable & foreground: never call SetFocus(hwnd) on the outer
                    // host HWND, which yanks focus out of Chromium and triggers blur ping-pong.
                    return;
                }
                {
                    let mut g = lock_geo();
                    if cur_fg.0 as isize != 0 && cur_fg != hwnd {
                        g.prev_fg = cur_fg.0 as isize;
                    }
                }
                WEBVIEW_FOCUSABLE.store(true, Ordering::SeqCst);
                set_noactivate_style(hwnd, false);
                let cur_focus = GetFocus();
                let need_move_focus = should_move_focus_to_webview(
                    cur_fg.0 as isize,
                    hwnd.0 as isize,
                    cur_focus.0 as isize,
                );
                if cur_fg != hwnd {
                    let my_tid = GetCurrentThreadId();
                    let fg_tid = if cur_fg.0 as isize != 0 {
                        GetWindowThreadProcessId(cur_fg, None)
                    } else {
                        0
                    };
                    let attached = fg_tid != 0
                        && fg_tid != my_tid
                        && AttachThreadInput(fg_tid, my_tid, true).as_bool();
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    let _ = SetForegroundWindow(hwnd);
                    if attached {
                        let _ = AttachThreadInput(fg_tid, my_tid, false);
                    }
                }
                if need_move_focus {
                    if let Some(ctrl) = ctrl_holder.borrow().as_ref() {
                        let _ = ctrl.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
                    } else {
                        let _ = SetFocus(hwnd);
                    }
                    if let Some(wv) = wv_opt {
                        let js = HSTRING::from(
                            "(function(){var ae=document.activeElement;if(ae&&(ae.tagName==='INPUT'||ae.tagName==='TEXTAREA'||ae.tagName==='SELECT'))return;var el=document.getElementById('spotlight-input')||document.getElementById('composer-input');if(el&&ae!==el){el.focus();}})();",
                        );
                        let _ = wv.ExecuteScript(PCWSTR(js.as_ptr()), None);
                    }
                }
            } else {
                WEBVIEW_FOCUSABLE.store(false, Ordering::SeqCst);
                set_noactivate_style(hwnd, true);
                let prev = {
                    let mut g = lock_geo();
                    let p = g.prev_fg;
                    g.prev_fg = 0;
                    p
                };
                let cur_fg = GetForegroundWindow();
                if should_restore_prev_foreground(prev, hwnd.0 as isize, cur_fg.0 as isize) {
                    let prev_hwnd = HWND(prev as *mut core::ffi::c_void);
                    if IsWindow(prev_hwnd).as_bool() {
                        let _ = SetForegroundWindow(prev_hwnd);
                    }
                }
            }
        }
        HostMsg::SetTheme { theme } => {
            let dark_val: i32 = if theme.eq_ignore_ascii_case("light") {
                0
            } else {
                1
            };
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark_val as *const _ as *const _,
                std::mem::size_of_val(&dark_val) as u32,
            );
        }
        HostMsg::SetDockCorner { corner } => {
            let parsed = DockCorner::from_str_lossy(&corner);
            let work = primary_work_area();
            let margin = (18.0 * base_scale).round() as i32;
            let (nx, ny, w, h, hidden) = {
                let mut g = lock_geo();
                g.dock_corner = parsed;
                g.user_dragged = false;
                let (nx, ny) = compute_dock_origin(
                    [work.left, work.top, work.right, work.bottom],
                    g.w,
                    g.h,
                    margin,
                    parsed,
                );
                g.x = nx;
                g.y = ny;
                (nx, ny, g.w, g.h, g.hidden)
            };
            let ctrl_ref = ctrl_holder.borrow();
            apply_window_bounds(hwnd, ctrl_ref.as_ref(), nx, ny, w, h);
            if hidden {
                update_hud_screen_rect([0, 0, 0, 0]);
            }
        }
        HostMsg::CopyText { text } => {
            let _ = copy_text_to_clipboard(hwnd, &text);
        }
        HostMsg::ContextMenu => {
            let owner = lock_geo().hud_owner_hwnd;
            if owner != 0 {
                let _ = PostMessageW(
                    HWND(owner as *mut core::ffi::c_void),
                    WM_HUD_SHOW_MENU,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        HostMsg::ConfirmRects {
            confirm,
            cancel,
            stop,
        } => {
            let mut wr = RECT::default();
            let _ = GetWindowRect(hwnd, &mut wr);
            let scale_rect = |r: [i32; 4]| {
                [
                    (r[0] as f32 * base_scale).round() as i32,
                    (r[1] as f32 * base_scale).round() as i32,
                    (r[2] as f32 * base_scale).round() as i32,
                    (r[3] as f32 * base_scale).round() as i32,
                ]
            };
            set_webview_confirm_rects(
                scale_rect(confirm),
                scale_rect(cancel),
                scale_rect(stop),
                [wr.left, wr.top],
            );
        }
    }
}

fn is_dir_writable_probe(dir: &std::path::Path, pid: u32) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".wv2-write-probe-{}", pid));
    match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Choose a guaranteed-writable WebView2 user-data directory so switching user contexts or
/// inheriting a read-only `LOCALAPPDATA` never triggers WebView2's blocking native modal
/// `"We couldn't create the data directory"` error popup.
pub(crate) fn resolve_writable_webview_udf_dir(
    local_app_data: Option<std::path::PathBuf>,
    temp_dir: std::path::PathBuf,
    pid: u32,
) -> std::path::PathBuf {
    if let Some(base) = local_app_data {
        let candidate = base.join("KV-Dive").join("hud-webview-data");
        if is_dir_writable_probe(&candidate, pid) {
            return candidate;
        }
    }
    let fallback = temp_dir
        .join("KV-Dive")
        .join(format!("hud-webview-data-{}", pid));
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

impl WebViewHudHost {
    /// Create the transparent Acrylic WebView2 host window on the HUD STA thread and
    /// begin asynchronously loading `url`.
    pub unsafe fn create(
        hud_owner_hwnd: HWND,
        url: String,
        on_ready: impl Fn() + 'static,
    ) -> Option<Self> {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = w!("KvDiveHudWebViewClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wv_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let work = primary_work_area();
        let init_w = 240;
        let init_h = 48;
        let init_x = (work.right - init_w - 22).max(work.left);
        let init_y = work.top + 22;

        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            cls,
            w!("KV-Dive HUD WebView"),
            WS_POPUP,
            init_x,
            init_y,
            init_w,
            init_h,
            HWND::default(),
            None,
            hinst,
            None,
        )
        .ok()?;

        // Native Win11 rounded corners + frosted Acrylic backdrop + capture exclusion
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );
        // DWMSBT_TRANSIENTWINDOW = 3 (Win11 Acrylic frosted glass), default dark until UI sends theme
        let dark_val: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const _ as *const _,
            std::mem::size_of_val(&dark_val) as u32,
        );
        let acrylic: i32 = 3;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &acrylic as *const _ as *const _,
            std::mem::size_of_val(&acrylic) as u32,
        );
        let affinity = if initial_capture_excluded() {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        let _ = SetWindowDisplayAffinity(hwnd, affinity);

        {
            let mut g = lock_geo();
            *g = WebViewGeoState {
                hud_owner_hwnd: hud_owner_hwnd.0 as isize,
                x: init_x,
                y: init_y,
                w: init_w,
                h: init_h,
                user_dragged: false,
                dock_corner: DockCorner::TopRight,
                hidden: false,
                click_passthrough: false,
                prev_fg: 0,
            };
        }

        let controller: Rc<RefCell<Option<ICoreWebView2Controller>>> = Rc::new(RefCell::new(None));
        let ctrl_env = controller.clone();

        let opts = CoreWebView2EnvironmentOptions::default();
        // Software-composited Chromium: +0 MiB GPU VRAM, ~87 MB private RAM on Windows 11
        let extra_args = std::env::var("DIVE_HUD_GPU")
            .ok()
            .filter(|v| v == "1")
            .map(|_| {
                "--disable-extensions --disable-background-networking --disable-sync"
            })
            .unwrap_or(
                "--disable-gpu --disable-gpu-compositing --disable-extensions --disable-background-networking --disable-sync",
            );
        opts.set_additional_browser_arguments(extra_args.to_string());
        let env_opts: ICoreWebView2EnvironmentOptions = opts.into();

        let udf_base = resolve_writable_webview_udf_dir(
            std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from),
            std::env::temp_dir(),
            GetCurrentProcessId(),
        );
        let udf_w = HSTRING::from(udf_base.to_string_lossy().as_ref());

        let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |res, env| {
                if let (Ok(()), Some(env)) = (&res, env) {
                    let ctrl_inner = ctrl_env.clone();
                    let url_c = url.clone();
                    let ready_cb = Rc::new(on_ready);
                    let ready_c = ready_cb.clone();
                    let ctrl_handler =
                        CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                            move |cres, ctrl| {
                                if let (Ok(()), Some(ctrl)) = (&cres, ctrl) {
                                    let (w, h) = {
                                        let g = lock_geo();
                                        (g.w, g.h)
                                    };
                                    let _ = ctrl.SetBounds(RECT {
                                        left: 0,
                                        top: 0,
                                        right: w,
                                        bottom: h,
                                    });
                                    let _ = ctrl.SetIsVisible(BOOL(1));
                                    if let Ok(ctrl2) = ctrl.cast::<ICoreWebView2Controller2>() {
                                        let _ = ctrl2.SetDefaultBackgroundColor(
                                            COREWEBVIEW2_COLOR {
                                                A: 0,
                                                R: 0,
                                                G: 0,
                                                B: 0,
                                            },
                                        );
                                    }
                                    if let Ok(wv) = ctrl.CoreWebView2() {
                                        let mut browser_pid: u32 = 0;
                                        if wv.BrowserProcessId(&mut browser_pid).is_ok()
                                            && browser_pid != 0
                                        {
                                            WEBVIEW_BROWSER_PID
                                                .store(browser_pid, Ordering::SeqCst);
                                        }
                                        if let Ok(settings) = wv.Settings() {
                                            let _ = settings.SetAreDefaultContextMenusEnabled(false);
                                            let _ = settings.SetAreDevToolsEnabled(false);
                                            let _ = settings.SetIsStatusBarEnabled(false);
                                            let _ = settings.SetIsZoomControlEnabled(false);
                                        }
                                        let ctrl_msg = ctrl_inner.clone();
                                        let wv_msg = wv.clone();
                                        let msg_handler = WebMessageReceivedEventHandler::create(
                                            Box::new(move |_sender, args| {
                                                if let Some(args) = args {
                                                    let mut pw = PWSTR::null();
                                                    if args.TryGetWebMessageAsString(&mut pw).is_ok()
                                                        && !pw.is_null()
                                                    {
                                                        let msg_str = pw.to_string().ok();
                                                        CoTaskMemFree(Some(pw.0 as *const _));
                                                        if let Some(s) = msg_str {
                                                            handle_host_message(
                                                                hwnd,
                                                                &ctrl_msg,
                                                                Some(&wv_msg),
                                                                &s,
                                                            );
                                                        }
                                                    }
                                                }
                                                Ok(())
                                            }),
                                        );
                                        let mut tok = EventRegistrationToken::default();
                                        let _ = wv.add_WebMessageReceived(&msg_handler, &mut tok);
                                        let url_w = HSTRING::from(url_c.as_str());
                                        let _ = wv.Navigate(PCWSTR(url_w.as_ptr()));
                                    }
                                    ACTIVE_WV_CTRL.with(|cell| {
                                        *cell.borrow_mut() = Some(ctrl.clone());
                                    });
                                    *ctrl_inner.borrow_mut() = Some(ctrl);
                                    WEBVIEW_ACTIVE.store(true, Ordering::SeqCst);
                                    let (rect, cur_hidden) = {
                                        let g = lock_geo();
                                        ([g.x, g.y, g.x + g.w, g.y + g.h], g.hidden)
                                    };
                                    if !cur_hidden {
                                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                                        update_hud_screen_rect(rect);
                                    }
                                    ready_c();
                                }
                                Ok(())
                            },
                        ));
                    let _ = env.CreateCoreWebView2Controller(hwnd, &ctrl_handler);
                }
                Ok(())
            },
        ));

        if CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            PCWSTR(udf_w.as_ptr()),
            &env_opts,
            &env_handler,
        )
        .is_err()
        {
            let _ = DestroyWindow(hwnd);
            return None;
        }

        Some(Self { hwnd, controller })
    }

    pub unsafe fn set_visible(&self, visible: bool) {
        let (rect, passthrough) = {
            let mut g = lock_geo();
            let want_hidden = !visible;
            if g.hidden == want_hidden {
                return;
            }
            g.hidden = want_hidden;
            ([g.x, g.y, g.x + g.w, g.y + g.h], g.click_passthrough)
        };
        if visible {
            update_hud_screen_rect(rect);
            if !passthrough {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        } else {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            update_hud_screen_rect([0, 0, 0, 0]);
        }
    }

    /// Temporarily hide the WebView2 host window from Win32 hit-testing while KV-Dive
    /// dispatches an automated click or drag over the HUD rectangle, preserving logical
    /// `hidden` state and `HUD_SCREEN_RECT_ATOMIC` so nested guards remain accurate.
    pub unsafe fn set_click_passthrough(&self, active: bool) {
        if self.hwnd.0 as isize == 0 {
            return;
        }
        let should_apply = {
            let mut g = lock_geo();
            if g.click_passthrough == active {
                return;
            }
            g.click_passthrough = active;
            !g.hidden
        };
        if !should_apply {
            return;
        }
        if active {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        } else {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
    }

    pub unsafe fn set_capture_excluded(&self, excluded: bool) {
        if self.hwnd.0 as isize != 0 {
            let aff = if excluded {
                WDA_EXCLUDEFROMCAPTURE
            } else {
                WDA_NONE
            };
            let _ = SetWindowDisplayAffinity(self.hwnd, aff);
        }
    }

    pub unsafe fn destroy(&mut self) {
        WEBVIEW_ACTIVE.store(false, Ordering::SeqCst);
        WEBVIEW_FOCUSABLE.store(false, Ordering::SeqCst);
        WEBVIEW_BROWSER_PID.store(0, Ordering::SeqCst);
        ACTIVE_WV_CTRL.with(|cell| {
            *cell.borrow_mut() = None;
        });
        if let Some(ctrl) = self.controller.borrow_mut().take() {
            let _ = ctrl.Close();
        }
        if self.hwnd.0 as isize != 0 {
            let _ = KillTimer(self.hwnd, TIMER_GUARD_NOACTIVATE);
            let _ = DestroyWindow(self.hwnd);
            self.hwnd = HWND::default();
        }
        update_hud_screen_rect([0, 0, 0, 0]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_focusable_true_is_idempotent_when_already_focusable_and_foreground() {
        assert!(should_skip_redundant_focusable_true(true, true));
        assert!(!should_skip_redundant_focusable_true(false, true));
        assert!(!should_skip_redundant_focusable_true(true, false));
        assert!(!should_skip_redundant_focusable_true(false, false));
    }

    #[test]
    fn move_focus_skips_when_host_is_foreground_and_chromium_child_holds_focus() {
        // Host not yet foreground -> must call MoveFocus
        assert!(should_move_focus_to_webview(0x100, 0x200, 0x300));
        // Host is foreground, outer host HWND itself has focus -> must call MoveFocus
        assert!(should_move_focus_to_webview(0x200, 0x200, 0x200));
        // Host is foreground and Chromium child HWND already holds focus -> skip MoveFocus
        assert!(!should_move_focus_to_webview(0x200, 0x200, 0x300));
        assert!(!should_move_focus_to_webview(0x200, 0x200, 0));
    }

    #[test]
    fn set_focusable_false_only_restores_prev_fg_while_still_foreground() {
        // User dismissed via Esc/Enter while HUD is foreground: restore prev_fg
        assert!(should_restore_prev_foreground(0x100, 0x200, 0x200));
        // User clicked another window W2 (cur_fg != self_hwnd): never yank focus back
        assert!(!should_restore_prev_foreground(0x100, 0x200, 0x300));
        // prev_fg cleared on WA_INACTIVE or equals self_hwnd: never restore
        assert!(!should_restore_prev_foreground(0, 0x200, 0x200));
        assert!(!should_restore_prev_foreground(0x200, 0x200, 0x200));
    }

    #[test]
    fn noactivate_guard_arms_only_for_unwanted_activation_and_preserves_first_prev_fg() {
        // Guard arms only when activated (WA_ACTIVE=1 / WA_CLICKACTIVE=2) while non-focusable
        assert!(should_arm_noactivate_guard(1, false));
        assert!(should_arm_noactivate_guard(2, false));
        assert!(!should_arm_noactivate_guard(WA_INACTIVE, false));
        assert!(!should_arm_noactivate_guard(1, true));
        assert!(!should_arm_noactivate_guard(2, true));

        // First non-self deactivated HWND is recorded and preserved across subsequent activations
        assert_eq!(record_prev_fg_on_activate(0, 0x100, 0x200), 0x100);
        assert_eq!(record_prev_fg_on_activate(0x100, 0x300, 0x200), 0x100);
        assert_eq!(record_prev_fg_on_activate(0, 0x200, 0x200), 0);
        assert_eq!(record_prev_fg_on_activate(0, 0, 0x200), 0);
    }

    #[test]
    fn deactivate_keeps_focusable_for_owned_same_pid_and_webview_browser_pid_only() {
        let cur_pid = 4200;
        let browser_pid = 9800;
        let external_pid = 1337;

        // Same process (kv-dive.exe owned window / dialog) -> keep focusable
        assert!(should_keep_focusable_on_deactivate(
            false,
            cur_pid,
            cur_pid,
            browser_pid
        ));
        // msedgewebview2.exe browser process (<select> Chrome_WidgetWin_* popup) -> keep focusable
        assert!(should_keep_focusable_on_deactivate(
            false,
            browser_pid,
            cur_pid,
            browser_pid
        ));
        // Owned or child popup HWND -> keep focusable even if target_pid is 0 or external
        assert!(should_keep_focusable_on_deactivate(
            true,
            0,
            cur_pid,
            browser_pid
        ));
        assert!(should_keep_focusable_on_deactivate(
            true,
            external_pid,
            cur_pid,
            browser_pid
        ));
        // Unrelated external app (Paint, Chrome, Notepad) -> revoke focusable
        assert!(!should_keep_focusable_on_deactivate(
            false,
            external_pid,
            cur_pid,
            browser_pid
        ));
        // Null/zero target HWND or PID -> never match even if webview_browser_pid is 0
        assert!(!should_keep_focusable_on_deactivate(
            false,
            0,
            cur_pid,
            browser_pid
        ));
        assert!(!should_keep_focusable_on_deactivate(false, 0, cur_pid, 0));
        assert!(!should_keep_focusable_on_deactivate(false, 0, 0, 0));
    }

    #[test]
    fn dock_origin_places_window_cleanly_in_all_four_corners() {
        let work = [0, 0, 1920, 1040];
        assert_eq!(
            compute_dock_origin(work, 400, 120, 18, DockCorner::TopRight),
            (1502, 18)
        );
        assert_eq!(
            compute_dock_origin(work, 400, 120, 18, DockCorner::TopLeft),
            (18, 18)
        );
        assert_eq!(
            compute_dock_origin(work, 400, 120, 18, DockCorner::BottomRight),
            (1502, 902)
        );
        assert_eq!(
            compute_dock_origin(work, 400, 120, 18, DockCorner::BottomLeft),
            (18, 902)
        );
        // Negative-origin external monitor
        let left_work = [-1920, 0, 0, 1040];
        assert_eq!(
            compute_dock_origin(left_work, 400, 120, 20, DockCorner::BottomLeft),
            (-1900, 900)
        );
    }

    #[test]
    fn webview_udf_dir_falls_back_to_temp_when_primary_unwritable() {
        let root = std::env::temp_dir().join(format!(
            "kvdive_wv_udf_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);

        // Writable primary LOCALAPPDATA -> uses KV-Dive/hud-webview-data
        let good_primary = root.join("local");
        let temp_fallback = root.join("tmp");
        let resolved = resolve_writable_webview_udf_dir(
            Some(good_primary.clone()),
            temp_fallback.clone(),
            4242,
        );
        assert_eq!(resolved, good_primary.join("KV-Dive").join("hud-webview-data"));

        // Unwritable primary (blocked by an existing regular file at KV-Dive) -> falls back cleanly
        let bad_primary = root.join("blocked");
        let _ = std::fs::create_dir_all(&bad_primary);
        let _ = std::fs::write(bad_primary.join("KV-Dive"), b"not-a-dir");
        let resolved_fb = resolve_writable_webview_udf_dir(
            Some(bad_primary),
            temp_fallback.clone(),
            4242,
        );
        assert_eq!(
            resolved_fb,
            temp_fallback.join("KV-Dive").join("hud-webview-data-4242")
        );
        assert!(resolved_fb.is_dir());

        let _ = std::fs::remove_dir_all(&root);
    }
}
