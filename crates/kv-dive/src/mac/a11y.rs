//! Best-effort macOS Accessibility (`AXUIElement`) tree reader, invoker, and hit-tester.
//!
//! Gracefully degrades to an empty snapshot when macOS Accessibility trust is not yet
//! granted so `kv-core` can continue operating via vision/shell/MCP paths without errors.

use crate::mac::ffi::{
    accessibility_trusted, ax_action_names, ax_attr_bool, ax_attr_string, ax_copy_attr,
    ax_element_bounds, ax_perform_action, ax_set_bool_attr, ax_set_string_attr, cf_array_get,
    cf_array_len, CfRef, AXUIElementCopyElementAtPosition, AXUIElementCreateSystemWide,
    AXUIElementSetMessagingTimeout, K_AX_ERROR_SUCCESS,
};
use crate::mac::input::click_screen_guarded;
use crate::mac::windows::{find_ax_window_for_target, focus_window_sync};
use anyhow::Result;
use kv_core::types::{UiaElement, UiaTreeSnapshot, WindowInfo};
use std::collections::{HashMap, VecDeque};
use std::ptr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct CachedAxNode {
    elem: CfRef,
    bounds: Option<[i32; 4]>,
}

#[derive(Default)]
pub struct MacA11yCache {
    nodes: Mutex<HashMap<String, CachedAxNode>>,
}

pub fn map_ax_role_to_kind(role: &str) -> &'static str {
    match role {
        "AXButton" | "AXMenuButton" | "AXDisclosureTriangle" => "Button",
        "AXTextField" | "AXTextArea" | "AXSearchField" => "Edit",
        "AXCheckBox" | "AXSwitch" => "CheckBox",
        "AXRadioButton" => "RadioButton",
        "AXPopUpButton" | "AXComboBox" => "ComboBox",
        "AXMenuItem" | "AXMenuBarItem" => "MenuItem",
        "AXTab" => "TabItem",
        "AXLink" => "Hyperlink",
        "AXStaticText" => "Text",
        "AXList" | "AXTable" => "List",
        "AXOutline" => "Tree",
        "AXWebArea" => "Document",
        "AXSlider" => "Slider",
        "AXToolbar" => "ToolBar",
        "AXWindow" | "AXSheet" | "AXDialog" => "Window",
        _ => "Custom",
    }
}

fn is_interactive_ax_role(role: &str) -> bool {
    matches!(
        role,
        "AXButton"
            | "AXMenuButton"
            | "AXTextField"
            | "AXTextArea"
            | "AXSearchField"
            | "AXCheckBox"
            | "AXSwitch"
            | "AXRadioButton"
            | "AXPopUpButton"
            | "AXComboBox"
            | "AXMenuItem"
            | "AXMenuBarItem"
            | "AXTab"
            | "AXLink"
            | "AXSlider"
            | "AXCell"
            | "AXRow"
    )
}

