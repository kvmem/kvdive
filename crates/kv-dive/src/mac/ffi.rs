//! Minimal, zero-crate FFI bindings to macOS CoreFoundation, CoreGraphics,
//! ApplicationServices (AXUIElement), and libSystem (`proc_pidpath`).

#![allow(dead_code)]

use std::ffi::c_void;
use std::ptr;

pub type CFTypeRef = *const c_void;
pub type CFIndex = isize;
pub type CFTypeID = usize;

pub const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
pub const K_CF_NUMBER_SINT64_TYPE: CFIndex = 4;
pub const K_CF_NUMBER_FLOAT64_TYPE: CFIndex = 6;

pub const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
pub const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

pub const K_CG_HID_EVENT_TAP: u32 = 0;

pub const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
pub const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
pub const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
pub const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
pub const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
pub const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;

pub const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
pub const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
pub const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
pub const K_CG_SCROLL_EVENT_UNIT_LINE: u32 = 1;

pub const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
pub const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
pub const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
pub const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

pub const K_AX_ERROR_SUCCESS: i32 = 0;
pub const K_AX_VALUE_CGPOINT_TYPE: i32 = 1;
pub const K_AX_VALUE_CGSIZE_TYPE: i32 = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub static kCFBooleanTrue: CFTypeRef;
    pub static kCFBooleanFalse: CFTypeRef;

    pub fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    pub fn CFStringGetTypeID() -> CFTypeID;
    pub fn CFNumberGetTypeID() -> CFTypeID;
    pub fn CFBooleanGetTypeID() -> CFTypeID;
    pub fn CFArrayGetTypeID() -> CFTypeID;
    pub fn CFDictionaryGetTypeID() -> CFTypeID;

    pub fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: u32,
        is_external_representation: u8,
    ) -> CFTypeRef;
    pub fn CFStringGetLength(the_string: CFTypeRef) -> CFIndex;
    pub fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
    pub fn CFStringGetCString(
        the_string: CFTypeRef,
        buffer: *mut i8,
        buffer_size: CFIndex,
        encoding: u32,
    ) -> u8;

    pub fn CFNumberGetValue(
        number: CFTypeRef,
        the_type: CFIndex,
        value_ptr: *mut c_void,
    ) -> u8;
    pub fn CFBooleanGetValue(boolean: CFTypeRef) -> u8;

    pub fn CFArrayGetCount(the_array: CFTypeRef) -> CFIndex;
    pub fn CFArrayGetValueAtIndex(the_array: CFTypeRef, idx: CFIndex) -> CFTypeRef;
    pub fn CFDictionaryGetValue(the_dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    pub fn CGPreflightScreenCaptureAccess() -> bool;
    pub fn CGMainDisplayID() -> u32;
    pub fn CGDisplayBounds(display: u32) -> CGRect;
    pub fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFTypeRef;
    pub fn CGRectMakeWithDictionaryRepresentation(dict: CFTypeRef, rect: *mut CGRect) -> bool;

    pub fn CGEventCreateMouseEvent(
        source: CFTypeRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CFTypeRef;
    pub fn CGEventCreateKeyboardEvent(
        source: CFTypeRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CFTypeRef;
    pub fn CGEventCreateScrollWheelEvent2(
        source: CFTypeRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CFTypeRef;
    pub fn CGEventSetFlags(event: CFTypeRef, flags: u64);
    pub fn CGEventSetIntegerValueField(event: CFTypeRef, field: u32, value: i64);
    pub fn CGEventKeyboardSetUnicodeString(
        event: CFTypeRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    pub fn CGEventPost(tap: u32, event: CFTypeRef);
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub fn AXIsProcessTrusted() -> bool;
    pub fn AXUIElementGetTypeID() -> CFTypeID;
    pub fn AXValueGetTypeID() -> CFTypeID;
    pub fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    pub fn AXUIElementCreateSystemWide() -> CFTypeRef;
    pub fn AXUIElementGetPid(element: CFTypeRef, pid: *mut i32) -> i32;
    pub fn AXUIElementSetMessagingTimeout(element: CFTypeRef, timeout_in_seconds: f32) -> i32;
    pub fn AXUIElementCopyAttributeValue(
        element: CFTypeRef,
        attribute: CFTypeRef,
        value: *mut CFTypeRef,
    ) -> i32;
    pub fn AXUIElementSetAttributeValue(
        element: CFTypeRef,
        attribute: CFTypeRef,
        value: CFTypeRef,
    ) -> i32;
    pub fn AXUIElementPerformAction(element: CFTypeRef, action: CFTypeRef) -> i32;
    pub fn AXUIElementCopyActionNames(element: CFTypeRef, names: *mut CFTypeRef) -> i32;
    pub fn AXUIElementCopyElementAtPosition(
        application: CFTypeRef,
        x: f32,
        y: f32,
        element: *mut CFTypeRef,
    ) -> i32;
    pub fn AXValueCreate(the_type: i32, value_ptr: *const c_void) -> CFTypeRef;
    pub fn AXValueGetValue(value: CFTypeRef, the_type: i32, value_ptr: *mut c_void) -> u8;
}

extern "C" {
    pub fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;
}

/// Owned CoreFoundation / CoreGraphics / AXUIElement reference released on Drop.
#[derive(Debug)]
pub struct CfRef(CFTypeRef);

// Safety: CoreFoundation objects held by `CfRef` are reference-counted and only
// accessed via thread-safe CoreFoundation / AXUIElement APIs under lock or blocking threads.
unsafe impl Send for CfRef {}
unsafe impl Sync for CfRef {}

impl CfRef {
    /// Wrap a newly created / copied CF object (+1 retain count). Returns `None` for null.
    pub unsafe fn from_owned(ptr: CFTypeRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }

    /// Retain and wrap a borrowed CF object. Returns `None` for null.
    pub unsafe fn from_borrowed(ptr: CFTypeRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            CFRetain(ptr);
            Some(Self(ptr))
        }
    }

    pub fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Clone for CfRef {
    fn clone(&self) -> Self {
        unsafe {
            CFRetain(self.0);
        }
        Self(self.0)
    }
}

impl Drop for CfRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CFRelease(self.0);
            }
        }
    }
}

