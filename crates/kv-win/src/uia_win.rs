#![cfg(windows)]

use crate::input_win::click_point_raw;
use crate::uia_tree::{
    compute_uia_write_capabilities, is_inspectable_kind, walk_uia_tree, UiaTreeSource,
};
use crate::windows_win::{id_to_hwnd, window_class_name, window_rect_dpi, window_title};
use anyhow::{anyhow, Result};
use kv_core::types::{HaloStyle, HaloTarget, UiaElement, UiaTreeSnapshot, WindowInfo};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{BSTR, VARIANT};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{VT_ARRAY, VT_BOOL, VT_BSTR, VT_I4};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded, IUIAutomation,
    IUIAutomationCacheRequest, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationRangeValuePattern, IUIAutomationSelectionItemPattern,
    IUIAutomationTextEditPattern, IUIAutomationTextPattern, IUIAutomationTogglePattern,
    IUIAutomationTreeWalker, IUIAutomationValuePattern, ToggleState_Indeterminate,
    ToggleState_Off, ToggleState_On, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId,
    UIA_CustomControlTypeId, UIA_DataItemControlTypeId, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_ExpandCollapseExpandCollapseStatePropertyId,
    UIA_ExpandCollapsePatternId, UIA_GroupControlTypeId, UIA_HasKeyboardFocusPropertyId,
    UIA_HeaderItemControlTypeId, UIA_HelpTextPropertyId, UIA_HyperlinkControlTypeId,
    UIA_ImageControlTypeId, UIA_InvokePatternId, UIA_IsEnabledPropertyId,
    UIA_IsExpandCollapsePatternAvailablePropertyId, UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId, UIA_IsRangeValuePatternAvailablePropertyId,
    UIA_IsReadOnlyAttributeId, UIA_IsSelectionItemPatternAvailablePropertyId,
    UIA_IsTextEditPatternAvailablePropertyId, UIA_IsTogglePatternAvailablePropertyId,
    UIA_IsValuePatternAvailablePropertyId, UIA_ListItemControlTypeId, UIA_MenuBarControlTypeId,
    UIA_MenuItemControlTypeId, UIA_NamePropertyId, UIA_PaneControlTypeId, UIA_ProcessIdPropertyId,
    UIA_RadioButtonControlTypeId, UIA_RangeValueIsReadOnlyPropertyId, UIA_RangeValuePatternId,
    UIA_RuntimeIdPropertyId, UIA_SelectionItemIsSelectedPropertyId, UIA_SelectionItemPatternId,
    UIA_SliderControlTypeId, UIA_SpinnerControlTypeId, UIA_SplitButtonControlTypeId,
    UIA_TabItemControlTypeId, UIA_TextControlTypeId, UIA_TextEditPatternId, UIA_TextPatternId,
    UIA_TitleBarControlTypeId, UIA_TogglePatternId, UIA_ToggleToggleStatePropertyId,
    UIA_ToolBarControlTypeId, UIA_TreeItemControlTypeId, UIA_ValueIsReadOnlyPropertyId,
    UIA_ValuePatternId, UIA_ValueValuePropertyId, UIA_WindowControlTypeId, UIA_CONTROLTYPE_ID,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

enum UiaCmd {
    ReadTree {
        hwnd: isize,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
        reply: tokio::sync::oneshot::Sender<Result<UiaTreeSnapshot>>,
    },
    FocusedControl {
        reply: tokio::sync::oneshot::Sender<Option<(u32, String)>>,
    },
    ElementAtPoint {
        x: i32,
        y: i32,
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
    Invoke {
        hwnd: isize,
        key: String,
        select_only: bool,
        reply: tokio::sync::oneshot::Sender<Result<(bool, Option<HaloTarget>)>>,
    },
    SetValue {
        hwnd: isize,
        key: String,
        text: String,
        reply: tokio::sync::oneshot::Sender<Result<(bool, Option<HaloTarget>)>>,
    },
    Click {
        hwnd: isize,
        key: String,
        reply: tokio::sync::oneshot::Sender<Result<(bool, Option<HaloTarget>)>>,
    },
}

struct BusyGuard {
    flag: Arc<AtomicBool>,
    since: Arc<Mutex<Option<Instant>>>,
}
impl BusyGuard {
    fn acquire(flag: &Arc<AtomicBool>, since: &Arc<Mutex<Option<Instant>>>) -> Self {
        *since.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        flag.store(true, Ordering::Release);
        Self {
            flag: flag.clone(),
            since: since.clone(),
        }
    }
}
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
        *self.since.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

struct UiaLane {
    tx: Sender<UiaCmd>,
    busy: Arc<AtomicBool>,
    busy_since: Arc<Mutex<Option<Instant>>>,
}

const MAX_UIA_LANE_RESPAWNS: usize = 12;

impl UiaLane {
    fn spawn(thread_name: &'static str) -> Self {
        let (tx, rx) = mpsc::channel::<UiaCmd>();
        let busy = Arc::new(AtomicBool::new(false));
        let busy_since = Arc::new(Mutex::new(None));
        let busy_bg = busy.clone();
        let since_bg = busy_since.clone();
        std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                let com_init = unsafe {
                    let _ =
                        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                    CoInitializeEx(None, COINIT_MULTITHREADED).is_ok()
                };
                let uia: Option<IUIAutomation> =
                    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok() };
                let tree_cache_req = uia.as_ref().and_then(build_tree_cache_request);
                let point_cache_req = uia.as_ref().and_then(build_point_cache_request);
                let rid_cache_req = uia.as_ref().and_then(build_rid_cache_request);
                let mut cache_hwnd: isize = 0;
                let mut cache: HashMap<String, IUIAutomationElement> = HashMap::new();

                while let Ok(cmd) = rx.recv() {
                    let Some(ref auto) = uia else {
                        let _busy_guard = BusyGuard::acquire(&busy_bg, &since_bg);
                        match cmd {
                            UiaCmd::ReadTree { reply, .. } => {
                                let _ = reply.send(Err(anyhow!("IUIAutomation unavailable")));
                            }
                            UiaCmd::FocusedControl { reply } => {
                                let _ = reply.send(None);
                            }
                            UiaCmd::ElementAtPoint { reply, .. } => {
                                let _ = reply.send(None);
                            }
                            UiaCmd::Invoke { reply, .. }
                            | UiaCmd::SetValue { reply, .. }
                            | UiaCmd::Click { reply, .. } => {
                                let _ = reply.send(Ok((false, None)));
                            }
                        }
                        continue;
                    };

                    let _busy_guard = BusyGuard::acquire(&busy_bg, &since_bg);
                    match cmd {
                        UiaCmd::FocusedControl { reply } => {
                            if reply.is_closed() {
                                continue;
                            }
                            let res = focused_control_sync(auto, point_cache_req.as_ref());
                            let _ = reply.send(res);
                        }
                        UiaCmd::ElementAtPoint { x, y, reply } => {
                            if reply.is_closed() {
                                continue;
                            }
                            let res =
                                element_at_point_sync(auto, point_cache_req.as_ref(), x, y);
                            let _ = reply.send(res);
                        }
                        UiaCmd::ReadTree {
                            hwnd,
                            max_elements,
                            max_depth,
                            include_text,
                            reply,
                        } => {
                            if reply.is_closed() {
                                continue;
                            }
                            let canceled = || reply.is_closed();
                            let res = read_tree_sync(
                                auto,
                                tree_cache_req.as_ref(),
                                HWND(hwnd as *mut core::ffi::c_void),
                                max_elements,
                                max_depth,
                                include_text,
                                &mut cache_hwnd,
                                &mut cache,
                                &canceled,
                            );
                            let _ = reply.send(res);
                        }
                        UiaCmd::Invoke {
                            hwnd,
                            key,
                            select_only,
                            reply,
                        } => {
                            if reply.is_closed() {
                                continue;
                            }
                            let res = invoke_sync(
                                auto,
                                rid_cache_req.as_ref(),
                                HWND(hwnd as *mut core::ffi::c_void),
                                &key,
                                select_only,
                                cache_hwnd,
                                &mut cache,
                            );
                            let _ = reply.send(res);
                        }
                        UiaCmd::SetValue {
                            hwnd,
                            key,
                            text,
                            reply,
                        } => {
                            if reply.is_closed() {
                                continue;
                            }
                            let res = set_value_sync(
                                auto,
                                rid_cache_req.as_ref(),
                                HWND(hwnd as *mut core::ffi::c_void),
                                &key,
                                &text,
                                cache_hwnd,
                                &mut cache,
                            );
                            let _ = reply.send(res);
                        }
                        UiaCmd::Click { hwnd, key, reply } => {
                            if reply.is_closed() {
                                continue;
                            }
                            let res = click_sync(
                                auto,
                                rid_cache_req.as_ref(),
                                HWND(hwnd as *mut core::ffi::c_void),
                                &key,
                                cache_hwnd,
                                &mut cache,
                            );
                            let _ = reply.send(res);
                        }
                    }
                }
                cache.clear();
                drop(rid_cache_req);
                drop(point_cache_req);
                drop(tree_cache_req);
                drop(uia);
                if com_init {
                    unsafe {
                        CoUninitialize();
                    }
                }
            })
            .expect("spawn uia worker");
        Self {
            tx,
            busy,
            busy_since,
        }
    }

    fn handle(&self) -> (Sender<UiaCmd>, Arc<AtomicBool>) {
        (self.tx.clone(), self.busy.clone())
    }

    fn busy_elapsed_ms(&self) -> u64 {
        if !self.busy.load(Ordering::Acquire) {
            return 0;
        }
        self.busy_since
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0)
    }
}

async fn wait_flag_clear(busy: &AtomicBool, max_wait_ms: u64) -> bool {
    if !busy.load(Ordering::Acquire) {
        return true;
    }
    let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
    while busy.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    true
}

#[derive(Debug, Clone)]
struct SlowHwndEntry {
    consecutive_timeouts: u8,
    cooldown_until: Option<Instant>,
    last_seen: Instant,
}

