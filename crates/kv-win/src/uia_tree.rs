//! Cross-platform UIA two-pass traversal engine and capability helpers.
//!
//! Kept outside `#[cfg(windows)]` so both Linux CI and Windows CI verify frame budget
//! reservation, Document discovery, standard top-to-bottom DFS reading order, exact
//! `max_elements` / `max_depth` boundaries, truncation honesty, and `value_writable` /
//! `text_editable` capability semantics.

use kv_core::types::UiaElement;
use std::collections::HashSet;

pub const PASS1_MAX_DEPTH: usize = 20;
pub const PASS1_MAX_VISITED: usize = 1600;
pub const PASS2_MAX_VISITED: usize = 2800;
pub const PASS1_MAX_FRAME_ELEMENTS: usize = 200;

/// Compute the Pass 1 (window frame) element budget so Pass 2 (`Document` content) always
/// retains at least half of `max_elements` when `max_elements >= 2`, while capping crowded
/// window frames at `PASS1_MAX_FRAME_ELEMENTS` so deep pages keep most of the budget.
pub fn compute_frame_element_budget(max_elements: usize) -> usize {
    if max_elements <= 1 {
        return max_elements;
    }
    (max_elements / 2).min(PASS1_MAX_FRAME_ELEMENTS)
}

/// Whether a mapped UIA control `kind` should be inspected for snapshot inclusion.
pub fn is_inspectable_kind(kind: &str, include_text: bool) -> bool {
    if kind == "Other" {
        return false;
    }
    if !include_text
        && matches!(
            kind,
            "Text" | "ListItem" | "TreeItem" | "DataItem" | "HeaderItem"
        )
    {
        return false;
    }
    true
}

/// Compute honest `(value_writable, text_editable)` for a UIA control from explicit
/// `ValuePattern`, `RangeValuePattern`, `TextEditPattern`, and `TextPattern` (`IsReadOnly`)
/// capabilities. Any explicit read-only signal (`ValuePattern`, `RangeValuePattern`, or
/// `TextPattern`) vetoes both flags so conflicting patterns never produce a false writable state.
pub fn compute_uia_write_capabilities(
    kind: &str,
    enabled: bool,
    value_pattern_is_read_only: Option<bool>,
    range_value_pattern_is_read_only: Option<bool>,
    has_text_edit_pattern: bool,
    text_pattern_is_read_only: Option<bool>,
) -> (bool, bool) {
    if !enabled {
        return (false, false);
    }
    if matches!(value_pattern_is_read_only, Some(true))
        || matches!(range_value_pattern_is_read_only, Some(true))
        || matches!(text_pattern_is_read_only, Some(true))
    {
        return (false, false);
    }
    let value_writable = match kind {
        "Edit" => {
            matches!(value_pattern_is_read_only, Some(false))
                || matches!(range_value_pattern_is_read_only, Some(false))
        }
        "Document" | "ComboBox" | "Text" => matches!(value_pattern_is_read_only, Some(false)),
        _ => false,
    };
    let text_editable = kind == "Document"
        && (value_writable
            || has_text_edit_pattern
            || matches!(text_pattern_is_read_only, Some(false)));
    (value_writable, text_editable)
}

/// Whether a `Document` root element itself represents usable interactive/editable content
/// (even without child elements), as opposed to a childless non-editable placeholder container.
fn is_usable_document_root(el: &UiaElement) -> bool {
    el.enabled && !el.password && (el.value_writable || el.text_editable)
}

#[derive(Debug)]
pub struct WalkOutcome {
    pub elements: Vec<UiaElement>,
    pub truncated: bool,
}

/// Minimal abstraction over a UIA tree walker (real COM `IUIAutomationTreeWalker` on
/// Windows, or an in-memory mock tree in cross-platform unit tests).
pub trait UiaTreeSource {
    type Node: Clone;
    type ControlType: Copy;

    fn control_type(&mut self, node: &Self::Node) -> Self::ControlType;
    fn kind_for(&self, ct: Self::ControlType) -> &'static str;
    fn is_document(&self, ct: Self::ControlType) -> bool;
    fn has_children(&mut self, node: &Self::Node) -> bool;
    /// Enumerate direct children of `node` in top-to-bottom order. Returns
    /// `(children, interrupted_by_deadline)` so slow/wide providers never overrun the deadline.
    fn children(&mut self, node: &Self::Node) -> (Vec<Self::Node>, bool);
    fn inspect(
        &mut self,
        node: &Self::Node,
        ct: Self::ControlType,
        inside_doc: bool,
        shallow: bool,
        include_text: bool,
    ) -> Option<UiaElement>;
    fn on_keep(&mut self, _key: &str, _node: &Self::Node) {}
    fn is_expired(&mut self) -> bool;
}