pub fn cf_string(s: &str) -> Option<CfRef> {
    let bytes = s.as_bytes();
    unsafe {
        CfRef::from_owned(CFStringCreateWithBytes(
            ptr::null(),
            bytes.as_ptr(),
            bytes.len() as CFIndex,
            K_CF_STRING_ENCODING_UTF8,
            0,
        ))
    }
}

pub fn cf_to_string(ptr: CFTypeRef) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(ptr) != CFStringGetTypeID() {
            return None;
        }
        let len = CFStringGetLength(ptr);
        if len <= 0 {
            return Some(String::new());
        }
        let max_bytes = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) + 1;
        if max_bytes <= 0 || max_bytes > 16 * 1024 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; max_bytes as usize];
        let ok = CFStringGetCString(
            ptr,
            buf.as_mut_ptr() as *mut i8,
            max_bytes,
            K_CF_STRING_ENCODING_UTF8,
        );
        if ok == 0 {
            return None;
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Some(String::from_utf8_lossy(&buf[..nul]).into_owned())
    }
}

pub fn cf_to_i64(ptr: CFTypeRef) -> Option<i64> {
    if ptr.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(ptr) != CFNumberGetTypeID() {
            return None;
        }
        let mut val: i64 = 0;
        let ok = CFNumberGetValue(ptr, K_CF_NUMBER_SINT64_TYPE, &mut val as *mut i64 as *mut c_void);
        if ok != 0 {
            Some(val)
        } else {
            None
        }
    }
}

pub fn cf_to_f64(ptr: CFTypeRef) -> Option<f64> {
    if ptr.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(ptr) != CFNumberGetTypeID() {
            return None;
        }
        let mut val: f64 = 0.0;
        let ok =
            CFNumberGetValue(ptr, K_CF_NUMBER_FLOAT64_TYPE, &mut val as *mut f64 as *mut c_void);
        if ok != 0 {
            Some(val)
        } else {
            None
        }
    }
}