/// Per-HWND adaptive cooldown tracker for UIA probes and shallow background tree crawls.
///
/// Busy 60 FPS Canvas / WebGL / game renderers can starve cross-process Windows UIA COM queries
/// for 3–13s per call. Backing off probes per HWND (after 2 consecutive timeouts) eliminates
/// multi-second stalls and wedged-thread respawn storms on that window while keeping UIA 100%
/// immediate on every other HWND (including modal `#32770` dialogs or Office windows).
struct ProbeBackoffTracker {
    base_cooldown: Duration,
    max_cooldown: Duration,
    threshold: u8,
    entries: HashMap<isize, SlowHwndEntry>,
}

impl ProbeBackoffTracker {
    fn new(base_cooldown: Duration, max_cooldown: Duration, threshold: u8) -> Self {
        Self {
            base_cooldown,
            max_cooldown,
            threshold: threshold.max(1),
            entries: HashMap::new(),
        }
    }

    fn is_cooled_down(&self, hwnd: isize, now: Instant) -> bool {
        if hwnd == 0 {
            return false;
        }
        self.entries
            .get(&hwnd)
            .and_then(|e| e.cooldown_until)
            .is_some_and(|until| now < until)
    }

    fn record_success(&mut self, hwnd: isize) {
        if hwnd != 0 {
            self.entries.remove(&hwnd);
        }
    }

    fn record_timeout(&mut self, hwnd: isize, now: Instant) -> Option<Duration> {
        if hwnd == 0 {
            return None;
        }
        if self.entries.len() >= 32 {
            self.entries
                .retain(|_, v| now.saturating_duration_since(v.last_seen) < Duration::from_secs(120));
        }
        let entry = self.entries.entry(hwnd).or_insert(SlowHwndEntry {
            consecutive_timeouts: 0,
            cooldown_until: None,
            last_seen: now,
        });
        entry.last_seen = now;
        entry.consecutive_timeouts = entry.consecutive_timeouts.saturating_add(1);
        if entry.consecutive_timeouts >= self.threshold {
            let exp = (entry.consecutive_timeouts - self.threshold).min(3) as u32;
            let mult = 1u32 << exp;
            let cd = self
                .base_cooldown
                .saturating_mul(mult)
                .min(self.max_cooldown);
            entry.cooldown_until = Some(now + cd);
            return Some(cd);
        }
        None
    }
}

fn current_foreground_hwnd_raw() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

/// Three-lane self-healing COM UIA worker:
/// - `fg`: explicit foreground tool calls (`inspect_window` >360 / `act_control`), auto-respawned
///   if a synchronous COM `Invoke()` or tree walk ever wedges on a modal dialog;
/// - `bg`: shallow background `attach_ui_diff` crawls;
/// - `probe`: lightweight single-element `focused_control` & `element_at_point` hit-tests,
///   isolated so background tree crawls never starve post-click verification.
pub struct UiaWorker {
    fg: Mutex<UiaLane>,
    bg: UiaLane,
    probe: Mutex<UiaLane>,
    fg_respawns: AtomicUsize,
    probe_respawns: AtomicUsize,
    probe_backoff: Mutex<ProbeBackoffTracker>,
    bg_backoff: Mutex<ProbeBackoffTracker>,
}

impl UiaWorker {
    pub fn spawn() -> Self {
        Self {
            fg: Mutex::new(UiaLane::spawn("kv-uia-fg")),
            bg: UiaLane::spawn("kv-uia-bg"),
            probe: Mutex::new(UiaLane::spawn("kv-uia-probe")),
            fg_respawns: AtomicUsize::new(0),
            probe_respawns: AtomicUsize::new(0),
            probe_backoff: Mutex::new(ProbeBackoffTracker::new(
                Duration::from_secs(12),
                Duration::from_secs(30),
                2,
            )),
            bg_backoff: Mutex::new(ProbeBackoffTracker::new(
                Duration::from_secs(15),
                Duration::from_secs(30),
                2,
            )),
        }
    }

    fn fg_handle(&self) -> (Sender<UiaCmd>, Arc<AtomicBool>) {
        self.fg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handle()
    }

    fn probe_handle(&self) -> (Sender<UiaCmd>, Arc<AtomicBool>) {
        self.probe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handle()
    }

    fn respawn_lane_if_wedged(
        slot: &Mutex<UiaLane>,
        counter: &AtomicUsize,
        min_stuck_ms: u64,
        thread_name: &'static str,
        reason: &str,
    ) -> bool {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.busy.load(Ordering::Acquire) || guard.busy_elapsed_ms() < min_stuck_ms {
            return false;
        }
        let prev = counter.load(Ordering::Relaxed);
        if prev >= MAX_UIA_LANE_RESPAWNS {
            return false;
        }
        if counter
            .compare_exchange(prev, prev + 1, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            tracing::warn!(
                "respawning wedged UIA lane '{}' ({}/{}) after {} (stuck={}ms)",
                thread_name,
                prev + 1,
                MAX_UIA_LANE_RESPAWNS,
                reason,
                guard.busy_elapsed_ms()
            );
            *guard = UiaLane::spawn(thread_name);
            return true;
        }
        false
    }

    async fn acquire_fg_tx(&self, wait_ms: u64) -> Result<Sender<UiaCmd>> {
        let (tx, busy) = self.fg_handle();
        if wait_flag_clear(&busy, wait_ms).await {
            return Ok(tx);
        }
        if Self::respawn_lane_if_wedged(
            &self.fg,
            &self.fg_respawns,
            1200,
            "kv-uia-fg",
            "busy timeout",
        ) {
            return Ok(self.fg_handle().0);
        }
        Err(anyhow!("UIA worker busy"))
    }

    fn is_probe_cooled_down(&self, hwnd: isize) -> bool {
        self.probe_backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_cooled_down(hwnd, Instant::now())
    }

    fn note_probe_success(&self, hwnd: isize) {
        self.probe_backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_success(hwnd);
    }

    fn note_probe_timeout(&self, hwnd: isize, kind: &str) {
        let cd = self
            .probe_backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_timeout(hwnd, Instant::now());
        if let Some(dur) = cd {
            tracing::debug!(
                "UIA probe '{}' backing off busy HWND=0x{:x} for {}s",
                kind,
                hwnd as usize,
                dur.as_secs()
            );
        }
    }

    pub async fn focused_control(&self) -> Option<(u32, String)> {
        let fg_hwnd = current_foreground_hwnd_raw();
        if self.is_probe_cooled_down(fg_hwnd) {
            return None;
        }
        let (mut tx, busy) = self.probe_handle();
        if busy.load(Ordering::Acquire) && !wait_flag_clear(&busy, 120).await {
            self.note_probe_timeout(fg_hwnd, "focused_control/busy");
            if self.is_probe_cooled_down(fg_hwnd) {
                return None;
            }
            // Only respawn the read-only probe lane if it has been genuinely stuck >=3s,
            // never on routine 100-250ms cross-process Windows UIA IPC latency.
            if Self::respawn_lane_if_wedged(
                &self.probe,
                &self.probe_respawns,
                3000,
                "kv-uia-probe",
                "focused_control wedged",
            ) {
                tx = self.probe_handle().0;
            } else {
                return None;
            }
        }
        let (reply, rx) = tokio::sync::oneshot::channel();
        if tx.send(UiaCmd::FocusedControl { reply }).is_err() {
            return None;
        }
        match tokio::time::timeout(Duration::from_millis(220), rx).await {
            Ok(Ok(res)) => {
                self.note_probe_success(fg_hwnd);
                res
            }
            Ok(Err(_)) => None,
            Err(_) => {
                self.note_probe_timeout(fg_hwnd, "focused_control/timeout");
                None
            }
        }
    }

    pub async fn element_at_point(&self, x: i32, y: i32) -> Option<String> {
        let fg_hwnd = current_foreground_hwnd_raw();
        if self.is_probe_cooled_down(fg_hwnd) {
            return None;
        }
        let (mut tx, busy) = self.probe_handle();
        if busy.load(Ordering::Acquire) && !wait_flag_clear(&busy, 150).await {
            self.note_probe_timeout(fg_hwnd, "element_at_point/busy");
            if self.is_probe_cooled_down(fg_hwnd) {
                return None;
            }
            if Self::respawn_lane_if_wedged(
                &self.probe,
                &self.probe_respawns,
                3000,
                "kv-uia-probe",
                "element_at_point wedged",
            ) {
                tx = self.probe_handle().0;
            } else {
                return None;
            }
        }
        let (reply, rx) = tokio::sync::oneshot::channel();
        if tx.send(UiaCmd::ElementAtPoint { x, y, reply }).is_err() {
            return None;
        }
        match tokio::time::timeout(Duration::from_millis(320), rx).await {
            Ok(Ok(res)) => {
                self.note_probe_success(fg_hwnd);
                res
            }
            Ok(Err(_)) => None,
            Err(_) => {
                self.note_probe_timeout(fg_hwnd, "element_at_point/timeout");
                None
            }
        }
    }

    pub async fn read_tree(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot> {
        let hwnd = id_to_hwnd(&target.id).ok_or_else(|| anyhow!("Invalid window id"))?;
        let hwnd_raw = hwnd.0 as isize;
        let is_bg = max_elements <= 360;
        let (tx, timeout_ms) = if is_bg {
            if self
                .bg_backoff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_cooled_down(hwnd_raw, Instant::now())
            {
                return Err(anyhow!("UIA background crawl backed off on busy window"));
            }
            if !wait_flag_clear(&self.bg.busy, 250).await {
                let _ = self
                    .bg_backoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record_timeout(hwnd_raw, Instant::now());
                return Err(anyhow!("UIA worker busy"));
            }
            (self.bg.tx.clone(), 1100)
        } else {
            (self.acquire_fg_tx(1100).await?, 2200)
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(UiaCmd::ReadTree {
            hwnd: hwnd_raw,
            max_elements,
            max_depth,
            include_text,
            reply,
        })
        .map_err(|_| anyhow!("UIA worker stopped"))?;
        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(res)) => {
                if is_bg && res.is_ok() {
                    self.bg_backoff
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_success(hwnd_raw);
                }
                res
            }
            Ok(Err(_)) => Err(anyhow!("UIA read canceled")),
            Err(_) => {
                if is_bg {
                    let cd = self
                        .bg_backoff
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_timeout(hwnd_raw, Instant::now());
                    if let Some(dur) = cd {
                        tracing::debug!(
                            "UIA bg read_tree backing off busy HWND=0x{:x} for {}s",
                            hwnd_raw as usize,
                            dur.as_secs()
                        );
                    }
                } else {
                    Self::respawn_lane_if_wedged(
                        &self.fg,
                        &self.fg_respawns,
                        1200,
                        "kv-uia-fg",
                        "read_tree timeout",
                    );
                }
                Err(anyhow!("UIA read timed out"))
            }
        }
    }