impl MacA11yCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn read_tree_sync(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot> {
        let mut snap = UiaTreeSnapshot {
            window_id: target.id.clone(),
            title: target.title.clone(),
            bounds: target.bounds.clone().unwrap_or_default(),
            elements: Vec::new(),
            truncated: false,
        };

        if !accessibility_trusted() {
            return Ok(snap);
        }
        let Some((_app, root_win)) = find_ax_window_for_target(target) else {
            return Ok(snap);
        };

        let elem_cap = max_elements.clamp(16, 400);
        let depth_cap = max_depth.clamp(2, 12);
        let deadline = Instant::now() + Duration::from_millis(800);

        let mut queue: VecDeque<(CfRef, usize, bool)> = VecDeque::new();
        queue.push_back((root_win, 0, false));

        let mut new_cache: HashMap<String, CachedAxNode> = HashMap::new();
        let mut seq = 0usize;

        while let Some((node, depth, inside_doc)) = queue.pop_front() {
            if Instant::now() >= deadline || snap.elements.len() >= elem_cap {
                snap.truncated = true;
                break;
            }
            unsafe {
                AXUIElementSetMessagingTimeout(node.as_ptr(), 0.12);
            }

            let role = ax_attr_string(node.as_ptr(), "AXRole").unwrap_or_default();
            let subrole = ax_attr_string(node.as_ptr(), "AXSubrole").unwrap_or_default();
            let next_inside_doc = inside_doc || role == "AXWebArea";

            let title = ax_attr_string(node.as_ptr(), "AXTitle").unwrap_or_default();
            let desc = ax_attr_string(node.as_ptr(), "AXDescription").unwrap_or_default();
            let is_password = subrole == "AXSecureTextField";
            let value = if is_password {
                None
            } else {
                ax_attr_string(node.as_ptr(), "AXValue")
                    .map(|s| {
                        s.replace(['\u{200e}', '\u{200f}'], "")
                            .trim()
                            .chars()
                            .take(160)
                            .collect::<String>()
                    })
                    .filter(|s| !s.is_empty())
            };
            // macOS `AXStaticText` places visible text in `AXValue` while leaving
            // `AXTitle`/`AXDescription` empty; mirror it into `name` so `kv-core`
            // text extraction (`e.kind == "Text" && !e.name.is_empty()`) sees it.
            let name = if !title.trim().is_empty() {
                title
            } else if !desc.trim().is_empty() {
                desc
            } else if role == "AXStaticText" {
                value.clone().unwrap_or_default()
            } else {
                String::new()
            };

            let interactive = is_interactive_ax_role(&role);
            let keep = interactive
                || (include_text && role == "AXStaticText" && (!name.trim().is_empty() || value.is_some()));

            if keep && depth > 0 {
                let bounds = ax_element_bounds(node.as_ptr());
                let enabled = ax_attr_bool(node.as_ptr(), "AXEnabled").unwrap_or(true);
                let focused = ax_attr_bool(node.as_ptr(), "AXFocused").unwrap_or(false);
                let selected = ax_attr_bool(node.as_ptr(), "AXSelected").unwrap_or(false);
                let actions = ax_action_names(node.as_ptr());
                let invoke_pattern = actions.iter().any(|a| a == "AXPress" || a == "AXConfirm");
                let text_editable = matches!(
                    role.as_str(),
                    "AXTextField" | "AXTextArea" | "AXSearchField" | "AXComboBox"
                );
                seq += 1;
                let key = format!("ax_{}", seq);
                snap.elements.push(UiaElement {
                    key: key.clone(),
                    kind: map_ax_role_to_kind(&role).to_string(),
                    name: name.chars().take(120).collect(),
                    value,
                    focused,
                    enabled,
                    value_writable: text_editable,
                    text_editable,
                    invoke_pattern,
                    select_pattern: role == "AXTab" || role == "AXRadioButton",
                    selected,
                    password: is_password,
                    inside_doc: next_inside_doc,
                    shallow: depth <= 3,
                    bounds,
                });
                new_cache.insert(key, CachedAxNode { elem: node.clone(), bounds });
            }

            if depth < depth_cap {
                if let Some(children) = ax_copy_attr(node.as_ptr(), "AXChildren") {
                    let count = cf_array_len(children.as_ptr()).min(96);
                    for i in 0..count {
                        if let Some(raw_child) = cf_array_get(children.as_ptr(), i) {
                            if let Some(child) = unsafe { CfRef::from_borrowed(raw_child) } {
                                queue.push_back((child, depth + 1, next_inside_doc));
                            }
                        }
                    }
                }
            }
        }

        if let Ok(mut guard) = self.nodes.lock() {
            *guard = new_cache;
        }
        Ok(snap)
    }

    pub fn invoke_sync(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool> {
        let Some((elem, bounds)) = self.lookup(key) else {
            return Ok(false);
        };
        let _ = focus_window_sync(target);
        if select_only && ax_set_bool_attr(elem.as_ptr(), "AXSelected", true) {
            return Ok(true);
        }
        if ax_perform_action(elem.as_ptr(), "AXPress") {
            return Ok(true);
        }
        if let Some([l, t, r, b]) = bounds {
            let res = click_screen_guarded((l + r) / 2, (t + b) / 2);
            return Ok(res.dispatched);
        }
        Ok(false)
    }

    pub fn set_value_sync(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool> {
        let Some((elem, bounds)) = self.lookup(key) else {
            return Ok(false);
        };
        let _ = focus_window_sync(target);
        let _ = ax_set_bool_attr(elem.as_ptr(), "AXFocused", true);
        if ax_set_string_attr(elem.as_ptr(), "AXValue", text) {
            return Ok(true);
        }
        // Fallback: click into control, Cmd+A, paste
        if let Some([l, t, r, b]) = bounds {
            let _ = click_screen_guarded((l + r) / 2, (t + b) / 2);
            let _ = crate::mac::input::send_keys_sync(
                target,
                &[("a".to_string(), vec!["cmd".to_string()])],
            );
            return Ok(crate::mac::input::paste_text_sync(target, text));
        }
        Ok(false)
    }

    pub fn click_sync(&self, target: &WindowInfo, key: &str) -> Result<bool> {
        let Some((elem, bounds)) = self.lookup(key) else {
            return Ok(false);
        };
        let _ = focus_window_sync(target);
        let live_bounds = ax_element_bounds(elem.as_ptr()).or(bounds);
        if let Some([l, t, r, b]) = live_bounds {
            let res = click_screen_guarded((l + r) / 2, (t + b) / 2);
            return Ok(res.dispatched);
        }
        Ok(ax_perform_action(elem.as_ptr(), "AXPress"))
    }

    fn lookup(&self, key: &str) -> Option<(CfRef, Option<[i32; 4]>)> {
        let guard = self.nodes.lock().ok()?;
        let entry = guard.get(key)?;
        Some((entry.elem.clone(), entry.bounds))
    }
}

pub fn control_at_point_sync(x: i32, y: i32) -> Option<String> {
    if !accessibility_trusted() {
        return None;
    }
    let sys = unsafe { CfRef::from_owned(AXUIElementCreateSystemWide()) }?;
    let mut out: *const std::ffi::c_void = ptr::null();
    let err = unsafe { AXUIElementCopyElementAtPosition(sys.as_ptr(), x as f32, y as f32, &mut out) };
    if err != K_AX_ERROR_SUCCESS || out.is_null() {
        return None;
    }
    let elem = unsafe { CfRef::from_owned(out) }?;
    let role = ax_attr_string(elem.as_ptr(), "AXRole").unwrap_or_default();
    let title = ax_attr_string(elem.as_ptr(), "AXTitle")
        .or_else(|| ax_attr_string(elem.as_ptr(), "AXDescription"))
        .unwrap_or_default();
    let mut tags = Vec::new();
    if ax_attr_bool(elem.as_ptr(), "AXSelected") == Some(true) {
        tags.push("selected");
    }
    if ax_attr_bool(elem.as_ptr(), "AXFocused") == Some(true) {
        tags.push("focused");
    }
    let kind = map_ax_role_to_kind(&role);
    let mut desc = if title.trim().is_empty() {
        kind.to_string()
    } else {
        format!("{} \"{}\"", kind, title.trim())
    };
    if !tags.is_empty() {
        desc.push_str(&format!(" [{}]", tags.join(",")));
    }
    Some(desc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_macos_ax_roles_to_standard_uia_kinds() {
        assert_eq!(map_ax_role_to_kind("AXButton"), "Button");
        assert_eq!(map_ax_role_to_kind("AXTextField"), "Edit");
        assert_eq!(map_ax_role_to_kind("AXCheckBox"), "CheckBox");
        assert_eq!(map_ax_role_to_kind("AXTab"), "TabItem");
        assert_eq!(map_ax_role_to_kind("AXWebArea"), "Document");
        assert_eq!(map_ax_role_to_kind("AXUnknown"), "Custom");
    }
}