pub fn cf_to_bool(ptr: CFTypeRef) -> Option<bool> {
    if ptr.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(ptr) == CFBooleanGetTypeID() {
            return Some(CFBooleanGetValue(ptr) != 0);
        }
        if CFGetTypeID(ptr) == CFNumberGetTypeID() {
            return cf_to_i64(ptr).map(|v| v != 0);
        }
        None
    }
}

pub fn cf_dict_get(dict: CFTypeRef, key: &str) -> Option<CFTypeRef> {
    if dict.is_null() {
        return None;
    }
    let k = cf_string(key)?;
    unsafe {
        if CFGetTypeID(dict) != CFDictionaryGetTypeID() {
            return None;
        }
        let v = CFDictionaryGetValue(dict, k.as_ptr());
        if v.is_null() {
            None
        } else {
            Some(v)
        }
    }
}

pub fn cf_array_len(arr: CFTypeRef) -> usize {
    if arr.is_null() {
        return 0;
    }
    unsafe {
        if CFGetTypeID(arr) != CFArrayGetTypeID() {
            return 0;
        }
        CFArrayGetCount(arr).max(0) as usize
    }
}

pub fn cf_array_get(arr: CFTypeRef, idx: usize) -> Option<CFTypeRef> {
    if arr.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(arr) != CFArrayGetTypeID() {
            return None;
        }
        let len = CFArrayGetCount(arr);
        if (idx as CFIndex) >= len {
            return None;
        }
        let v = CFArrayGetValueAtIndex(arr, idx as CFIndex);
        if v.is_null() {
            None
        } else {
            Some(v)
        }
    }
}

pub fn screen_recording_granted() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

pub fn accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

pub fn main_display_bounds() -> (i32, i32, i32, i32) {
    let rect = unsafe { CGDisplayBounds(CGMainDisplayID()) };
    (
        rect.origin.x.round() as i32,
        rect.origin.y.round() as i32,
        rect.size.width.round().max(0.0) as i32,
        rect.size.height.round().max(0.0) as i32,
    )
}