    pub async fn invoke(
        &self,
        target: &WindowInfo,
        key: &str,
        select_only: bool,
    ) -> Result<(bool, Option<HaloTarget>)> {
        let Some(hwnd_raw) = id_to_hwnd(&target.id).map(|h| h.0 as isize) else {
            return Ok((false, None));
        };
        let tx = self.acquire_fg_tx(1200).await?;
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(UiaCmd::Invoke {
            hwnd: hwnd_raw,
            key: key.to_string(),
            select_only,
            reply,
        })
        .map_err(|_| anyhow!("UIA worker stopped"))?;
        match tokio::time::timeout(Duration::from_millis(1800), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("UIA invoke canceled")),
            Err(_) => {
                Self::respawn_lane_if_wedged(
                    &self.fg,
                    &self.fg_respawns,
                    1200,
                    "kv-uia-fg",
                    "invoke timeout",
                );
                Err(anyhow!("UIA invoke timed out"))
            }
        }
    }

    pub async fn set_value(
        &self,
        target: &WindowInfo,
        key: &str,
        text: &str,
    ) -> Result<(bool, Option<HaloTarget>)> {
        let Some(hwnd_raw) = id_to_hwnd(&target.id).map(|h| h.0 as isize) else {
            return Ok((false, None));
        };
        let tx = self.acquire_fg_tx(1200).await?;
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(UiaCmd::SetValue {
            hwnd: hwnd_raw,
            key: key.to_string(),
            text: text.to_string(),
            reply,
        })
        .map_err(|_| anyhow!("UIA worker stopped"))?;
        match tokio::time::timeout(Duration::from_millis(1800), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("UIA set_value canceled")),
            Err(_) => {
                Self::respawn_lane_if_wedged(
                    &self.fg,
                    &self.fg_respawns,
                    1200,
                    "kv-uia-fg",
                    "set_value timeout",
                );
                Err(anyhow!("UIA set_value timed out"))
            }
        }
    }

    pub async fn click(
        &self,
        target: &WindowInfo,
        key: &str,
    ) -> Result<(bool, Option<HaloTarget>)> {
        let Some(hwnd_raw) = id_to_hwnd(&target.id).map(|h| h.0 as isize) else {
            return Ok((false, None));
        };
        let tx = self.acquire_fg_tx(1200).await?;
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(UiaCmd::Click {
            hwnd: hwnd_raw,
            key: key.to_string(),
            reply,
        })
        .map_err(|_| anyhow!("UIA worker stopped"))?;
        match tokio::time::timeout(Duration::from_millis(1800), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("UIA click canceled")),
            Err(_) => {
                Self::respawn_lane_if_wedged(
                    &self.fg,
                    &self.fg_respawns,
                    1200,
                    "kv-uia-fg",
                    "click timeout",
                );
                Err(anyhow!("UIA click timed out"))
            }
        }
    }
}

#[allow(non_upper_case_globals)]
fn control_type_name(ct: UIA_CONTROLTYPE_ID) -> (&'static str, &'static str) {
    match ct {
        UIA_ButtonControlTypeId => ("Button", "ControlType.Button"),
        UIA_EditControlTypeId => ("Edit", "ControlType.Edit"),
        UIA_HyperlinkControlTypeId => ("Hyperlink", "ControlType.Hyperlink"),
        UIA_MenuItemControlTypeId => ("MenuItem", "ControlType.MenuItem"),
        UIA_TabItemControlTypeId => ("TabItem", "ControlType.TabItem"),
        UIA_TextControlTypeId => ("Text", "ControlType.Text"),
        UIA_DocumentControlTypeId => ("Document", "ControlType.Document"),
        UIA_ListItemControlTypeId => ("ListItem", "ControlType.ListItem"),
        UIA_TreeItemControlTypeId => ("TreeItem", "ControlType.TreeItem"),
        UIA_DataItemControlTypeId => ("DataItem", "ControlType.DataItem"),
        UIA_HeaderItemControlTypeId => ("HeaderItem", "ControlType.HeaderItem"),
        UIA_CheckBoxControlTypeId => ("CheckBox", "ControlType.CheckBox"),
        UIA_ComboBoxControlTypeId => ("ComboBox", "ControlType.ComboBox"),
        UIA_RadioButtonControlTypeId => ("RadioButton", "ControlType.RadioButton"),
        _ => ("Other", "ControlType.Custom"),
    }
}

fn runtime_id_string(el: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let psa = el.GetRuntimeId().ok()?;
        if psa.is_null() {
            return None;
        }
        let lb = SafeArrayGetLBound(psa, 1).ok();
        let ub = SafeArrayGetUBound(psa, 1).ok();
        let mut out = None;
        if let (Some(l), Some(u)) = (lb, ub) {
            if u >= l {
                let len = (u - l + 1) as usize;
                let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
                if SafeArrayAccessData(psa, &mut ptr).is_ok() && !ptr.is_null() {
                    let slice = std::slice::from_raw_parts(ptr as *const i32, len);
                    let parts: Vec<String> = slice.iter().map(|n| n.to_string()).collect();
                    out = Some(parts.join("/"));
                    let _ = SafeArrayUnaccessData(psa);
                }
            }
        }
        let _ = SafeArrayDestroy(psa);
        out
    }
}

fn format_focused_control(prog: &str, name: Option<&str>, is_password: bool) -> String {
    if is_password {
        return prog.to_string();
    }
    if let Some(raw) = name {
        let clean = sanitize_control_text(raw, 48);
        if !clean.is_empty() {
            return format!("{prog} \"{clean}\"");
        }
    }
    prog.to_string()
}

fn focused_control_sync(
    auto: &IUIAutomation,
    point_cache_req: Option<&IUIAutomationCacheRequest>,
) -> Option<(u32, String)> {
    unsafe {
        if let Some(req) = point_cache_req {
            if let Ok(el) = auto.GetFocusedElementBuildCache(req) {
                let pid = el.CachedProcessId().ok()? as u32;
                let ct = el.CachedControlType().ok()?;
                let (_, prog) = control_type_name(ct);
                let is_pw = el
                    .CachedIsPassword()
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                let name = if is_pw {
                    None
                } else {
                    el.CachedName().ok().map(|b| b.to_string())
                };
                return Some((pid, format_focused_control(prog, name.as_deref(), is_pw)));
            }
        }
        let el = auto.GetFocusedElement().ok()?;
        let pid = el.CurrentProcessId().ok()? as u32;
        let ct = el.CurrentControlType().ok()?;
        let (_, prog) = control_type_name(ct);
        let is_pw = el
            .CurrentIsPassword()
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let name = if is_pw {
            None
        } else {
            el.CurrentName().ok().map(|b| b.to_string())
        };
        Some((pid, format_focused_control(prog, name.as_deref(), is_pw)))
    }
}

unsafe fn variant_strict_bool(v: &VARIANT) -> Option<bool> {
    if v.as_raw().Anonymous.Anonymous.vt == VT_BOOL.0 {
        bool::try_from(v).ok()
    } else {
        None
    }
}

unsafe fn variant_strict_i32(v: &VARIANT) -> Option<i32> {
    if v.as_raw().Anonymous.Anonymous.vt == VT_I4.0 {
        i32::try_from(v).ok()
    } else {
        None
    }
}

unsafe fn variant_strict_string(v: &VARIANT) -> Option<String> {
    if v.as_raw().Anonymous.Anonymous.vt == VT_BSTR.0 {
        BSTR::try_from(v).ok().map(|b| b.to_string())
    } else {
        None
    }
}