/// Two-pass UIA tree walk:
/// - Pass 1 walks the shallow window frame (depth `<= PASS1_MAX_DEPTH.min(max_depth)`,
///   visited `<= PASS1_MAX_VISITED`) while reserving budget for Pass 2 `Document` content.
///   Once `frame_budget` is reached, Pass 1 stops inspecting additional frame controls but
///   continues walking so `Document` roots are still discovered.
/// - Pass 2 walks inside discovered `Document` roots in standard pre-order DFS (inspect on pop,
///   push children in reverse), strictly obeying `max_elements` and `max_depth`.
/// - If no usable Document content was emitted (pure native window or only offscreen empty
///   Document placeholders), deferred frame controls reclaim the reserved budget up to
///   `max_elements`.
pub fn walk_uia_tree<S: UiaTreeSource>(
    source: &mut S,
    root: S::Node,
    max_elements: usize,
    max_depth: usize,
    include_text: bool,
) -> WalkOutcome {
    let frame_budget = compute_frame_element_budget(max_elements);
    let pass1_max_depth = PASS1_MAX_DEPTH.min(max_depth);
    let mut seen: HashSet<String> = HashSet::new();
    let mut elements: Vec<UiaElement> = Vec::new();
    let mut doc_roots: Vec<(S::Node, usize)> = Vec::new();
    let mut overflow_frame: Vec<(S::Node, S::ControlType)> = Vec::new();
    let mut frame_collected = 0usize;
    let mut frame_budget_skipped = false;
    let mut doc_has_usable_content = false;
    let mut truncated = false;

    // Pass 1: Shallow window frame (bounded by PASS1_MAX_DEPTH.min(max_depth),
    // visited <= PASS1_MAX_VISITED, and deadline), deferring inside Document nodes.
    let mut stack: Vec<(S::Node, usize)> = vec![(root, 0)];
    let mut visited = 0usize;
    while let Some((node, depth)) = stack.pop() {
        visited += 1;
        #[allow(clippy::manual_is_multiple_of)]
        if visited > PASS1_MAX_VISITED
            || ((visited == 1 || visited % 8 == 0) && source.is_expired())
        {
            truncated = true;
            break;
        }
        let ct = source.control_type(&node);
        let is_doc = source.is_document(ct);
        let kind = source.kind_for(ct);

        if is_doc {
            if elements.len() < max_elements {
                if let Some(info) = source.inspect(&node, ct, false, true, include_text) {
                    if seen.insert(info.key.clone()) {
                        source.on_keep(&info.key, &node);
                        if is_usable_document_root(&info) {
                            doc_has_usable_content = true;
                        }
                        elements.push(info);
                    }
                }
            } else {
                truncated = true;
            }
            doc_roots.push((node, depth));
            continue;
        }

        if is_inspectable_kind(kind, include_text) {
            if frame_collected < frame_budget && elements.len() < max_elements {
                if let Some(info) = source.inspect(&node, ct, false, true, include_text) {
                    if seen.insert(info.key.clone()) {
                        source.on_keep(&info.key, &node);
                        elements.push(info);
                        frame_collected += 1;
                    }
                }
            } else {
                // Stop inspecting additional frame controls once frame_budget is hit,
                // without aborting Pass 1 so Document roots later in the frame are still found.
                // Retain deferred nodes until after Pass 2 in case no usable Document content
                // is emitted (pure native windows or hidden/empty Document placeholders).
                frame_budget_skipped = true;
                overflow_frame.push((node.clone(), ct));
            }
        }

        if depth >= pass1_max_depth {
            if source.has_children(&node) {
                truncated = true;
            }
            continue;
        }
        let (children, interrupted) = source.children(&node);
        if interrupted {
            truncated = true;
            break;
        }
        for ch in children.into_iter().rev() {
            stack.push((ch, depth + 1));
        }
    }

    // Pass 2: Deep pre-order DFS inside Document roots (inspect on pop for top-to-bottom order).
    let mut doc_stack: Vec<(S::Node, usize, bool)> = doc_roots
        .into_iter()
        .rev()
        .map(|(n, d)| (n, d, true))
        .collect();
    let mut doc_visited = 0usize;
    while let Some((node, depth, is_doc_root)) = doc_stack.pop() {
        doc_visited += 1;
        #[allow(clippy::manual_is_multiple_of)]
        if doc_visited > PASS2_MAX_VISITED
            || ((doc_visited == 1 || doc_visited % 8 == 0) && source.is_expired())
        {
            truncated = true;
            break;
        }

        if !is_doc_root {
            let ct = source.control_type(&node);
            let kind = source.kind_for(ct);
            if is_inspectable_kind(kind, include_text) {
                if elements.len() >= max_elements {
                    truncated = true;
                    break;
                }
                if let Some(info) = source.inspect(&node, ct, true, false, include_text) {
                    if seen.insert(info.key.clone()) {
                        source.on_keep(&info.key, &node);
                        if info.kind != "Document" || is_usable_document_root(&info) {
                            doc_has_usable_content = true;
                        }
                        elements.push(info);
                    }
                }
            }
        }

        if depth >= max_depth {
            if source.has_children(&node) {
                truncated = true;
            }
            continue;
        }

        if elements.len() >= max_elements {
            if source.has_children(&node)
                || doc_stack.iter().any(|(_, _, is_root)| !is_root)
            {
                truncated = true;
                break;
            }
            // Remaining entries on doc_stack are already-emitted Document roots; keep checking
            // whether any of them actually have skipped children instead of falsely setting
            // truncated on an exact-fit multi-Document leaf window.
            continue;
        }

        let (children, interrupted) = source.children(&node);
        if interrupted {
            truncated = true;
            break;
        }
        for ch in children.into_iter().rev() {
            doc_stack.push((ch, depth + 1, false));
        }
    }

    if !doc_has_usable_content {
        // Pure native window (or only empty/offscreen non-editable Document placeholders):
        // reclaim the reserved Pass 2 budget for deferred frame controls up to max_elements.
        let mut overflow_visited = 0usize;
        for (node, ct) in overflow_frame {
            if elements.len() >= max_elements {
                truncated = true;
                break;
            }
            overflow_visited += 1;
            #[allow(clippy::manual_is_multiple_of)]
            if (overflow_visited == 1 || overflow_visited % 8 == 0) && source.is_expired() {
                truncated = true;
                break;
            }
            if let Some(info) = source.inspect(&node, ct, false, true, include_text) {
                if seen.insert(info.key.clone()) {
                    source.on_keep(&info.key, &node);
                    elements.push(info);
                }
            }
        }
    } else if frame_budget_skipped {
        truncated = true;
    }

    WalkOutcome {
        elements,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum MockCt {
        Window,
        Pane,
        Group,
        Table,
        Document,
        Button,
        Edit,
        TabItem,
        Hyperlink,
        DataItem,
        Text,
    }

    impl MockCt {
        fn kind(self) -> &'static str {
            match self {
                Self::Window | Self::Pane | Self::Group | Self::Table => "Other",
                Self::Document => "Document",
                Self::Button => "Button",
                Self::Edit => "Edit",
                Self::TabItem => "TabItem",
                Self::Hyperlink => "Hyperlink",
                Self::DataItem => "DataItem",
                Self::Text => "Text",
            }
        }
    }

    #[derive(Debug, Clone)]
    struct MockNode {
        key: String,
        ct: MockCt,
        name: String,
        value: Option<String>,
        value_pattern_ro: Option<bool>,
        range_value_pattern_ro: Option<bool>,
        has_text_edit_pattern: bool,
        text_pattern_ro: Option<bool>,
        enabled: bool,
        offscreen: bool,
        password: bool,
        focused: bool,
        bounds: Option<[i32; 4]>,
        children: Vec<usize>,
    }

    impl MockNode {
        fn new(key: impl Into<String>, ct: MockCt, name: impl Into<String>) -> Self {
            Self {
                key: key.into(),
                ct,
                name: name.into(),
                value: None,
                value_pattern_ro: None,
                range_value_pattern_ro: None,
                has_text_edit_pattern: false,
                text_pattern_ro: None,
                enabled: true,
                offscreen: false,
                password: false,
                focused: false,
                bounds: Some([0, 0, 100, 30]),
                children: Vec::new(),
            }
        }
    }

    struct MockTree {
        nodes: Vec<MockNode>,
        control_type_calls: Vec<usize>,
        inspect_calls: usize,
        expire_after_checks: Option<usize>,
        expiry_checks: usize,
        interrupt_children_on: Option<usize>,
    }

    impl MockTree {
        fn new() -> Self {
            Self {
                nodes: Vec::new(),
                control_type_calls: Vec::new(),
                inspect_calls: 0,
                expire_after_checks: None,
                expiry_checks: 0,
                interrupt_children_on: None,
            }
        }

        fn add(&mut self, node: MockNode) -> usize {
            let id = self.nodes.len();
            self.nodes.push(node);
            self.control_type_calls.push(0);
            id
        }

        fn attach(&mut self, parent: usize, child: usize) {
            self.nodes[parent].children.push(child);
        }
    }

    impl UiaTreeSource for MockTree {
        type Node = usize;
        type ControlType = MockCt;

        fn control_type(&mut self, node: &Self::Node) -> Self::ControlType {
            self.control_type_calls[*node] += 1;
            self.nodes[*node].ct
        }

        fn kind_for(&self, ct: Self::ControlType) -> &'static str {
            ct.kind()
        }

        fn is_document(&self, ct: Self::ControlType) -> bool {
            ct == MockCt::Document
        }

        fn has_children(&mut self, node: &Self::Node) -> bool {
            !self.nodes[*node].children.is_empty()
        }

        fn children(&mut self, node: &Self::Node) -> (Vec<Self::Node>, bool) {
            if self.interrupt_children_on == Some(*node) {
                return (self.nodes[*node].children.iter().take(4).copied().collect(), true);
            }
            (self.nodes[*node].children.clone(), false)
        }

        fn inspect(
            &mut self,
            node: &Self::Node,
            ct: Self::ControlType,
            inside_doc: bool,
            shallow: bool,
            include_text: bool,
        ) -> Option<UiaElement> {
            self.inspect_calls += 1;
            let kind = ct.kind();
            if !is_inspectable_kind(kind, include_text) {
                return None;
            }
            let n = &self.nodes[*node];
            if n.offscreen {
                return None;
            }
            let (value_writable, text_editable) = compute_uia_write_capabilities(
                kind,
                n.enabled,
                n.value_pattern_ro,
                n.range_value_pattern_ro,
                n.has_text_edit_pattern,
                n.text_pattern_ro,
            );
            let value = if n.password { None } else { n.value.clone() };
            Some(UiaElement {
                key: n.key.clone(),
                kind: kind.to_string(),
                name: n.name.clone(),
                value,
                focused: n.focused,
                enabled: n.enabled,
                value_writable,
                text_editable,
                invoke_pattern: matches!(kind, "Button" | "Hyperlink"),
                select_pattern: kind == "TabItem",
                selected: false,
                password: n.password,
                inside_doc,
                shallow,
                bounds: n.bounds,
            })
        }

        fn is_expired(&mut self) -> bool {
            self.expiry_checks += 1;
            self.expire_after_checks
                .is_some_and(|limit| self.expiry_checks >= limit)
        }
    }

    #[test]
    fn frame_budget_reserves_at_least_half_for_document_content() {
        assert_eq!(compute_frame_element_budget(0), 0);
        assert_eq!(compute_frame_element_budget(1), 1);
        assert_eq!(compute_frame_element_budget(2), 1);
        assert_eq!(compute_frame_element_budget(32), 16);
        assert_eq!(compute_frame_element_budget(120), 60);
        assert_eq!(compute_frame_element_budget(360), 180);
        assert_eq!(compute_frame_element_budget(400), 200);
        assert_eq!(compute_frame_element_budget(700), 200);
        assert_eq!(compute_frame_element_budget(900), 200);
        for max_el in [32usize, 64, 120, 360, 700, 900] {
            assert!(
                compute_frame_element_budget(max_el) <= max_el / 2,
                "max_elements={max_el} must reserve at least half for Pass 2"
            );
        }
    }

    #[test]
    fn pass1_hitting_frame_budget_still_discovers_document_and_populates_content() {
        let mut tree = MockTree::new();
        let root = tree.add(MockNode::new("win", MockCt::Window, "Browser"));
        let bar = tree.add(MockNode::new("bar", MockCt::Pane, "Toolbar"));
        tree.attach(root, bar);
        let tab = tree.add(MockNode::new("tab0", MockCt::TabItem, "Home"));
        let addr = tree.add(MockNode {
            value_pattern_ro: Some(false),
            ..MockNode::new("addr", MockCt::Edit, "Address")
        });
        tree.attach(bar, tab);
        tree.attach(bar, addr);
        // 40 extra frame buttons exceed frame_budget (20 for max_elements=40)
        for i in 0..40 {
            let b = tree.add(MockNode::new(
                format!("fb_{i}"),
                MockCt::Button,
                format!("FrameBtn {i}"),
            ));
            tree.attach(bar, b);
        }
        // Document sits AFTER the overflowing frame subtree
        let doc_pane = tree.add(MockNode::new("doc_pane", MockCt::Pane, "Viewport"));
        tree.attach(root, doc_pane);
        let doc = tree.add(MockNode {
            value: Some("https://example.org".into()),
            value_pattern_ro: Some(true),
            ..MockNode::new("doc", MockCt::Document, "Example Page")
        });
        tree.attach(doc_pane, doc);
        for i in 0..12 {
            let link = tree.add(MockNode::new(
                format!("link_{i}"),
                MockCt::Hyperlink,
                format!("Link {i}"),
            ));
            tree.attach(doc, link);
        }

        let out = walk_uia_tree(&mut tree, root, 40, 20, false);
        assert!(out.truncated, "skipped frame controls must set truncated");
        assert!(out.elements.len() <= 40);

        let frame_count = out
            .elements
            .iter()
            .filter(|e| !e.inside_doc && e.kind != "Document")
            .count();
        let doc_root_el = out.elements.iter().find(|e| e.kind == "Document").unwrap();
        let inside_doc_links: Vec<&str> = out
            .elements
            .iter()
            .filter(|e| e.inside_doc && e.kind == "Hyperlink")
            .map(|e| e.key.as_str())
            .collect();

        assert_eq!(frame_count, 20, "Pass 1 must cap frame controls at frame_budget");
        assert!(!doc_root_el.value_writable, "read-only web Document must not be writable");
        assert!(!doc_root_el.text_editable, "read-only web Document must not be text_editable");
        assert_eq!(
            inside_doc_links.len(),
            12,
            "Pass 2 must still discover Document and populate all 12 page links"
        );
        assert_eq!(inside_doc_links[0], "link_0");
        assert_eq!(inside_doc_links[11], "link_11");
        assert!(
            tree.control_type_calls.iter().all(|&c| c <= 1),
            "expected <= 1 control_type call per node, got {:?}",
            tree.control_type_calls
        );
    }

    #[test]
    fn native_window_and_offscreen_leaf_document_reclaim_full_max_elements_budget() {
        let mut tree = MockTree::new();
        let root = tree.add(MockNode::new("win", MockCt::Window, "Native App"));
        for i in 0..30 {
            let b = tree.add(MockNode::new(
                format!("b_{i}"),
                MockCt::Button,
                format!("Btn {i}"),
            ));
            tree.attach(root, b);
        }

        let exact = walk_uia_tree(&mut tree, root, 40, 20, false);
        assert_eq!(exact.elements.len(), 30);
        assert!(!exact.truncated, "all 30 controls fit within max_elements=40");

        let capped = walk_uia_tree(&mut tree, root, 25, 20, false);
        assert_eq!(capped.elements.len(), 25);
        assert!(capped.truncated, "30 controls exceed max_elements=25");
        assert_eq!(capped.elements[0].key, "b_0");
        assert_eq!(capped.elements[24].key, "b_24");

        // Adding a hidden/offscreen empty Document must NOT forfeit native overflow reclaim
        let hidden_doc = tree.add(MockNode {
            offscreen: true,
            ..MockNode::new("hidden_doc", MockCt::Document, "Hidden")
        });
        tree.attach(root, hidden_doc);
        let with_hidden_doc = walk_uia_tree(&mut tree, root, 40, 20, false);
        assert_eq!(with_hidden_doc.elements.len(), 30);
        assert!(
            !with_hidden_doc.truncated,
            "offscreen empty Document must not prevent reclaiming native frame controls"
        );

        // Adding a visible, unnamed, non-editable, childless Document placeholder with no bounds
        // (and even a nested empty non-editable placeholder Document inside it) must ALSO allow
        // reclaiming deferred native frame controls
        let visible_placeholder = tree.add(MockNode {
            bounds: None,
            ..MockNode::new("placeholder_doc", MockCt::Document, "")
        });
        let nested_placeholder = tree.add(MockNode {
            bounds: None,
            ..MockNode::new("nested_placeholder_doc", MockCt::Document, "")
        });
        tree.attach(visible_placeholder, nested_placeholder);
        tree.attach(root, visible_placeholder);
        let with_placeholder = walk_uia_tree(&mut tree, root, 40, 20, false);
        assert_eq!(
            with_placeholder.elements.len(),
            32,
            "all 30 native buttons + 2 nested empty placeholders must fit within max_elements=40"
        );
        assert!(!with_placeholder.truncated);
    }

    #[test]
    fn wide_document_node_strictly_obeys_max_elements_and_marks_truncated() {
        let mut tree = MockTree::new();
        let root = tree.add(MockNode::new("win", MockCt::Window, "Wide Page"));
        let doc = tree.add(MockNode::new("doc", MockCt::Document, "Page"));
        tree.attach(root, doc);
        let list = tree.add(MockNode::new("list", MockCt::Group, "Items"));
        tree.attach(doc, list);
        for i in 0..300 {
            let link = tree.add(MockNode::new(
                format!("item_{i}"),
                MockCt::Hyperlink,
                format!("Item {i}"),
            ));
            tree.attach(list, link);
        }

        let out = walk_uia_tree(&mut tree, root, 50, 10, false);
        assert_eq!(out.elements.len(), 50, "must never overshoot max_elements");
        assert!(out.truncated);
        assert_eq!(out.elements[0].key, "doc");
        assert_eq!(out.elements[1].key, "item_0");
        assert_eq!(out.elements[49].key, "item_48");

        // Exact fit (1 Document + 300 links = 301) must NOT set truncated
        let exact = walk_uia_tree(&mut tree, root, 301, 10, false);
        assert_eq!(exact.elements.len(), 301);
        assert!(!exact.truncated);
    }

    #[test]
    fn multi_level_dfs_preserves_exact_top_to_bottom_reading_order() {
        let mut tree = MockTree::new();
        let root = tree.add(MockNode::new("win", MockCt::Window, "App"));
        let doc = tree.add(MockNode::new("doc", MockCt::Document, "Doc"));
        tree.attach(root, doc);

        let group_a = tree.add(MockNode::new("ga", MockCt::Group, "GroupA"));
        let table = tree.add(MockNode::new("tbl", MockCt::Table, "Table"));
        let di1 = tree.add(MockNode::new("di1", MockCt::DataItem, "Row 1"));
        let hl1 = tree.add(MockNode::new("hl1", MockCt::Hyperlink, "Link 1"));
        let di2 = tree.add(MockNode::new("di2", MockCt::DataItem, "Row 2"));
        let hl2 = tree.add(MockNode::new("hl2", MockCt::Hyperlink, "Link 2"));
        let group_b = tree.add(MockNode::new("gb", MockCt::Group, "GroupB"));
        let btn1 = tree.add(MockNode::new("btn1", MockCt::Button, "Next"));

        tree.attach(doc, group_a);
        tree.attach(group_a, table);
        tree.attach(table, di1);
        tree.attach(di1, hl1);
        tree.attach(table, di2);
        tree.attach(di2, hl2);
        tree.attach(doc, group_b);
        tree.attach(group_b, btn1);

        let out = walk_uia_tree(&mut tree, root, 100, 10, true);
        let keys: Vec<&str> = out.elements.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, vec!["doc", "di1", "hl1", "di2", "hl2", "btn1"]);
        assert!(!out.truncated);
    }

    #[test]
    fn exact_max_depth_honored_in_both_pass1_and_pass2() {
        // Native frame: Window(0) -> Pane(1) -> Button(2)
        let mut frame_tree = MockTree::new();
        let f_root = frame_tree.add(MockNode::new("win", MockCt::Window, "Win"));
        let f_pane = frame_tree.add(MockNode::new("pane", MockCt::Pane, "Pane"));
        let f_btn = frame_tree.add(MockNode::new("btn", MockCt::Button, "Save"));
        frame_tree.attach(f_root, f_pane);
        frame_tree.attach(f_pane, f_btn);

        // max_depth = 0: Window(0) has child Pane(1) -> skipped, truncated = true
        let d0 = walk_uia_tree(&mut frame_tree, f_root, 100, 0, false);
        assert!(d0.elements.is_empty());
        assert!(d0.truncated);

        // max_depth = 1: Pane(1) has child Button(2) -> Button(2) NOT inspected, truncated = true
        let d1 = walk_uia_tree(&mut frame_tree, f_root, 100, 1, false);
        assert!(d1.elements.is_empty());
        assert!(d1.truncated);

        // max_depth = 2: Button(2) is a leaf -> inspected, truncated = false
        let d2 = walk_uia_tree(&mut frame_tree, f_root, 100, 2, false);
        assert_eq!(d2.elements.len(), 1);
        assert_eq!(d2.elements[0].key, "btn");
        assert!(!d2.truncated);

        // Pass 2 Document chain: Window(0) -> Document(1) -> Group(2) -> DataItem(3) -> Hyperlink(4)
        let mut tree = MockTree::new();
        let root = tree.add(MockNode::new("win", MockCt::Window, "App"));
        let doc = tree.add(MockNode::new("doc", MockCt::Document, "Doc"));
        let grp = tree.add(MockNode::new("grp", MockCt::Group, "Group"));
        let di = tree.add(MockNode::new("di", MockCt::DataItem, "Cell"));
        let hl = tree.add(MockNode::new("hl", MockCt::Hyperlink, "Deep Link"));
        tree.attach(root, doc);
        tree.attach(doc, grp);
        tree.attach(grp, di);
        tree.attach(di, hl);

        let d3 = walk_uia_tree(&mut tree, root, 100, 3, true);
        let keys_d3: Vec<&str> = d3.elements.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys_d3, vec!["doc", "di"]);
        assert!(d3.truncated, "skipped Hyperlink at depth 4 must set truncated");

        let d4 = walk_uia_tree(&mut tree, root, 100, 4, true);
        let keys_d4: Vec<&str> = d4.elements.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys_d4, vec!["doc", "di", "hl"]);
        assert!(!d4.truncated, "leaf at exact max_depth must not mark truncated");
    }

    #[test]
    fn exact_fit_multiple_leaf_documents_do_not_falsely_report_truncated() {
        let mut tree = MockTree::new();
        let root = tree.add(MockNode::new("win", MockCt::Window, "Split Editor"));
        let doc1 = tree.add(MockNode::new("doc1", MockCt::Document, "Left"));
        let doc2 = tree.add(MockNode::new("doc2", MockCt::Document, "Right"));
        tree.attach(root, doc1);
        tree.attach(root, doc2);

        let exact = walk_uia_tree(&mut tree, root, 2, 10, false);
        let keys: Vec<&str> = exact.elements.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, vec!["doc1", "doc2"]);
        assert!(
            !exact.truncated,
            "two leaf Documents fitting exactly in max_elements=2 must not set truncated"
        );

        // Once doc2 actually has a child, max_elements=2 MUST mark truncated = true
        let link = tree.add(MockNode::new("l1", MockCt::Hyperlink, "Child"));
        tree.attach(doc2, link);
        let with_child = walk_uia_tree(&mut tree, root, 2, 10, false);
        assert_eq!(with_child.elements.len(), 2);
        assert!(with_child.truncated);
    }

    #[test]
    fn pass1_depth_20_marks_truncated_only_when_children_exist() {
        let mut tree = MockTree::new();
        let root = tree.add(MockNode::new("n0", MockCt::Window, "Root"));
        let mut prev = root;
        for d in 1..=PASS1_MAX_DEPTH {
            let ct = if d == PASS1_MAX_DEPTH {
                MockCt::Button
            } else {
                MockCt::Pane
            };
            let n = tree.add(MockNode::new(format!("n{d}"), ct, format!("Node {d}")));
            tree.attach(prev, n);
            prev = n;
        }

        let leaf_out = walk_uia_tree(&mut tree, root, 100, 40, false);
        assert_eq!(leaf_out.elements.len(), 1);
        assert!(!leaf_out.truncated);

        let deep = tree.add(MockNode::new("n21", MockCt::Button, "Too Deep"));
        tree.attach(prev, deep);
        let clipped_out = walk_uia_tree(&mut tree, root, 100, 40, false);
        assert_eq!(clipped_out.elements.len(), 1);
        assert!(clipped_out.truncated);
    }

    #[test]
    fn honest_document_capabilities_and_offscreen_password_filtering() {
        // Unified write capabilities: explicit read-only vetoes conflicting writable patterns
        assert_eq!(
            compute_uia_write_capabilities("Document", true, None, None, false, None),
            (false, false)
        );
        assert_eq!(
            compute_uia_write_capabilities("Document", true, Some(true), None, true, Some(false)),
            (false, false)
        );
        assert_eq!(
            compute_uia_write_capabilities("Document", true, Some(false), None, false, Some(true)),
            (false, false),
            "read-only TextPattern must veto conflicting writable ValuePattern on Document"
        );
        assert_eq!(
            compute_uia_write_capabilities("Document", true, None, None, true, Some(true)),
            (false, false)
        );
        assert_eq!(
            compute_uia_write_capabilities("Document", true, Some(false), None, false, None),
            (true, true)
        );
        assert_eq!(
            compute_uia_write_capabilities("Document", true, None, None, true, None),
            (false, true)
        );
        assert_eq!(
            compute_uia_write_capabilities("Document", true, None, None, false, Some(false)),
            (false, true)
        );
        assert_eq!(
            compute_uia_write_capabilities("Document", false, Some(false), None, true, Some(false)),
            (false, false)
        );

        // Numeric Edit with writable RangeValuePattern (no ValuePattern) is recognized as writable;
        // read-only RangeValuePattern vetoes writability
        assert_eq!(
            compute_uia_write_capabilities("Edit", true, None, Some(false), false, None),
            (true, false)
        );
        assert_eq!(
            compute_uia_write_capabilities("Edit", true, None, Some(true), false, None),
            (false, false)
        );
        assert_eq!(
            compute_uia_write_capabilities("Edit", true, Some(false), Some(true), false, None),
            (false, false)
        );
        assert_eq!(
            compute_uia_write_capabilities("Edit", true, Some(false), None, false, None),
            (true, false)
        );
        assert_eq!(
            compute_uia_write_capabilities("Edit", true, Some(true), None, false, None),
            (false, false)
        );
        assert_eq!(
            compute_uia_write_capabilities("Edit", true, None, None, false, None),
            (false, false)
        );
        assert_eq!(
            compute_uia_write_capabilities("Button", true, Some(false), None, false, None),
            (false, false)
        );

        let mut tree = MockTree::new();
        let root = tree.add(MockNode::new("win", MockCt::Window, "Login"));
        let doc = tree.add(MockNode::new("doc", MockCt::Document, "Page"));
        tree.attach(root, doc);

        let offscreen_btn = tree.add(MockNode {
            offscreen: true,
            ..MockNode::new("off", MockCt::Button, "Hidden")
        });
        let pwd = tree.add(MockNode {
            value: Some("super-secret".into()),
            value_pattern_ro: Some(false),
            password: true,
            ..MockNode::new("pwd", MockCt::Edit, "Password")
        });
        let visible_btn = tree.add(MockNode::new("ok", MockCt::Button, "Sign in"));
        let label = tree.add(MockNode::new("lbl", MockCt::Text, "Enter password"));
        tree.attach(doc, offscreen_btn);
        tree.attach(doc, pwd);
        tree.attach(doc, label);
        tree.attach(doc, visible_btn);

        let out = walk_uia_tree(&mut tree, root, 40, 10, false);
        assert!(!out.elements.iter().any(|e| e.key == "off"), "offscreen must be excluded");
        assert!(!out.elements.iter().any(|e| e.key == "lbl"), "Text must be skipped when include_text=false");
        let doc_el = out.elements.iter().find(|e| e.key == "doc").unwrap();
        assert!(!doc_el.value_writable, "Document without ValuePattern must not be writable");
        assert!(!doc_el.text_editable, "read-only Document without editing pattern must not be text_editable");
        let pwd_el = out.elements.iter().find(|e| e.key == "pwd").unwrap();
        assert!(pwd_el.password);
        assert_eq!(pwd_el.value, None, "password value must never be exposed");
        assert!(out.elements.iter().any(|e| e.key == "ok"));

        let out_text = walk_uia_tree(&mut tree, root, 40, 10, true);
        assert!(out_text.elements.iter().any(|e| e.key == "lbl"), "Text must be included when include_text=true");
    }

    #[test]
    fn deadline_expiry_on_first_visit_and_sibling_enumeration_sets_truncated() {
        // Immediate expiration on visit 1 stops before inspecting any node
        let mut tree = MockTree::new();
        tree.expire_after_checks = Some(1);
        let root = tree.add(MockNode::new("win", MockCt::Window, "Slow"));
        for i in 0..16 {
            let b = tree.add(MockNode::new(format!("b{i}"), MockCt::Button, format!("B{i}")));
            tree.attach(root, b);
        }
        let out = walk_uia_tree(&mut tree, root, 100, 10, false);
        assert!(out.truncated);
        assert!(out.elements.is_empty());

        // Deadline interrupted during sibling enumeration also marks truncated
        let mut tree2 = MockTree::new();
        let r2 = tree2.add(MockNode::new("win", MockCt::Window, "WideSlow"));
        for i in 0..16 {
            let b = tree2.add(MockNode::new(format!("b{i}"), MockCt::Button, format!("B{i}")));
            tree2.attach(r2, b);
        }
        tree2.interrupt_children_on = Some(r2);
        let out2 = walk_uia_tree(&mut tree2, r2, 100, 10, false);
        assert!(out2.truncated);
        assert!(out2.elements.is_empty());
    }
}