pub fn pid_exec_path(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    let mut buf = [0u8; 4096];
    let n = unsafe { proc_pidpath(pid as i32, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    if n <= 0 {
        return String::new();
    }
    let len = (n as usize).min(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

pub fn ax_copy_attr(elem: CFTypeRef, attr: &str) -> Option<CfRef> {
    if elem.is_null() {
        return None;
    }
    let key = cf_string(attr)?;
    let mut out: CFTypeRef = ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(elem, key.as_ptr(), &mut out) };
    if err != K_AX_ERROR_SUCCESS || out.is_null() {
        return None;
    }
    unsafe { CfRef::from_owned(out) }
}

pub fn ax_attr_string(elem: CFTypeRef, attr: &str) -> Option<String> {
    let v = ax_copy_attr(elem, attr)?;
    cf_to_string(v.as_ptr())
}

pub fn ax_attr_bool(elem: CFTypeRef, attr: &str) -> Option<bool> {
    let v = ax_copy_attr(elem, attr)?;
    cf_to_bool(v.as_ptr())
}

pub fn ax_attr_point(elem: CFTypeRef, attr: &str) -> Option<CGPoint> {
    let v = ax_copy_attr(elem, attr)?;
    unsafe {
        if CFGetTypeID(v.as_ptr()) != AXValueGetTypeID() {
            return None;
        }
        let mut pt = CGPoint::default();
        if AXValueGetValue(
            v.as_ptr(),
            K_AX_VALUE_CGPOINT_TYPE,
            &mut pt as *mut CGPoint as *mut c_void,
        ) != 0
        {
            Some(pt)
        } else {
            None
        }
    }
}

pub fn ax_attr_size(elem: CFTypeRef, attr: &str) -> Option<CGSize> {
    let v = ax_copy_attr(elem, attr)?;
    unsafe {
        if CFGetTypeID(v.as_ptr()) != AXValueGetTypeID() {
            return None;
        }
        let mut sz = CGSize::default();
        if AXValueGetValue(
            v.as_ptr(),
            K_AX_VALUE_CGSIZE_TYPE,
            &mut sz as *mut CGSize as *mut c_void,
        ) != 0
        {
            Some(sz)
        } else {
            None
        }
    }
}

pub fn ax_element_bounds(elem: CFTypeRef) -> Option<[i32; 4]> {
    let pos = ax_attr_point(elem, "AXPosition")?;
    let sz = ax_attr_size(elem, "AXSize")?;
    let l = pos.x.round() as i32;
    let t = pos.y.round() as i32;
    let w = sz.width.round() as i32;
    let h = sz.height.round() as i32;
    if w <= 0 || h <= 0 {
        return None;
    }
    Some([l, t, l + w, t + h])
}

pub fn ax_set_bool_attr(elem: CFTypeRef, attr: &str, value: bool) -> bool {
    let Some(key) = cf_string(attr) else {
        return false;
    };
    unsafe {
        let cf_b = if value { kCFBooleanTrue } else { kCFBooleanFalse };
        AXUIElementSetAttributeValue(elem, key.as_ptr(), cf_b) == K_AX_ERROR_SUCCESS
    }
}

pub fn ax_set_string_attr(elem: CFTypeRef, attr: &str, value: &str) -> bool {
    let Some(key) = cf_string(attr) else {
        return false;
    };
    let Some(val) = cf_string(value) else {
        return false;
    };
    unsafe { AXUIElementSetAttributeValue(elem, key.as_ptr(), val.as_ptr()) == K_AX_ERROR_SUCCESS }
}

pub fn ax_set_point_attr(elem: CFTypeRef, attr: &str, pt: CGPoint) -> bool {
    let Some(key) = cf_string(attr) else {
        return false;
    };
    let Some(val) = (unsafe {
        CfRef::from_owned(AXValueCreate(
            K_AX_VALUE_CGPOINT_TYPE,
            &pt as *const CGPoint as *const c_void,
        ))
    }) else {
        return false;
    };
    unsafe { AXUIElementSetAttributeValue(elem, key.as_ptr(), val.as_ptr()) == K_AX_ERROR_SUCCESS }
}

pub fn ax_set_size_attr(elem: CFTypeRef, attr: &str, sz: CGSize) -> bool {
    let Some(key) = cf_string(attr) else {
        return false;
    };
    let Some(val) = (unsafe {
        CfRef::from_owned(AXValueCreate(
            K_AX_VALUE_CGSIZE_TYPE,
            &sz as *const CGSize as *const c_void,
        ))
    }) else {
        return false;
    };
    unsafe { AXUIElementSetAttributeValue(elem, key.as_ptr(), val.as_ptr()) == K_AX_ERROR_SUCCESS }
}

pub fn ax_perform_action(elem: CFTypeRef, action: &str) -> bool {
    let Some(act) = cf_string(action) else {
        return false;
    };
    unsafe { AXUIElementPerformAction(elem, act.as_ptr()) == K_AX_ERROR_SUCCESS }
}

pub fn ax_action_names(elem: CFTypeRef) -> Vec<String> {
    if elem.is_null() {
        return Vec::new();
    }
    let mut out: CFTypeRef = ptr::null();
    let err = unsafe { AXUIElementCopyActionNames(elem, &mut out) };
    if err != K_AX_ERROR_SUCCESS || out.is_null() {
        return Vec::new();
    }
    let Some(arr) = (unsafe { CfRef::from_owned(out) }) else {
        return Vec::new();
    };
    let n = cf_array_len(arr.as_ptr());
    let mut names = Vec::with_capacity(n);
    for i in 0..n {
        if let Some(item) = cf_array_get(arr.as_ptr(), i) {
            if let Some(s) = cf_to_string(item) {
                names.push(s);
            }
        }
    }
    names
}