unsafe fn variant_runtime_id(v: &VARIANT) -> Option<String> {
    if v.as_raw().Anonymous.Anonymous.vt != (VT_ARRAY.0 | VT_I4.0) {
        return None;
    }
    let psa = v.as_raw().Anonymous.Anonymous.Anonymous.parray as *const SAFEARRAY;
    if psa.is_null() {
        return None;
    }
    let lb = SafeArrayGetLBound(psa, 1).ok()?;
    let ub = SafeArrayGetUBound(psa, 1).ok()?;
    if ub < lb {
        return None;
    }
    let len = (ub - lb + 1) as usize;
    let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    if SafeArrayAccessData(psa, &mut ptr).is_err() || ptr.is_null() {
        return None;
    }
    let slice = std::slice::from_raw_parts(ptr as *const i32, len);
    let out = slice
        .iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join("/");
    let _ = SafeArrayUnaccessData(psa);
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Build a reusable `IUIAutomationCacheRequest` that marshals all element metadata and pattern
/// properties in ONE cross-process COM call per traversed node (replacing 12-17 separate IPCs per
/// element on everyday Chromium/Edge/Office/Explorer trees).
fn build_tree_cache_request(auto: &IUIAutomation) -> Option<IUIAutomationCacheRequest> {
    unsafe {
        let req = auto.CreateCacheRequest().ok()?;
        for prop in [
            UIA_ControlTypePropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_RuntimeIdPropertyId,
            UIA_NamePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsValuePatternAvailablePropertyId,
            UIA_ValueValuePropertyId,
            UIA_ValueIsReadOnlyPropertyId,
            UIA_IsRangeValuePatternAvailablePropertyId,
            UIA_RangeValueIsReadOnlyPropertyId,
            UIA_IsTextEditPatternAvailablePropertyId,
            UIA_IsInvokePatternAvailablePropertyId,
            UIA_IsSelectionItemPatternAvailablePropertyId,
            UIA_SelectionItemIsSelectedPropertyId,
            UIA_IsTogglePatternAvailablePropertyId,
            UIA_ToggleToggleStatePropertyId,
        ] {
            let _ = req.AddProperty(prop);
        }
        Some(req)
    }
}

/// Minimal `IUIAutomationCacheRequest` for hit-testing (`ElementFromPointBuildCache`) + parent
/// promotion so post-click control identification uses 1 IPC instead of ~12.
fn build_point_cache_request(auto: &IUIAutomation) -> Option<IUIAutomationCacheRequest> {
    unsafe {
        let req = auto.CreateCacheRequest().ok()?;
        for prop in [
            UIA_ProcessIdPropertyId,
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_HelpTextPropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_IsValuePatternAvailablePropertyId,
            UIA_ValueValuePropertyId,
            UIA_IsTogglePatternAvailablePropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_IsSelectionItemPatternAvailablePropertyId,
            UIA_SelectionItemIsSelectedPropertyId,
            UIA_IsExpandCollapsePatternAvailablePropertyId,
            UIA_ExpandCollapseExpandCollapseStatePropertyId,
        ] {
            let _ = req.AddProperty(prop);
        }
        Some(req)
    }
}

/// Minimal `IUIAutomationCacheRequest` for cache-miss fallback walks (`find_cached_or_walk`).
fn build_rid_cache_request(auto: &IUIAutomation) -> Option<IUIAutomationCacheRequest> {
    unsafe {
        let req = auto.CreateCacheRequest().ok()?;
        let _ = req.AddProperty(UIA_RuntimeIdPropertyId);
        Some(req)
    }
}

unsafe fn cached_bool_prop(
    el: &IUIAutomationElement,
    prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<bool> {
    let v = el.GetCachedPropertyValue(prop).ok()?;
    variant_strict_bool(&v)
}

unsafe fn cached_i32_prop(
    el: &IUIAutomationElement,
    prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<i32> {
    let v = el.GetCachedPropertyValue(prop).ok()?;
    variant_strict_i32(&v)
}

unsafe fn cached_string_prop(
    el: &IUIAutomationElement,
    prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<String> {
    let v = el.GetCachedPropertyValue(prop).ok()?;
    variant_strict_string(&v)
}

fn cached_runtime_id(el: &IUIAutomationElement) -> Option<String> {
    unsafe {
        if let Ok(v) = el.GetCachedPropertyValue(UIA_RuntimeIdPropertyId) {
            if let Some(id) = variant_runtime_id(&v) {
                return Some(id);
            }
        }
    }
    runtime_id_string(el)
}

fn inspect_element_cached(
    el: &IUIAutomationElement,
    ct: UIA_CONTROLTYPE_ID,
    inside_doc: bool,
    shallow: bool,
    include_text: bool,
) -> Option<UiaElement> {
    unsafe {
        let (kind, _) = control_type_name(ct);
        if !is_inspectable_kind(kind, include_text) {
            return None;
        }
        if el.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false) {
            return None;
        }
        let key = cached_runtime_id(el)?;
        let name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
        let enabled = el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        let password = el.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(false);
        let focused = el
            .CachedHasKeyboardFocus()
            .map(|b| b.as_bool())
            .unwrap_or(false);

        let mut value = None;
        let mut value_pattern_ro: Option<bool> = None;
        if (matches!(kind, "Edit" | "Document" | "ComboBox") || (kind == "Text" && name.is_empty()))
            && cached_bool_prop(el, UIA_IsValuePatternAvailablePropertyId).unwrap_or(false)
        {
            let ro = cached_bool_prop(el, UIA_ValueIsReadOnlyPropertyId).unwrap_or(true);
            value_pattern_ro = Some(ro);
            if !password {
                if let Some(s) = cached_string_prop(el, UIA_ValueValuePropertyId) {
                    if !s.is_empty() {
                        value = Some(s.chars().take(160).collect());
                    }
                }
            }
        }

        let mut range_value_pattern_ro: Option<bool> = None;
        if kind == "Edit"
            && enabled
            && !matches!(value_pattern_ro, Some(true))
            && cached_bool_prop(el, UIA_IsRangeValuePatternAvailablePropertyId).unwrap_or(false)
        {
            let ro = cached_bool_prop(el, UIA_RangeValueIsReadOnlyPropertyId).unwrap_or(true);
            range_value_pattern_ro = Some(ro);
        }

        let mut has_text_edit = false;
        let mut text_pattern_ro: Option<bool> = None;
        if kind == "Document" && enabled && !matches!(value_pattern_ro, Some(true)) {
            has_text_edit =
                cached_bool_prop(el, UIA_IsTextEditPatternAvailablePropertyId).unwrap_or(false);
            // At most one Document root per window checks TextPattern IsReadOnly attribute live.
            text_pattern_ro = el
                .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                .ok()
                .and_then(|tp| tp.DocumentRange().ok())
                .and_then(|range| range.GetAttributeValue(UIA_IsReadOnlyAttributeId).ok())
                .and_then(|v| variant_strict_bool(&v));
        }

        let (value_writable, text_editable) = compute_uia_write_capabilities(
            kind,
            enabled,
            value_pattern_ro,
            range_value_pattern_ro,
            has_text_edit,
            text_pattern_ro,
        );

        let mut invoke_pattern = matches!(
            kind,
            "Button" | "Hyperlink" | "MenuItem" | "CheckBox" | "RadioButton" | "ListItem"
        ) && cached_bool_prop(el, UIA_IsInvokePatternAvailablePropertyId)
            .unwrap_or(false);

        let (select_pattern, mut selected) =
            if matches!(kind, "TabItem" | "RadioButton" | "ListItem")
                && cached_bool_prop(el, UIA_IsSelectionItemPatternAvailablePropertyId)
                    .unwrap_or(false)
            {
                (
                    true,
                    cached_bool_prop(el, UIA_SelectionItemIsSelectedPropertyId).unwrap_or(false),
                )
            } else {
                (false, false)
            };

        if matches!(kind, "CheckBox" | "Button" | "MenuItem")
            && cached_bool_prop(el, UIA_IsTogglePatternAvailablePropertyId).unwrap_or(false)
        {
            if let Some(raw_ts) = cached_i32_prop(el, UIA_ToggleToggleStatePropertyId) {
                let ts = match raw_ts {
                    v if v == ToggleState_On.0 => Some(ToggleStateKind::On),
                    v if v == ToggleState_Off.0 => Some(ToggleStateKind::Off),
                    v if v == ToggleState_Indeterminate.0 => Some(ToggleStateKind::Indeterminate),
                    _ => None,
                };
                if let Some(ts) = ts {
                    invoke_pattern = true;
                    if kind == "CheckBox" {
                        selected = ts == ToggleStateKind::On;
                    }
                }
            }
        }

        let bounds = el.CachedBoundingRectangle().ok().and_then(|r| {
            if r.right > r.left && r.bottom > r.top {
                Some([r.left, r.top, r.right, r.bottom])
            } else {
                None
            }
        });

        Some(UiaElement {
            key,
            kind: kind.to_string(),
            name,
            value,
            focused,
            enabled,
            value_writable,
            text_editable,
            invoke_pattern,
            select_pattern,
            selected,
            password,
            inside_doc,
            shallow,
            bounds,
        })
    }
}

fn inspect_element(
    el: &IUIAutomationElement,
    ct: UIA_CONTROLTYPE_ID,
    inside_doc: bool,
    shallow: bool,
    include_text: bool,
) -> Option<UiaElement> {
    unsafe {
        let (kind, _) = control_type_name(ct);
        if !is_inspectable_kind(kind, include_text) {
            return None;
        }
        if el
            .CurrentIsOffscreen()
            .map(|b| b.as_bool())
            .unwrap_or(false)
        {
            return None;
        }
        let key = runtime_id_string(el)?;
        let name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
        let enabled = el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        let password = el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false);
        let focused = el
            .CurrentHasKeyboardFocus()
            .map(|b| b.as_bool())
            .unwrap_or(false);

        let mut value = None;
        let mut value_pattern_ro: Option<bool> = None;
        // Skip redundant cross-process ValuePattern IPC on static Text nodes that already expose
        // their label via CurrentName(), cutting real-webpage UIA COM calls significantly.
        if matches!(kind, "Edit" | "Document" | "ComboBox") || (kind == "Text" && name.is_empty()) {
            if let Ok(vp) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            {
                let ro = vp.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true);
                value_pattern_ro = Some(ro);
                if !password {
                    if let Ok(v) = vp.CurrentValue() {
                        let s = v.to_string();
                        if !s.is_empty() {
                            value = Some(s.chars().take(160).collect());
                        }
                    }
                }
            }
        }
        let mut range_value_pattern_ro: Option<bool> = None;
        if kind == "Edit" && enabled && !matches!(value_pattern_ro, Some(true)) {
            if let Ok(rvp) =
                el.GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
            {
                let ro = rvp.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true);
                range_value_pattern_ro = Some(ro);
            }
        }
        let mut has_text_edit = false;
        let mut text_pattern_ro: Option<bool> = None;
        if kind == "Document" && enabled && !matches!(value_pattern_ro, Some(true)) {
            has_text_edit = el
                .GetCurrentPatternAs::<IUIAutomationTextEditPattern>(UIA_TextEditPatternId)
                .is_ok();
            text_pattern_ro = el
                .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                .ok()
                .and_then(|tp| tp.DocumentRange().ok())
                .and_then(|range| range.GetAttributeValue(UIA_IsReadOnlyAttributeId).ok())
                .and_then(|v| variant_strict_bool(&v));
        }
        let (value_writable, text_editable) = compute_uia_write_capabilities(
            kind,
            enabled,
            value_pattern_ro,
            range_value_pattern_ro,
            has_text_edit,
            text_pattern_ro,
        );

        let mut invoke_pattern = matches!(
            kind,
            "Button" | "Hyperlink" | "MenuItem" | "CheckBox" | "RadioButton" | "ListItem"
        ) && el
            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            .is_ok();

        let (select_pattern, mut selected) =
            if matches!(kind, "TabItem" | "RadioButton" | "ListItem") {
                match read_selection_state(el) {
                    Some(sel) => (true, sel),
                    None => (false, false),
                }
            } else {
                (false, false)
            };

        if matches!(kind, "CheckBox" | "Button" | "MenuItem") {
            if let Some(ts) = read_toggle_state(el) {
                invoke_pattern = true;
                if kind == "CheckBox" {
                    selected = ts == ToggleStateKind::On;
                }
            }
        }

        let bounds = el.CurrentBoundingRectangle().ok().and_then(|r| {
            if r.right > r.left && r.bottom > r.top {
                Some([r.left, r.top, r.right, r.bottom])
            } else {
                None
            }
        });

        Some(UiaElement {
            key,
            kind: kind.to_string(),
            name,
            value,
            focused,
            enabled,
            value_writable,
            text_editable,
            invoke_pattern,
            select_pattern,
            selected,
            password,
            inside_doc,
            shallow,
            bounds,
        })
    }
}

