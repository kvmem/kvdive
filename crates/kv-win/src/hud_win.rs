#![cfg(windows)]

use kv_core::types::{HaloTarget, HudEvent};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc::UnboundedSender;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse, EndPaint,
    FillRect, FrameRect, GetDC, GetDeviceCaps, InvalidateRect, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FW_BOLD,
    FW_NORMAL, LOGPIXELSX, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_NOREPEAT, MOD_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, GetMessageW, GetSystemMetrics, PostMessageW, PostQuitMessage, RegisterClassW,
    SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos, SetWindowsHookExW,
    ShowWindow, SystemParametersInfoW, TranslateMessage, UnhookWindowsHookEx, HHOOK, HWND_TOPMOST,
    KBDLLHOOKSTRUCT, LWA_ALPHA, MSG, MSLLHOOKSTRUCT, SM_CXSCREEN, SPI_GETWORKAREA, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WDA_EXCLUDEFROMCAPTURE,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const WM_HUD_UPDATE: u32 = WM_APP + 1;
const WM_HUD_QUIT: u32 = WM_APP + 2;
const WM_PHYSICAL_INPUT: u32 = WM_APP + 3;

const HK_STOP: i32 = 1;
const HK_MUTE: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudSignal {
    Stop,
    Mute,
    Takeover,
}

#[derive(Clone)]
struct HudVisualState {
    state: String,
    label: String,
    detail: String,
}

static GLOBAL_HUD_HWND: OnceLock<Mutex<isize>> = OnceLock::new();
static GLOBAL_HUD_STATE: OnceLock<Mutex<HudVisualState>> = OnceLock::new();
static GLOBAL_SIGNAL_TX: OnceLock<Mutex<Option<UnboundedSender<HudSignal>>>> = OnceLock::new();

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

fn state_dot_color(state: &str) -> COLORREF {
    match state {
        "listening" | "preview" => COLORREF(0x00FAA560), // RGB(96, 165, 250)
        "transcribing" => COLORREF(0x0015CCFA),          // RGB(250, 204, 21)
        "acting" => COLORREF(0x00FC84C0),                // RGB(192, 132, 252)
        "confirm" | "takeover" => COLORREF(0x003C92FB),  // RGB(251, 146, 60)
        "muted" => COLORREF(0x00B8A394),                 // RGB(148, 163, 184)
        "error" => COLORREF(0x007171F8),                 // RGB(248, 113, 113)
        _ => COLORREF(0x0080DE4A),                       // RGB(74, 222, 128)
    }
}

