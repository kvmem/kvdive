#![cfg(windows)]

use crate::input_win::click_point_raw;
use crate::windows_win::{id_to_hwnd, window_rect_dpi, window_title};
use anyhow::{anyhow, Result};
use kv_core::types::{HaloStyle, HaloTarget, UiaElement, UiaTreeSnapshot, WindowInfo};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::BSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayUnaccessData,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
    IUIAutomationValuePattern, ToggleState_On, UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId,
    UIA_ComboBoxControlTypeId, UIA_DataItemControlTypeId, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_HeaderItemControlTypeId, UIA_HyperlinkControlTypeId,
    UIA_InvokePatternId, UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId,
    UIA_RadioButtonControlTypeId, UIA_SelectionItemPatternId, UIA_TabItemControlTypeId,
    UIA_TextControlTypeId, UIA_TogglePatternId, UIA_TreeItemControlTypeId, UIA_ValuePatternId,
    UIA_CONTROLTYPE_ID,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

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

struct BusyGuard(Arc<AtomicBool>);
impl BusyGuard {
    fn acquire(flag: &Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag.clone())
    }
}
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct UiaWorker {
    tx: Sender<UiaCmd>,
    busy: Arc<AtomicBool>,
}

impl UiaWorker {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel::<UiaCmd>();
        let busy = Arc::new(AtomicBool::new(false));
        let busy_bg = busy.clone();
        std::thread::Builder::new()
            .name("kv-uia-com".into())
            .spawn(move || {
                unsafe {
                    let _ =
                        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let uia: Option<IUIAutomation> =
                    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok() };
                let mut cache_hwnd: isize = 0;
                let mut cache: HashMap<String, IUIAutomationElement> = HashMap::new();

                while let Ok(cmd) = rx.recv() {
                    let Some(ref auto) = uia else {
                        let _busy_guard = BusyGuard::acquire(&busy_bg);
                        match cmd {
                            UiaCmd::ReadTree { reply, .. } => {
                                let _ = reply.send(Err(anyhow!("IUIAutomation unavailable")));
                            }
                            UiaCmd::FocusedControl { reply } => {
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

                    let _busy_guard = BusyGuard::acquire(&busy_bg);
                    match cmd {
                        UiaCmd::FocusedControl { reply } => {
                            let res = focused_control_sync(auto);
                            let _ = reply.send(res);
                        }
                        UiaCmd::ReadTree {
                            hwnd,
                            max_elements,
                            max_depth,
                            include_text,
                            reply,
                        } => {
                            let res = read_tree_sync(
                                auto,
                                HWND(hwnd as *mut core::ffi::c_void),
                                max_elements,
                                max_depth,
                                include_text,
                                &mut cache_hwnd,
                                &mut cache,
                            );
                            let _ = reply.send(res);
                        }
                        UiaCmd::Invoke {
                            hwnd,
                            key,
                            select_only,
                            reply,
                        } => {
                            let res = invoke_sync(
                                auto,
                                HWND(hwnd as *mut core::ffi::c_void),
                                &key,
                                select_only,
                                cache_hwnd,
                                &cache,
                            );
                            let _ = reply.send(res);
                        }
                        UiaCmd::SetValue {
                            hwnd,
                            key,
                            text,
                            reply,
                        } => {
                            let res = set_value_sync(
                                auto,
                                HWND(hwnd as *mut core::ffi::c_void),
                                &key,
                                &text,
                                cache_hwnd,
                                &cache,
                            );
                            let _ = reply.send(res);
                        }
                        UiaCmd::Click { hwnd, key, reply } => {
                            let res = click_sync(
                                auto,
                                HWND(hwnd as *mut core::ffi::c_void),
                                &key,
                                cache_hwnd,
                                &cache,
                            );
                            let _ = reply.send(res);
                        }
                    }
                }
            })
            .expect("spawn uia worker");
        Self { tx, busy }
    }

    pub async fn focused_control(&self) -> Option<(u32, String)> {
        if self.busy.load(Ordering::Acquire) {
            return None;
        }
        let (reply, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(UiaCmd::FocusedControl { reply }).is_err() {
            return None;
        }
        tokio::time::timeout(Duration::from_millis(120), rx)
            .await
            .ok()?
            .ok()
            .flatten()
    }

    pub async fn read_tree(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot> {
        if self.busy.load(Ordering::Acquire) {
            return Err(anyhow!("UIA worker busy"));
        }
        let hwnd = id_to_hwnd(&target.id).ok_or_else(|| anyhow!("Invalid window id"))?;
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(UiaCmd::ReadTree {
                hwnd: hwnd.0 as isize,
                max_elements,
                max_depth,
                include_text,
                reply,
            })
            .map_err(|_| anyhow!("UIA worker stopped"))?;
        tokio::time::timeout(Duration::from_millis(2400), rx)
            .await
            .map_err(|_| anyhow!("UIA read timed out"))?
            .map_err(|_| anyhow!("UIA read canceled"))?
    }

    pub async fn invoke(
        &self,
        target: &WindowInfo,
        key: &str,
        select_only: bool,
    ) -> Result<(bool, Option<HaloTarget>)> {
        let Some(hwnd) = id_to_hwnd(&target.id) else {
            return Ok((false, None));
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(UiaCmd::Invoke {
                hwnd: hwnd.0 as isize,
                key: key.to_string(),
                select_only,
                reply,
            })
            .map_err(|_| anyhow!("UIA worker stopped"))?;
        rx.await.map_err(|_| anyhow!("UIA invoke canceled"))?
    }

    pub async fn set_value(
        &self,
        target: &WindowInfo,
        key: &str,
        text: &str,
    ) -> Result<(bool, Option<HaloTarget>)> {
        let Some(hwnd) = id_to_hwnd(&target.id) else {
            return Ok((false, None));
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(UiaCmd::SetValue {
                hwnd: hwnd.0 as isize,
                key: key.to_string(),
                text: text.to_string(),
                reply,
            })
            .map_err(|_| anyhow!("UIA worker stopped"))?;
        rx.await.map_err(|_| anyhow!("UIA set_value canceled"))?
    }

    pub async fn click(
        &self,
        target: &WindowInfo,
        key: &str,
    ) -> Result<(bool, Option<HaloTarget>)> {
        let Some(hwnd) = id_to_hwnd(&target.id) else {
            return Ok((false, None));
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(UiaCmd::Click {
                hwnd: hwnd.0 as isize,
                key: key.to_string(),
                reply,
            })
            .map_err(|_| anyhow!("UIA worker stopped"))?;
        rx.await.map_err(|_| anyhow!("UIA click canceled"))?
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

fn focused_control_sync(auto: &IUIAutomation) -> Option<(u32, String)> {
    unsafe {
        let el = auto.GetFocusedElement().ok()?;
        let pid = el.CurrentProcessId().ok()? as u32;
        let ct = el.CurrentControlType().ok()?;
        let (_, prog) = control_type_name(ct);
        Some((pid, prog.to_string()))
    }
}

fn inspect_element(
    el: &IUIAutomationElement,
    inside_doc: bool,
    shallow: bool,
    include_text: bool,
) -> Option<UiaElement> {
    unsafe {
        if el
            .CurrentIsOffscreen()
            .map(|b| b.as_bool())
            .unwrap_or(false)
        {
            return None;
        }
        let ct = el.CurrentControlType().ok()?;
        let (kind, _) = control_type_name(ct);
        if kind == "Other" {
            return None;
        }
        if !include_text
            && matches!(
                kind,
                "Text" | "ListItem" | "TreeItem" | "DataItem" | "HeaderItem"
            )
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
        let mut value_writable = false;
        if matches!(kind, "Edit" | "Document" | "ComboBox" | "Text") {
            if let Ok(vp) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            {
                let ro = vp.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true);
                value_writable = !ro;
                if !password {
                    if let Ok(v) = vp.CurrentValue() {
                        let s = v.to_string();
                        if !s.is_empty() {
                            value = Some(s.chars().take(160).collect());
                        }
                    }
                }
            } else if kind == "Document" {
                // Rich editors like Notepad/Word expose Document without ValuePattern; still writable via paste!
                value_writable = enabled;
            }
        }

        let mut invoke_pattern = matches!(
            kind,
            "Button" | "Hyperlink" | "MenuItem" | "CheckBox" | "RadioButton" | "ListItem"
        ) && el
            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            .is_ok();

        let (select_pattern, mut selected) =
            if matches!(kind, "TabItem" | "RadioButton" | "ListItem") {
                if let Ok(sp) = el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                ) {
                    (
                        true,
                        sp.CurrentIsSelected().map(|b| b.as_bool()).unwrap_or(false),
                    )
                } else {
                    (false, false)
                }
            } else {
                (false, false)
            };

        if matches!(kind, "CheckBox" | "Button" | "MenuItem") {
            if let Ok(tp) =
                el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            {
                invoke_pattern = true;
                if kind == "CheckBox" {
                    selected = tp
                        .CurrentToggleState()
                        .map(|s| s == ToggleState_On)
                        .unwrap_or(false);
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

fn read_tree_sync(
    auto: &IUIAutomation,
    hwnd: HWND,
    max_elements: usize,
    max_depth: usize,
    include_text: bool,
    cache_hwnd: &mut isize,
    cache: &mut HashMap<String, IUIAutomationElement>,
) -> Result<UiaTreeSnapshot> {
    let deadline = Instant::now() + Duration::from_millis(1200);
    let root = unsafe { auto.ElementFromHandle(hwnd)? };
    let walker: IUIAutomationTreeWalker = unsafe { auto.ControlViewWalker()? };

    *cache_hwnd = hwnd.0 as isize;
    cache.clear();

    let mut seen: HashSet<String> = HashSet::new();
    let mut elements: Vec<UiaElement> = Vec::new();
    let mut doc_roots: Vec<(IUIAutomationElement, usize)> = Vec::new();
    let mut truncated = false;

    // Pass 1: Shallow window frame (depth <= 20 to cover nested Electron/WinUI/Ribbon rails,
    // deferring inside Document nodes; still strictly bounded by visited <= 1600 and deadline).
    let mut stack: Vec<(IUIAutomationElement, usize)> = vec![(root, 0)];
    let mut visited = 0usize;
    while let Some((node, depth)) = stack.pop() {
        visited += 1;
        #[allow(clippy::manual_is_multiple_of)]
        if visited > 1600 || (visited % 8 == 0 && Instant::now() >= deadline) {
            truncated = true;
            break;
        }
        let ct = unsafe { node.CurrentControlType().unwrap_or(UIA_CONTROLTYPE_ID(0)) };
        let is_doc = ct == UIA_DocumentControlTypeId;
        if let Some(info) = inspect_element(&node, false, true, include_text) {
            if seen.insert(info.key.clone()) {
                cache.insert(info.key.clone(), node.clone());
                elements.push(info);
            }
        }
        if is_doc {
            doc_roots.push((node, depth));
            continue;
        }
        if depth >= 20 {
            continue;
        }
        let mut children = Vec::new();
        if let Ok(mut cur) = unsafe { walker.GetFirstChildElement(&node) } {
            loop {
                children.push(cur.clone());
                match unsafe { walker.GetNextSiblingElement(&cur) } {
                    Ok(next) => cur = next,
                    Err(_) => break,
                }
            }
        }
        for ch in children.into_iter().rev() {
            stack.push((ch, depth + 1));
        }
    }

    // Pass 2: Deep walk inside Document nodes
    let mut doc_stack: Vec<(IUIAutomationElement, usize)> = doc_roots;
    let mut doc_visited = 0usize;
    while let Some((node, depth)) = doc_stack.pop() {
        doc_visited += 1;
        #[allow(clippy::manual_is_multiple_of)]
        if elements.len() >= max_elements
            || doc_visited > 2800
            || (doc_visited % 8 == 0 && Instant::now() >= deadline)
        {
            truncated = true;
            break;
        }
        if depth > max_depth {
            continue;
        }
        let mut children = Vec::new();
        if let Ok(mut cur) = unsafe { walker.GetFirstChildElement(&node) } {
            loop {
                children.push(cur.clone());
                match unsafe { walker.GetNextSiblingElement(&cur) } {
                    Ok(next) => cur = next,
                    Err(_) => break,
                }
            }
        }
        for ch in children.into_iter().rev() {
            if let Some(info) = inspect_element(&ch, true, false, include_text) {
                if seen.insert(info.key.clone()) {
                    cache.insert(info.key.clone(), ch.clone());
                    elements.push(info);
                }
            }
            if depth < max_depth {
                doc_stack.push((ch, depth + 1));
            }
        }
    }

    let bounds = window_rect_dpi(hwnd)
        .map(|r| format!("{},{},{},{}", r.left, r.top, r.right, r.bottom))
        .unwrap_or_default();

    Ok(UiaTreeSnapshot {
        window_id: (hwnd.0 as isize).to_string(),
        title: window_title(hwnd),
        bounds,
        elements,
        truncated,
    })
}

fn find_cached_or_walk(
    auto: &IUIAutomation,
    hwnd: HWND,
    key: &str,
    cache_hwnd: isize,
    cache: &HashMap<String, IUIAutomationElement>,
) -> Option<IUIAutomationElement> {
    if cache_hwnd == hwnd.0 as isize {
        if let Some(el) = cache.get(key) {
            if runtime_id_string(el).as_deref() == Some(key) {
                return Some(el.clone());
            }
        }
    }
    let root = unsafe { auto.ElementFromHandle(hwnd).ok()? };
    let walker = unsafe { auto.ControlViewWalker().ok()? };
    let mut stack = vec![(root, 0usize)];
    let mut visited = 0usize;
    while let Some((node, depth)) = stack.pop() {
        visited += 1;
        if visited > 2500 {
            break;
        }
        if runtime_id_string(&node).as_deref() == Some(key) {
            return Some(node);
        }
        if depth >= 42 {
            continue;
        }
        if let Ok(mut cur) = unsafe { walker.GetFirstChildElement(&node) } {
            loop {
                stack.push((cur.clone(), depth + 1));
                match unsafe { walker.GetNextSiblingElement(&cur) } {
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
    hwnd: HWND,
    key: &str,
    select_only: bool,
    cache_hwnd: isize,
    cache: &HashMap<String, IUIAutomationElement>,
) -> Result<(bool, Option<HaloTarget>)> {
    let Some(el) = find_cached_or_walk(auto, hwnd, key, cache_hwnd, cache) else {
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

fn set_value_sync(
    auto: &IUIAutomation,
    hwnd: HWND,
    key: &str,
    text: &str,
    cache_hwnd: isize,
    cache: &HashMap<String, IUIAutomationElement>,
) -> Result<(bool, Option<HaloTarget>)> {
    let Some(el) = find_cached_or_walk(auto, hwnd, key, cache_hwnd, cache) else {
        return Ok((false, None));
    };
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
    hwnd: HWND,
    key: &str,
    cache_hwnd: isize,
    cache: &HashMap<String, IUIAutomationElement>,
) -> Result<(bool, Option<HaloTarget>)> {
    let Some(el) = find_cached_or_walk(auto, hwnd, key, cache_hwnd, cache) else {
        return Ok((false, None));
    };
    let halo = element_halo(&el, "点击");
    unsafe {
        let _ = el.SetFocus();
        if let Ok(r) = el.CurrentBoundingRectangle() {
            if r.right > r.left && r.bottom > r.top {
                let cx = r.left + (r.right - r.left) / 2;
                let cy = r.top + (r.bottom - r.top) / 2;
                let ok = click_point_raw(cx, cy);
                return Ok((ok, if ok { halo } else { None }));
            }
        }
    }
    Ok((false, None))
}