struct UiaComTreeSource<'a> {
    walker: &'a IUIAutomationTreeWalker,
    cache_req: Option<&'a IUIAutomationCacheRequest>,
    cache: &'a mut HashMap<String, IUIAutomationElement>,
    deadline: Instant,
    canceled: &'a dyn Fn() -> bool,
}

impl UiaTreeSource for UiaComTreeSource<'_> {
    type Node = IUIAutomationElement;
    type ControlType = UIA_CONTROLTYPE_ID;

    fn control_type(&mut self, node: &Self::Node) -> Self::ControlType {
        unsafe {
            if self.cache_req.is_some() {
                if let Ok(ct) = node.CachedControlType() {
                    return ct;
                }
            }
            node.CurrentControlType().unwrap_or(UIA_CONTROLTYPE_ID(0))
        }
    }

    fn kind_for(&self, ct: Self::ControlType) -> &'static str {
        control_type_name(ct).0
    }

    fn is_document(&self, ct: Self::ControlType) -> bool {
        ct == UIA_DocumentControlTypeId
    }

    fn has_children(&mut self, node: &Self::Node) -> bool {
        unsafe { self.walker.GetFirstChildElement(node).is_ok() }
    }

    fn children(&mut self, node: &Self::Node) -> (Vec<Self::Node>, bool) {
        const MAX_TREE_SIBLINGS: usize = 600;
        let mut out = Vec::new();
        let first = unsafe {
            match self.cache_req {
                Some(req) => self.walker.GetFirstChildElementBuildCache(node, req),
                None => self.walker.GetFirstChildElement(node),
            }
        };
        if let Ok(mut cur) = first {
            loop {
                out.push(cur.clone());
                if out.len() >= MAX_TREE_SIBLINGS {
                    return (out, true);
                }
                #[allow(clippy::manual_is_multiple_of)]
                if out.len() % 4 == 0 && self.is_expired() {
                    return (out, true);
                }
                let next_res = unsafe {
                    match self.cache_req {
                        Some(req) => self.walker.GetNextSiblingElementBuildCache(&cur, req),
                        None => self.walker.GetNextSiblingElement(&cur),
                    }
                };
                match next_res {
                    Ok(next) => cur = next,
                    Err(_) => break,
                }
            }
        }
        (out, false)
    }

    fn inspect(
        &mut self,
        node: &Self::Node,
        ct: Self::ControlType,
        inside_doc: bool,
        shallow: bool,
        include_text: bool,
    ) -> Option<UiaElement> {
        if self.is_expired() {
            return None;
        }
        if self.cache_req.is_some() {
            inspect_element_cached(node, ct, inside_doc, shallow, include_text)
        } else {
            inspect_element(node, ct, inside_doc, shallow, include_text)
        }
    }

    fn on_keep(&mut self, key: &str, node: &Self::Node) {
        self.cache.insert(key.to_string(), node.clone());
    }

    fn is_expired(&mut self) -> bool {
        Instant::now() >= self.deadline || (self.canceled)()
    }
}

#[allow(clippy::too_many_arguments)]
fn read_tree_sync(
    auto: &IUIAutomation,
    cache_req: Option<&IUIAutomationCacheRequest>,
    hwnd: HWND,
    max_elements: usize,
    max_depth: usize,
    include_text: bool,
    cache_hwnd: &mut isize,
    cache: &mut HashMap<String, IUIAutomationElement>,
    canceled: &dyn Fn() -> bool,
) -> Result<UiaTreeSnapshot> {
    // Keep the COM walk budget well below the async timeout so large real webpages and heavy
    // Office ribbons always return a usable partial snapshot without starving subsequent clicks.
    let low_ram = crate::win_system::is_low_memory_pressure();
    let walk_ms = if max_elements <= 360 {
        if low_ram { 320 } else { 420 }
    } else if low_ram {
        750
    } else {
        1100
    };
    let deadline = Instant::now() + Duration::from_millis(walk_ms);
    let root = unsafe {
        match cache_req {
            Some(req) => auto.ElementFromHandleBuildCache(hwnd, req)?,
            None => auto.ElementFromHandle(hwnd)?,
        }
    };
    let walker: IUIAutomationTreeWalker = unsafe { auto.ControlViewWalker()? };

    let hwnd_raw = hwnd.0 as isize;
    let cache_cap = if crate::win_system::is_low_memory_pressure() {
        256
    } else {
        2400
    };
    if *cache_hwnd != hwnd_raw || max_elements > 360 || cache.len() > cache_cap {
        *cache_hwnd = hwnd_raw;
        cache.clear();
        if cache.capacity() > cache_cap * 2 {
            cache.shrink_to(cache_cap);
        }
    }

    let mut source = UiaComTreeSource {
        walker: &walker,
        cache_req,
        cache,
        deadline,
        canceled,
    };
    let out = walk_uia_tree(&mut source, root, max_elements, max_depth, include_text);

    let bounds = window_rect_dpi(hwnd)
        .map(|r| format!("{},{},{},{}", r.left, r.top, r.right, r.bottom))
        .unwrap_or_default();

    Ok(UiaTreeSnapshot {
        window_id: (hwnd.0 as isize).to_string(),
        title: window_title(hwnd),
        bounds,
        elements: out.elements,
        truncated: out.truncated,
    })
}

fn find_cached_or_walk(
    auto: &IUIAutomation,
    rid_cache_req: Option<&IUIAutomationCacheRequest>,
    hwnd: HWND,
    key: &str,
    cache_hwnd: isize,
    cache: &mut HashMap<String, IUIAutomationElement>,
) -> Option<IUIAutomationElement> {
    if cache_hwnd == hwnd.0 as isize {
        if let Some(el) = cache.get(key) {
            if runtime_id_string(el).as_deref() == Some(key) {
                return Some(el.clone());
            }
        }
    }
    const MAX_WALK_VISITED: usize = 1200;
    const MAX_WALK_SIBLINGS: usize = 512;
    let deadline = Instant::now() + Duration::from_millis(750);
    let root = unsafe {
        match rid_cache_req {
            Some(req) => auto.ElementFromHandleBuildCache(hwnd, req).ok()?,
            None => auto.ElementFromHandle(hwnd).ok()?,
        }
    };
    let walker = unsafe { auto.ControlViewWalker().ok()? };
    let mut stack = vec![(root, 0usize)];
    let mut seen_rids: HashSet<String> = HashSet::with_capacity(256);
    let mut visited = 0usize;
    while let Some((node, depth)) = stack.pop() {
        visited += 1;
        #[allow(clippy::manual_is_multiple_of)]
        if visited > MAX_WALK_VISITED || (visited % 4 == 0 && Instant::now() >= deadline) {
            break;
        }
        let rid_opt = if rid_cache_req.is_some() {
            cached_runtime_id(&node)
        } else {
            runtime_id_string(&node)
        };
        if let Some(rid) = rid_opt {
            if rid == key {
                if cache_hwnd == hwnd.0 as isize {
                    cache.insert(rid, node.clone());
                }
                return Some(node);
            }
            if !seen_rids.insert(rid) {
                continue;
            }
        }
        if depth >= 42 {
            continue;
        }
        let first = unsafe {
            match rid_cache_req {
                Some(req) => walker.GetFirstChildElementBuildCache(&node, req),
                None => walker.GetFirstChildElement(&node),
            }
        };
        if let Ok(mut cur) = first {
            let mut sibs = 0usize;
            loop {
                sibs += 1;
                stack.push((cur.clone(), depth + 1));
                #[allow(clippy::manual_is_multiple_of)]
                if sibs >= MAX_WALK_SIBLINGS || (sibs % 8 == 0 && Instant::now() >= deadline) {
                    break;
                }
                let next_res = unsafe {
                    match rid_cache_req {
                        Some(req) => walker.GetNextSiblingElementBuildCache(&cur, req),
                        None => walker.GetNextSiblingElement(&cur),
                    }
                };
                match next_res {
                    Ok(next) => cur = next,
                    Err(_) => break,
                }
            }
        }
    }
    None
}

fn element_halo(el: &IUIAutomationElement, verb: &str) -> Option<HaloTarget> {
    unsafe {
        let r = el.CurrentBoundingRectangle().ok()?;
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        if w <= 0 || h <= 0 {
            return None;
        }
        let name = el
            .CurrentName()
            .ok()
            .map(|b| b.to_string())
            .unwrap_or_default();
        let short: String = name.trim().chars().take(14).collect();
        let label = if short.is_empty() {
            verb.to_string()
        } else {
            format!("{} · {}", verb, short)
        };
        Some(HaloTarget {
            x: r.left + w / 2,
            y: r.top + h / 2,
            width: Some(w),
            height: Some(h),
            label,
            style: HaloStyle::Click,
        })
    }
}