unsafe extern "system" fn hud_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HUD_UPDATE => {
            let _ = InvalidateRect(hwnd, None, true);
            LRESULT(0)
        }
        WM_HUD_QUIT => {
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
                        let _ = tx.send(HudSignal::Stop);
                    }
                    HK_MUTE => {
                        let _ = tx.send(HudSignal::Mute);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let scale = hud_dpi_scale(hwnd);
            let mut full = RECT::default();
            if GetClientRect(hwnd, &mut full).is_err() || full.right <= 0 || full.bottom <= 0 {
                full = RECT {
                    left: 0,
                    top: 0,
                    right: sp(480.0, scale),
                    bottom: sp(92.0, scale),
                };
            }
            let bg = CreateSolidBrush(COLORREF(0x00201A18)); // RGB(24, 26, 32)
            FillRect(hdc, &full, bg);
            let _ = DeleteObject(bg);

            let border = CreateSolidBrush(COLORREF(0x00665248)); // RGB(72, 82, 102)
            FrameRect(hdc, &full, border);
            let _ = DeleteObject(border);

            let st = GLOBAL_HUD_STATE
                .get()
                .and_then(|m| m.lock().ok())
                .map(|g| g.clone())
                .unwrap_or(HudVisualState {
                    state: "ready".into(),
                    label: "KV-Dive".into(),
                    detail: String::new(),
                });

            let dot_brush = CreateSolidBrush(state_dot_color(&st.state));
            let old_b = SelectObject(hdc, dot_brush);
            let _ = Ellipse(
                hdc,
                sp(18.0, scale),
                sp(18.0, scale),
                sp(36.0, scale),
                sp(36.0, scale),
            );
            SelectObject(hdc, old_b);
            let _ = DeleteObject(dot_brush);

            SetBkMode(hdc, TRANSPARENT);
            let title_font = CreateFontW(
                -sp(24.0, scale),
                0,
                0,
                0,
                FW_BOLD.0 as i32,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                w!("Microsoft YaHei UI"),
            );
            let detail_font = CreateFontW(
                -sp(19.0, scale),
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                w!("Microsoft YaHei UI"),
            );

            let old_f = SelectObject(hdc, title_font);
            let text_left = sp(48.0, scale);
            let text_right = (full.right - sp(16.0, scale)).max(text_left + 1);
            let flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS;

            let mut title_w: Vec<u16> = st.label.encode_utf16().collect();
            if !title_w.is_empty() {
                SetTextColor(hdc, COLORREF(0x00FFFFFF));
                let mut r_title = RECT {
                    left: text_left,
                    top: sp(8.0, scale),
                    right: text_right,
                    bottom: sp(46.0, scale),
                };
                DrawTextW(hdc, &mut title_w, &mut r_title, flags);
            }

            let mut detail_w: Vec<u16> = st.detail.encode_utf16().collect();
            if !detail_w.is_empty() {
                SelectObject(hdc, detail_font);
                SetTextColor(hdc, COLORREF(0x00EAE0DA));
                let mut r_detail = RECT {
                    left: text_left,
                    top: sp(48.0, scale),
                    right: text_right,
                    bottom: full.bottom - sp(8.0, scale),
                };
                DrawTextW(hdc, &mut detail_w, &mut r_detail, flags);
            }

            SelectObject(hdc, old_f);
            let _ = DeleteObject(title_font);
            let _ = DeleteObject(detail_font);
            let _ = EndPaint(hwnd, &ps);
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

        *GLOBAL_HUD_STATE
            .get_or_init(|| {
                Mutex::new(HudVisualState {
                    state: "ready".into(),
                    label: "KV-Dive".into(),
                    detail: "准备就绪".into(),
                })
            })
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = HudVisualState {
            state: "ready".into(),
            label: "KV-Dive".into(),
            detail: "准备就绪".into(),
        };
        *GLOBAL_SIGNAL_TX
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(tx);

        std::thread::Builder::new()
            .name("kv-hud".into())
            .spawn(move || unsafe {
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let cls = w!("KvDiveHudClass");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(hud_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: cls,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let mut work = RECT::default();
                let work_ok = SystemParametersInfoW(
                    SPI_GETWORKAREA,
                    0,
                    Some(&mut work as *mut RECT as *mut core::ffi::c_void),
                    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                )
                .is_ok();
                let scale = hud_dpi_scale(HWND::default());
                let w = sp(480.0, scale);
                let h = sp(92.0, scale);
                let margin = sp(18.0, scale);
                let left = if work_ok {
                    work.right - w - margin
                } else {
                    GetSystemMetrics(SM_CXSCREEN) - w - margin
                };
                let top = if work_ok { work.top + margin } else { margin };

                let ex = WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST;
                let title = HSTRING::from("KV-Dive HUD");
                let Ok(hwnd) = CreateWindowExW(
                    ex,
                    cls,
                    &title,
                    WS_POPUP,
                    left,
                    top,
                    w,
                    h,
                    HWND::default(),
                    None,
                    hinst,
                    None,
                ) else {
                    return;
                };
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 238, LWA_ALPHA);
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

                *slot_bg.lock().unwrap_or_else(|e| e.into_inner()) = hwnd.0 as isize;
                *GLOBAL_HUD_HWND
                    .get_or_init(|| Mutex::new(0))
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = hwnd.0 as isize;

                if !headless {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        left,
                        top,
                        w,
                        h,
                        SWP_SHOWWINDOW | SWP_NOACTIVATE,
                    );
                }

                // Register Alt+Shift+S (stop) and Alt+Shift+M (mute)
                let mods = HOT_KEY_MODIFIERS(MOD_ALT.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0);
                let _ = RegisterHotKey(hwnd, HK_STOP, mods, b'S' as u32);
                let _ = RegisterHotKey(hwnd, HK_MUTE, mods, b'M' as u32);

                let hk_kb = if takeover {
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

    pub fn update(&self, ev: &HudEvent) {
        if let Some(m) = GLOBAL_HUD_STATE.get() {
            if let Ok(mut g) = m.lock() {
                g.state = ev.state.clone();
                g.label = ev.label.clone();
                g.detail = ev.detail.clone();
            }
        }
        let h = *self.hwnd.lock().unwrap_or_else(|e| e.into_inner());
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
    }

    pub fn emit_halo(&self, _halo: &HaloTarget) {
        // Lightweight non-blocking hook point for future custom GDI halo flash
    }

    pub fn close(&self) {
        let h = *self.hwnd.lock().unwrap_or_else(|e| e.into_inner());
        if h != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(h as *mut core::ffi::c_void),
                    WM_HUD_QUIT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}