fn invoke_sync(
    auto: &IUIAutomation,
    rid_cache_req: Option<&IUIAutomationCacheRequest>,
    hwnd: HWND,
    key: &str,
    select_only: bool,
    cache_hwnd: isize,
    cache: &mut HashMap<String, IUIAutomationElement>,
) -> Result<(bool, Option<HaloTarget>)> {
    let Some(el) = find_cached_or_walk(auto, rid_cache_req, hwnd, key, cache_hwnd, cache) else {
        return Ok((false, None));
    };
    let halo = element_halo(&el, if select_only { "选择" } else { "点击" });
    unsafe {
        if select_only {
            if let Ok(sp) = el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                UIA_SelectionItemPatternId,
            ) {
                if sp.Select().is_ok() {
                    return Ok((true, halo));
                }
            }
        }
        if !select_only {
            if let Ok(tp) =
                el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            {
                if tp.Toggle().is_ok() {
                    return Ok((true, halo));
                }
            }
            // Standard Win32 common dialogs (`#32770` / `bosa_sdm*`) often spawn nested modal
            // alerts synchronously inside `InvokePattern::Invoke()`, blocking the COM thread
            // until the alert closes. Clicking the visible button rectangle directly dispatches
            // asynchronously in <5ms with zero COM deadlock.
            if requires_real_input_for_set_value(&window_class_name(hwnd)) {
                if let Ok(ct) = el.CurrentControlType() {
                    if ct == UIA_ButtonControlTypeId {
                        if let Ok(r) = el.CurrentBoundingRectangle() {
                            if r.right > r.left && r.bottom > r.top {
                                let cx = r.left + (r.right - r.left) / 2;
                                let cy = r.top + (r.bottom - r.top) / 2;
                                let _hud_guard =
                                    crate::hud_win::with_hud_click_passthrough_for_point(cx, cy);
                                if click_point_raw(cx, cy) {
                                    return Ok((true, halo));
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Ok(inv) = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
            if inv.Invoke().is_ok() {
                return Ok((true, halo));
            }
        }
        if let Ok(sp) =
            el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        {
            if sp.Select().is_ok() {
                return Ok((true, halo));
            }
        }
    }
    Ok((false, None))
}

/// Standard Win32 common dialogs (`#32770`: File Open, Save As, Export, Find/Replace, Print)
/// and legacy SDM dialogs (`bosa_sdm*`) host wrapper Edit/ComboBox controls whose internal
/// state only updates on authentic user input notifications (`EN_CHANGE` / `CBN_EDITCHANGE`),
/// not silent `ValuePattern::SetValue` writes.
pub(crate) fn requires_real_input_for_set_value(window_class: &str) -> bool {
    let c = window_class.trim();
    c == "#32770" || c.to_ascii_lowercase().starts_with("bosa_sdm")
}

/// Editable `ComboBox` controls across Win32, Office ribbon/Name Box (`NetUIHWND`), and
/// Chromium frequently accept `ValuePattern::SetValue` on the outer wrapper without firing
/// their internal edit/navigation handlers (`CBN_EDITCHANGE` / Enter jump). Route non-empty
/// fills through real focus + `Ctrl+A` + paste + Enter instead.
pub(crate) fn control_type_requires_real_input(control_type_id: i32) -> bool {
    control_type_id == UIA_ComboBoxControlTypeId.0
}

fn set_value_sync(
    auto: &IUIAutomation,
    rid_cache_req: Option<&IUIAutomationCacheRequest>,
    hwnd: HWND,
    key: &str,
    text: &str,
    cache_hwnd: isize,
    cache: &mut HashMap<String, IUIAutomationElement>,
) -> Result<(bool, Option<HaloTarget>)> {
    if !text.is_empty() && requires_real_input_for_set_value(&window_class_name(hwnd)) {
        // Decline ValuePattern so caller runs focus + Ctrl+A + real paste/keyboard input,
        // firing EN_CHANGE / CBN_EDITCHANGE so common Save/Open dialogs honor the full path.
        return Ok((false, None));
    }
    let Some(el) = find_cached_or_walk(auto, rid_cache_req, hwnd, key, cache_hwnd, cache) else {
        return Ok((false, None));
    };
    if !text.is_empty() {
        if let Ok(ct) = unsafe { el.CurrentControlType() } {
            if control_type_requires_real_input(ct.0) {
                return Ok((false, None));
            }
        }
    }
    let halo = element_halo(&el, "输入");
    unsafe {
        let _ = el.SetFocus();
        if let Ok(vp) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
            if !vp.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true)
                && vp.SetValue(&BSTR::from(text)).is_ok()
            {
                return Ok((true, halo));
            }
        }
    }
    Ok((false, None))
}

fn click_sync(
    auto: &IUIAutomation,
    rid_cache_req: Option<&IUIAutomationCacheRequest>,
    hwnd: HWND,
    key: &str,
    cache_hwnd: isize,
    cache: &mut HashMap<String, IUIAutomationElement>,
) -> Result<(bool, Option<HaloTarget>)> {
    let Some(el) = find_cached_or_walk(auto, rid_cache_req, hwnd, key, cache_hwnd, cache) else {
        return Ok((false, None));
    };
    let halo = element_halo(&el, "点击");
    unsafe {
        let _ = el.SetFocus();
        if let Ok(r) = el.CurrentBoundingRectangle() {
            if r.right > r.left && r.bottom > r.top {
                let cx = r.left + (r.right - r.left) / 2;
                let cy = r.top + (r.bottom - r.top) / 2;
                let _hud_guard = crate::hud_win::with_hud_click_passthrough_for_point(cx, cy);
                let ok = click_point_raw(cx, cy);
                return Ok((ok, if ok { halo } else { None }));
            }
        }
    }
    Ok((false, None))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToggleStateKind {
    On,
    Off,
    Indeterminate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpandStateKind {
    Expanded,
    Collapsed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PointControlInfo {
    kind: &'static str,
    name: String,
    value: Option<String>,
    enabled: bool,
    toggle_state: Option<ToggleStateKind>,
    selected: Option<bool>,
    expanded: Option<ExpandStateKind>,
}

impl Default for PointControlInfo {
    fn default() -> Self {
        Self {
            kind: "Other",
            name: String::new(),
            value: None,
            enabled: true,
            toggle_state: None,
            selected: None,
            expanded: None,
        }
    }
}

unsafe fn read_toggle_state(el: &IUIAutomationElement) -> Option<ToggleStateKind> {
    let tp = el
        .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
        .ok()?;
    match tp.CurrentToggleState().ok()? {
        s if s == ToggleState_On => Some(ToggleStateKind::On),
        s if s == ToggleState_Off => Some(ToggleStateKind::Off),
        s if s == ToggleState_Indeterminate => Some(ToggleStateKind::Indeterminate),
        _ => None,
    }
}

unsafe fn read_selection_state(el: &IUIAutomationElement) -> Option<bool> {
    let sp = el
        .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        .ok()?;
    Some(sp.CurrentIsSelected().map(|b| b.as_bool()).unwrap_or(false))
}

unsafe fn read_expand_state(el: &IUIAutomationElement) -> Option<ExpandStateKind> {
    let ep = el
        .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
        .ok()?;
    match ep.CurrentExpandCollapseState().ok()? {
        s if s == ExpandCollapseState_Expanded => Some(ExpandStateKind::Expanded),
        s if s == ExpandCollapseState_Collapsed => Some(ExpandStateKind::Collapsed),
        _ => None,
    }
}

#[allow(non_upper_case_globals)]
fn point_control_type_name(ct: UIA_CONTROLTYPE_ID) -> &'static str {
    let (kind, _) = control_type_name(ct);
    if kind != "Other" {
        return kind;
    }
    match ct {
        UIA_SplitButtonControlTypeId => "SplitButton",
        UIA_SliderControlTypeId => "Slider",
        UIA_SpinnerControlTypeId => "Spinner",
        UIA_PaneControlTypeId => "Pane",
        UIA_WindowControlTypeId => "Window",
        UIA_GroupControlTypeId => "Group",
        UIA_ImageControlTypeId => "Image",
        UIA_CustomControlTypeId => "Custom",
        UIA_ToolBarControlTypeId => "ToolBar",
        UIA_MenuBarControlTypeId => "MenuBar",
        UIA_TitleBarControlTypeId => "TitleBar",
        _ => "Other",
    }
}

fn is_primary_interactive_kind(kind: &str) -> bool {
    matches!(
        kind,
        "Button"
            | "CheckBox"
            | "RadioButton"
            | "MenuItem"
            | "TabItem"
            | "ComboBox"
            | "Edit"
            | "Hyperlink"
            | "ListItem"
            | "TreeItem"
            | "DataItem"
            | "HeaderItem"
            | "SplitButton"
            | "Slider"
            | "Spinner"
    )
}

fn is_container_boundary_kind(kind: &str) -> bool {
    matches!(
        kind,
        "Window" | "Document" | "ToolBar" | "MenuBar" | "TitleBar"
    )
}

fn is_noisy_container_kind(kind: &str) -> bool {
    matches!(
        kind,
        "Pane"
            | "Window"
            | "Group"
            | "Image"
            | "Custom"
            | "Document"
            | "ToolBar"
            | "MenuBar"
            | "TitleBar"
            | "Other"
    )
}

/// Strip Private Use Area icon-font glyphs (Segoe MDL2 / Fluent Icons), control characters,
/// collapse whitespace, replace embedded double-quotes, and truncate cleanly.
fn sanitize_control_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        let code = ch as u32;
        if (0xE000..=0xF8FF).contains(&code) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        let mapped = if ch == '"' { '\'' } else { ch };
        out.push(mapped);
        prev_space = false;
    }
    let trimmed = out.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn format_point_control(info: &PointControlInfo) -> Option<String> {
    let clean_name = sanitize_control_text(&info.name, 48);
    let clean_val = info
        .value
        .as_deref()
        .map(|v| sanitize_control_text(v, 32))
        .filter(|v| !v.is_empty() && v != &clean_name);

    let has_interactive_state = info.toggle_state.is_some()
        || info.selected.is_some()
        || info.expanded.is_some()
        || !info.enabled;

    if is_noisy_container_kind(info.kind) {
        // Pure canvases, unnamed panes, bare windows, and static images/documents must not
        // pollute click receipts. Only retain a Custom container if it has BOTH a real name
        // and an explicit interactive UIA pattern state (e.g. a custom toggle widget).
        if info.kind != "Custom" || clean_name.is_empty() || !has_interactive_state {
            return None;
        }
    } else if info.kind == "Text" {
        if clean_name.is_empty() {
            return None;
        }
    } else if clean_name.is_empty() && clean_val.is_none() && !has_interactive_state {
        // Keep unambiguous unnamed input/choice widgets as a minimal kind label; drop
        // unlabeled generic items/buttons with no state so icon wrappers don't leak noise.
        if !matches!(
            info.kind,
            "Edit" | "ComboBox" | "Slider" | "Spinner" | "CheckBox" | "RadioButton"
        ) {
            return None;
        }
    }

    let mut out = String::from(info.kind);
    if !clean_name.is_empty() {
        out.push_str(" \"");
        out.push_str(&clean_name);
        out.push('"');
    }
    if let Some(val) = clean_val {
        out.push_str(" value=\"");
        out.push_str(&val);
        out.push('"');
    }

    let mut tags: Vec<&'static str> = Vec::new();
    if let Some(ts) = info.toggle_state {
        tags.push(match ts {
            ToggleStateKind::On => "on",
            ToggleStateKind::Off => "off",
            ToggleStateKind::Indeterminate => "indeterminate",
        });
    }
    if let Some(sel) = info.selected {
        if sel {
            tags.push("selected");
        } else if info.toggle_state.is_none() {
            tags.push("unselected");
        }
    }
    if let Some(exp) = info.expanded {
        tags.push(match exp {
            ExpandStateKind::Expanded => "expanded",
            ExpandStateKind::Collapsed => "collapsed",
        });
    }
    if !info.enabled {
        tags.push("disabled");
    }

    if !tags.is_empty() {
        out.push_str(" [");
        out.push_str(&tags.join(", "));
        out.push(']');
    }
    Some(out)
}

/// Resolve a hit-tested leaf and up to a few ancestor controls (`chain[0]` is the leaf returned
/// by `ElementFromPoint`, followed by immediate ControlView parents). Promotes presentational
/// child leaves (e.g. `Image`/`Text` inside a WinUI `Button`/`ListItem`) to their interactive
/// parent without crossing window/document/toolbar boundaries.
fn resolve_point_control_chain(chain: &[PointControlInfo]) -> Option<String> {
    let leaf = chain.first()?;
    if is_container_boundary_kind(leaf.kind) {
        return None;
    }
    if is_primary_interactive_kind(leaf.kind) {
        if let Some(formatted) = format_point_control(leaf) {
            return Some(formatted);
        }
    }

    let leaf_text = if leaf.kind == "Text" {
        let s = sanitize_control_text(&leaf.name, 48);
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    } else {
        None
    };

    for anc in chain.iter().skip(1) {
        if is_container_boundary_kind(anc.kind) {
            break;
        }
        if is_primary_interactive_kind(anc.kind) {
            let mut merged = anc.clone();
            if sanitize_control_text(&merged.name, 48).is_empty() {
                if let Some(ref txt) = leaf_text {
                    merged.name = txt.clone();
                }
            }
            if let Some(formatted) = format_point_control(&merged) {
                return Some(formatted);
            }
        }
    }

    format_point_control(leaf)
}

fn inspect_point_element(el: &IUIAutomationElement) -> Option<PointControlInfo> {
    unsafe {
        let ct = el.CurrentControlType().ok()?;
        let kind = point_control_type_name(ct);
        if is_container_boundary_kind(kind) {
            return Some(PointControlInfo {
                kind,
                ..Default::default()
            });
        }
        let mut name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
        if sanitize_control_text(&name, 48).is_empty() {
            if let Ok(help) = el.CurrentHelpText() {
                let h = help.to_string();
                if !sanitize_control_text(&h, 48).is_empty() {
                    name = h;
                }
            }
        }
        let enabled = el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        let password = el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false);

        let value = if !password && matches!(kind, "Edit" | "ComboBox" | "Slider" | "Spinner") {
            el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .ok()
                .and_then(|vp| vp.CurrentValue().ok())
                .map(|v| v.to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        let check_patterns = is_primary_interactive_kind(kind) || kind == "Custom";
        let toggle_state = if check_patterns {
            read_toggle_state(el)
        } else {
            None
        };
        let selected = if check_patterns {
            read_selection_state(el)
        } else {
            None
        };
        let expanded = if matches!(
            kind,
            "ComboBox" | "SplitButton" | "Button" | "MenuItem" | "TreeItem"
        ) {
            read_expand_state(el)
        } else {
            None
        };

        Some(PointControlInfo {
            kind,
            name,
            value,
            enabled,
            toggle_state,
            selected,
            expanded,
        })
    }
}

fn inspect_point_element_cached(el: &IUIAutomationElement) -> Option<PointControlInfo> {
    unsafe {
        let ct = el.CachedControlType().ok()?;
        let kind = point_control_type_name(ct);
        if is_container_boundary_kind(kind) {
            return Some(PointControlInfo {
                kind,
                ..Default::default()
            });
        }
        let mut name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
        if sanitize_control_text(&name, 48).is_empty() {
            if let Some(h) = cached_string_prop(el, UIA_HelpTextPropertyId) {
                if !sanitize_control_text(&h, 48).is_empty() {
                    name = h;
                }
            }
        }
        let enabled = el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        let password = el.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(false);

        let value = if !password
            && matches!(kind, "Edit" | "ComboBox" | "Slider" | "Spinner")
            && cached_bool_prop(el, UIA_IsValuePatternAvailablePropertyId).unwrap_or(false)
        {
            cached_string_prop(el, UIA_ValueValuePropertyId).filter(|s| !s.is_empty())
        } else {
            None
        };

        let check_patterns = is_primary_interactive_kind(kind) || kind == "Custom";
        let toggle_state = if check_patterns
            && cached_bool_prop(el, UIA_IsTogglePatternAvailablePropertyId).unwrap_or(false)
        {
            cached_i32_prop(el, UIA_ToggleToggleStatePropertyId).and_then(|v| match v {
                x if x == ToggleState_On.0 => Some(ToggleStateKind::On),
                x if x == ToggleState_Off.0 => Some(ToggleStateKind::Off),
                x if x == ToggleState_Indeterminate.0 => Some(ToggleStateKind::Indeterminate),
                _ => None,
            })
        } else {
            None
        };
        let selected = if check_patterns
            && cached_bool_prop(el, UIA_IsSelectionItemPatternAvailablePropertyId).unwrap_or(false)
        {
            Some(cached_bool_prop(el, UIA_SelectionItemIsSelectedPropertyId).unwrap_or(false))
        } else {
            None
        };
        let expanded = if matches!(
            kind,
            "ComboBox" | "SplitButton" | "Button" | "MenuItem" | "TreeItem"
        ) && cached_bool_prop(el, UIA_IsExpandCollapsePatternAvailablePropertyId)
            .unwrap_or(false)
        {
            cached_i32_prop(el, UIA_ExpandCollapseExpandCollapseStatePropertyId).and_then(|v| {
                match v {
                    x if x == ExpandCollapseState_Expanded.0 => Some(ExpandStateKind::Expanded),
                    x if x == ExpandCollapseState_Collapsed.0 => Some(ExpandStateKind::Collapsed),
                    _ => None,
                }
            })
        } else {
            None
        };

        Some(PointControlInfo {
            kind,
            name,
            value,
            enabled,
            toggle_state,
            selected,
            expanded,
        })
    }
}

fn element_at_point_sync(
    auto: &IUIAutomation,
    point_cache_req: Option<&IUIAutomationCacheRequest>,
    x: i32,
    y: i32,
) -> Option<String> {
    let _hud_guard = crate::hud_win::with_hud_click_passthrough_for_point(x, y);
    let leaf = unsafe {
        match point_cache_req {
            Some(req) => auto.ElementFromPointBuildCache(POINT { x, y }, req).ok()?,
            None => auto.ElementFromPoint(POINT { x, y }).ok()?,
        }
    };
    let leaf_info = if point_cache_req.is_some() {
        inspect_point_element_cached(&leaf)?
    } else {
        inspect_point_element(&leaf)?
    };
    if is_container_boundary_kind(leaf_info.kind) {
        return None;
    }
    if is_primary_interactive_kind(leaf_info.kind) {
        if let Some(formatted) = format_point_control(&leaf_info) {
            return Some(formatted);
        }
    }

    let mut chain = vec![leaf_info];
    if let Ok(walker) = unsafe { auto.ControlViewWalker() } {
        let mut cur = leaf;
        for _ in 0..3 {
            let parent_res = unsafe {
                match point_cache_req {
                    Some(req) => walker.GetParentElementBuildCache(&cur, req),
                    None => walker.GetParentElement(&cur),
                }
            };
            let Ok(parent) = parent_res else {
                break;
            };
            let pinfo_opt = if point_cache_req.is_some() {
                inspect_point_element_cached(&parent)
            } else {
                inspect_point_element(&parent)
            };
            if let Some(pinfo) = pinfo_opt {
                let stop = is_container_boundary_kind(pinfo.kind);
                chain.push(pinfo);
                if stop {
                    break;
                }
            }
            cur = parent;
        }
    }
    resolve_point_control_chain(&chain)
}

#[cfg(test)]
mod tests {
    use super::{
        format_point_control, resolve_point_control_chain, sanitize_control_text, ExpandStateKind,
        PointControlInfo, ToggleStateKind,
    };

    #[test]
    fn formats_interactive_controls_and_uia_pattern_states() {
        let selected_btn = PointControlInfo {
            kind: "Button",
            name: "三角形".into(),
            selected: Some(true),
            ..Default::default()
        };
        assert_eq!(
            format_point_control(&selected_btn).as_deref(),
            Some("Button \"三角形\" [selected]")
        );

        let checked_box = PointControlInfo {
            kind: "CheckBox",
            name: "填充".into(),
            toggle_state: Some(ToggleStateKind::On),
            ..Default::default()
        };
        assert_eq!(
            format_point_control(&checked_box).as_deref(),
            Some("CheckBox \"填充\" [on]")
        );

        let unchecked_box = PointControlInfo {
            kind: "CheckBox",
            name: "轮廓".into(),
            toggle_state: Some(ToggleStateKind::Off),
            ..Default::default()
        };
        assert_eq!(
            format_point_control(&unchecked_box).as_deref(),
            Some("CheckBox \"轮廓\" [off]")
        );

        let indet_box = PointControlInfo {
            kind: "CheckBox",
            name: "全选".into(),
            toggle_state: Some(ToggleStateKind::Indeterminate),
            ..Default::default()
        };
        assert_eq!(
            format_point_control(&indet_box).as_deref(),
            Some("CheckBox \"全选\" [indeterminate]")
        );

        let menu_item = PointControlInfo {
            kind: "MenuItem",
            name: "保存".into(),
            ..Default::default()
        };
        assert_eq!(
            format_point_control(&menu_item).as_deref(),
            Some("MenuItem \"保存\"")
        );

        let disabled_btn = PointControlInfo {
            kind: "Button",
            name: "提交".into(),
            enabled: false,
            ..Default::default()
        };
        assert_eq!(
            format_point_control(&disabled_btn).as_deref(),
            Some("Button \"提交\" [disabled]")
        );

        let combo = PointControlInfo {
            kind: "ComboBox",
            name: "粗细".into(),
            value: Some("3 px".into()),
            expanded: Some(ExpandStateKind::Expanded),
            ..Default::default()
        };
        assert_eq!(
            format_point_control(&combo).as_deref(),
            Some("ComboBox \"粗细\" value=\"3 px\" [expanded]")
        );

        let unselected_item = PointControlInfo {
            kind: "ListItem",
            name: "矩形".into(),
            selected: Some(false),
            ..Default::default()
        };
        assert_eq!(
            format_point_control(&unselected_item).as_deref(),
            Some("ListItem \"矩形\" [unselected]")
        );

        // Toggle On + selected=false should not emit contradictory "unselected"
        let toggle_and_unselected = PointControlInfo {
            kind: "Button",
            name: "粗体".into(),
            toggle_state: Some(ToggleStateKind::On),
            selected: Some(false),
            enabled: false,
            ..Default::default()
        };
        assert_eq!(
            format_point_control(&toggle_and_unselected).as_deref(),
            Some("Button \"粗体\" [on, disabled]")
        );

        // Unnamed Edit keeps minimal kind label; unnamed stateless Button drops noise;
        // unnamed stateful Button keeps state tag.
        assert_eq!(
            format_point_control(&PointControlInfo {
                kind: "Edit",
                ..Default::default()
            })
            .as_deref(),
            Some("Edit")
        );
        assert_eq!(
            format_point_control(&PointControlInfo {
                kind: "Button",
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            format_point_control(&PointControlInfo {
                kind: "Button",
                selected: Some(true),
                ..Default::default()
            })
            .as_deref(),
            Some("Button [selected]")
        );
    }

    #[test]
    fn filters_pure_canvas_unnamed_panes_and_bare_windows() {
        for noisy in [
            PointControlInfo {
                kind: "Pane",
                name: String::new(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "Pane",
                name: "Canvas".into(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "Group",
                name: "Shapes".into(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "Window",
                name: "无标题 - 画图".into(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "Document",
                name: "Example Page".into(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "Image",
                name: String::new(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "Custom",
                name: String::new(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "Text",
                name: "\u{E710}   ".into(),
                ..Default::default()
            },
        ] {
            assert_eq!(
                format_point_control(&noisy),
                None,
                "expected None for {noisy:?}"
            );
        }

        // Custom widget with BOTH real name and explicit toggle state is kept
        let custom_toggle = PointControlInfo {
            kind: "Custom",
            name: "静音".into(),
            toggle_state: Some(ToggleStateKind::On),
            ..Default::default()
        };
        assert_eq!(
            format_point_control(&custom_toggle).as_deref(),
            Some("Custom \"静音\" [on]")
        );
    }

    #[test]
    fn promotes_icon_or_text_leaf_to_interactive_parent_within_window_boundary() {
        // WinUI 3 / Ribbon icon inside a selectable ListItem
        let chain = vec![
            PointControlInfo {
                kind: "Image",
                name: String::new(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "ListItem",
                name: "三角形".into(),
                selected: Some(true),
                ..Default::default()
            },
        ];
        assert_eq!(
            resolve_point_control_chain(&chain).as_deref(),
            Some("ListItem \"三角形\" [selected]")
        );

        // Text child inside an unnamed toggle button inherits the leaf label
        let unnamed_parent_chain = vec![
            PointControlInfo {
                kind: "Text",
                name: "填充".into(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "Button",
                name: String::new(),
                toggle_state: Some(ToggleStateKind::On),
                ..Default::default()
            },
        ];
        assert_eq!(
            resolve_point_control_chain(&unnamed_parent_chain).as_deref(),
            Some("Button \"填充\" [on]")
        );

        // Canvas Pane inside Window must stop at Window boundary and return None
        let canvas_chain = vec![
            PointControlInfo {
                kind: "Pane",
                name: String::new(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "Window",
                name: "画图".into(),
                ..Default::default()
            },
            PointControlInfo {
                kind: "Button",
                name: "ShouldNotCrossBoundary".into(),
                ..Default::default()
            },
        ];
        assert_eq!(resolve_point_control_chain(&canvas_chain), None);
    }

    #[test]
    fn sanitizes_icon_glyphs_whitespace_quotes_and_truncates() {
        assert_eq!(
            sanitize_control_text(" \u{E710}  \"三角形\"\n\t按钮 ", 48),
            "'三角形' 按钮"
        );
        assert_eq!(sanitize_control_text("\u{E700}\u{E701}", 48), "");
        assert_eq!(sanitize_control_text("abcdefghij", 6), "abcde…");
    }

    #[test]
    fn common_win32_dialogs_require_real_input_for_set_value() {
        assert!(super::requires_real_input_for_set_value("#32770"));
        assert!(super::requires_real_input_for_set_value(" #32770 "));
        assert!(super::requires_real_input_for_set_value("bosa_sdm_rich"));
        assert!(super::requires_real_input_for_set_value("BOSA_SDM_Dialog"));
        assert!(!super::requires_real_input_for_set_value("Notepad"));
        assert!(!super::requires_real_input_for_set_value(
            "ApplicationFrameWindow"
        ));
        assert!(!super::requires_real_input_for_set_value(""));
        assert!(super::control_type_requires_real_input(
            super::UIA_ComboBoxControlTypeId.0
        ));
        assert!(!super::control_type_requires_real_input(
            super::UIA_EditControlTypeId.0
        ));
    }

    #[test]
    fn format_focused_control_includes_safe_name_and_hides_passwords() {
        assert_eq!(
            super::format_focused_control("ControlType.DataItem", Some("A1"), false),
            "ControlType.DataItem \"A1\""
        );
        assert_eq!(
            super::format_focused_control("ControlType.Edit", Some("名称框"), false),
            "ControlType.Edit \"名称框\""
        );
        assert_eq!(
            super::format_focused_control("ControlType.Edit", Some("SecretPass"), true),
            "ControlType.Edit"
        );
        assert_eq!(
            super::format_focused_control("ControlType.Edit", Some("   "), false),
            "ControlType.Edit"
        );
    }

    #[test]
    fn probe_backoff_cools_down_busy_hwnd_without_blocking_other_windows() {
        let mut tracker = super::ProbeBackoffTracker::new(
            std::time::Duration::from_secs(12),
            std::time::Duration::from_secs(30),
            2,
        );
        let t0 = std::time::Instant::now();
        let canvas_hwnd: isize = 0x1001;
        let dialog_hwnd: isize = 0x2002;

        // First timeout does not trigger cooldown yet.
        assert!(tracker.record_timeout(canvas_hwnd, t0).is_none());
        assert!(!tracker.is_cooled_down(canvas_hwnd, t0));

        // Second consecutive timeout triggers 12s cooldown for canvas_hwnd only.
        assert_eq!(
            tracker.record_timeout(canvas_hwnd, t0 + std::time::Duration::from_millis(300)),
            Some(std::time::Duration::from_secs(12))
        );
        assert!(tracker.is_cooled_down(canvas_hwnd, t0 + std::time::Duration::from_secs(5)));
        // Unrelated dialog / Office HWND stays 100% immediate.
        assert!(!tracker.is_cooled_down(dialog_hwnd, t0 + std::time::Duration::from_secs(5)));

        // After cooldown elapses, another timeout escalates to 24s (capped at 30s).
        let t_after = t0 + std::time::Duration::from_secs(13);
        assert!(!tracker.is_cooled_down(canvas_hwnd, t_after));
        assert_eq!(
            tracker.record_timeout(canvas_hwnd, t_after),
            Some(std::time::Duration::from_secs(24))
        );
        let t_after2 = t_after + std::time::Duration::from_secs(25);
        assert_eq!(
            tracker.record_timeout(canvas_hwnd, t_after2),
            Some(std::time::Duration::from_secs(30))
        );

        // Any successful probe clears backoff immediately.
        tracker.record_success(canvas_hwnd);
        assert!(!tracker.is_cooled_down(canvas_hwnd, t_after2));
        assert!(tracker.record_timeout(canvas_hwnd, t_after2).is_none());
    }
}
