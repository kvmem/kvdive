#![cfg(target_os = "linux")]

use crate::input_linux::{click_abs_x11, paste_text_sync, send_keys_sync};
use crate::windows_linux::{focus_window_x11, parse_window_id, with_x11};
use anyhow::{anyhow, Result};
use kv_core::types::{UiaElement, UiaTreeSnapshot, WindowInfo};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

const ATSPI_WORKER_PY: &str = r#"
import json, os, sys, time
try:
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi
    if hasattr(Atspi, "set_timeout"):
        Atspi.set_timeout(150, 300)
    ATSPI_OK = True
except Exception as e:
    ATSPI_OK = False
    ATSPI_ERR = str(e)

ROLE_MAP = {
    "push button": "Button",
    "toggle button": "Button",
    "spin button": "Edit",
    "slider": "Slider",
    "text": "Edit",
    "entry": "Edit",
    "password text": "Edit",
    "page tab": "TabItem",
    "link": "Hyperlink",
    "menu item": "MenuItem",
    "check menu item": "MenuItem",
    "radio menu item": "MenuItem",
    "menu": "MenuItem",
    "check box": "CheckBox",
    "radio button": "RadioButton",
    "combo box": "ComboBox",
    "list item": "ListItem",
    "tree item": "TreeItem",
    "table cell": "DataItem",
    "document web": "Document",
    "document frame": "Document",
    "document text": "Document",
    "label": "Text",
    "static": "Text",
    "heading": "Text",
    "paragraph": "Text",
    "panel": "Pane",
    "scroll pane": "Pane",
    "frame": "Window",
    "dialog": "Window",
    "alert": "Window",
}

INTERACTIVE = {
    "Button", "Edit", "Slider", "TabItem", "Hyperlink", "MenuItem",
    "CheckBox", "RadioButton", "ComboBox", "ListItem", "TreeItem", "DataItem",
}

def safe(fn, default=None):
    try:
        return fn()
    except Exception:
        return default

APP_BY_PID = {}
LAST_ROOT = None

def _win_states(win):
    st = safe(win.get_state_set)
    if not st:
        return True, False, False
    return (
        bool(st.contains(Atspi.StateType.SHOWING)),
        bool(st.contains(Atspi.StateType.ACTIVE)),
        bool(st.contains(Atspi.StateType.MODAL)),
    )

def _best_window_in_app(app, title_l, pid_match):
    best = None
    best_score = -1
    n = safe(app.get_child_count, 0) or 0
    for j in range(n):
        win = safe(lambda j=j: app.get_child_at_index(j))
        if not win:
            continue
        wname = (safe(win.get_name, "") or "").strip()
        wname_l = wname.lower()
        title_pts = 0
        if title_l and wname_l == title_l:
            title_pts = 60
        elif title_l and (title_l in wname_l or wname_l in title_l) and wname_l:
            title_pts = 30
        if not pid_match and title_pts == 0:
            continue
        role = (safe(win.get_role_name, "") or "").lower()
        showing, active, modal = _win_states(win)
        is_dialog = role in ("dialog", "alert")
        score = (100 if pid_match else 0) + title_pts
        if showing:
            score += 10
        if active:
            score += 20
        # Active/modal confirmation dialogs (e.g. GTK3 GtkMessageDialog role="alert")
        # block the parent frame and often carry an empty X11 title; prioritize them so
        # their action buttons surface immediately instead of the blocked parent window.
        if pid_match and is_dialog and showing:
            if modal and active:
                score += 100
            elif modal:
                score += 75
            elif not title_l and active:
                score += 70
        if score > best_score:
            best_score = score
            best = win
    return best, best_score

def find_root_frame(pid, title):
    global LAST_ROOT
    title_l = (title or "").strip().lower()
    now = time.monotonic()
    # Fast cache hit for consecutive read -> invoke/set_value/click on the same window,
    # invalidated immediately whenever the app's top-level window count changes (e.g. a modal
    # dialog opened or closed).
    if LAST_ROOT is not None:
        c_pid, c_title, c_win, c_app, c_app_n, c_ts = LAST_ROOT
        if c_pid == pid and c_title == title_l and (now - c_ts) <= 1.5:
            same_app_n = (c_app is None) or (safe(c_app.get_child_count, -1) == c_app_n)
            if same_app_n and safe(c_win.get_child_count, None) is not None:
                return c_win
        LAST_ROOT = None

    # Fast PID cache hit without enumerating unrelated desktop apps
    if pid and pid in APP_BY_PID:
        cached_app = APP_BY_PID[pid]
        if (safe(cached_app.get_process_id, 0) or 0) == pid:
            win, sc = _best_window_in_app(cached_app, title_l, True)
            if win is not None and sc > 0:
                LAST_ROOT = (pid, title_l, win, cached_app, safe(cached_app.get_child_count, 0) or 0, now)
                return win
        APP_BY_PID.pop(pid, None)

    desk = Atspi.get_desktop(0)
    if not desk:
        return None
    count = safe(desk.get_child_count, 0) or 0
    # Pass 1 (PID-first, reverse order so newly opened/active user apps match immediately
    # without calling get_child_count() on unrelated or busy background desktop processes).
    apps = []
    if pid:
        for i in range(count - 1, -1, -1):
            app = safe(lambda i=i: desk.get_child_at_index(i))
            if not app:
                continue
            apid = safe(app.get_process_id, 0) or 0
            if apid == pid:
                APP_BY_PID[pid] = app
                win, sc = _best_window_in_app(app, title_l, True)
                if win is not None and sc > 0:
                    LAST_ROOT = (pid, title_l, win, app, safe(app.get_child_count, 0) or 0, now)
                    return win
            else:
                apps.append(app)
    else:
        for i in range(count - 1, -1, -1):
            app = safe(lambda i=i: desk.get_child_at_index(i))
            if app:
                apps.append(app)

    # Pass 2: Title fallback only if PID pass found no matching frame
    best = None
    best_app = None
    best_score = -1
    for app in apps:
        win, sc = _best_window_in_app(app, title_l, False)
        if sc > best_score:
            best_score = sc
            best = win
            best_app = app
            if sc >= 60:
                break
    if best is not None and best_score > 0:
        LAST_ROOT = (pid, title_l, best, best_app, safe(best_app.get_child_count, 0) or 0 if best_app else 0, now)
        return best
    return None

def node_bounds(acc):
    comp = safe(acc.get_component_iface)
    if not comp:
        return None
    ext = safe(lambda: comp.get_extents(Atspi.CoordType.SCREEN))
    if not ext or ext.width <= 0 or ext.height <= 0:
        return None
    return [int(ext.x), int(ext.y), int(ext.x + ext.width), int(ext.y + ext.height)]

def walk_tree(root, max_elements, max_depth, include_text):
    elements = []
    truncated = False
    stack = [(root, "", 0, False, "")]
    while stack:
        acc, key, depth, in_doc, parent_label = stack.pop()
        if len(elements) >= max_elements:
            truncated = True
            break
        if depth > 0:
            st = safe(acc.get_state_set)
            visible = bool(st and st.contains(Atspi.StateType.SHOWING)) if st else True
            if not visible:
                continue
        else:
            st = None
        role_raw = (safe(acc.get_role_name, "") or "").lower()
        kind = ROLE_MAP.get(role_raw, "Group")
        next_in_doc = in_doc or (kind == "Document")
        next_parent_label = parent_label
        if depth > 0:
            is_interactive = kind in INTERACTIVE
            is_text = include_text and kind == "Text"
            name = (safe(acc.get_name, "") or "").strip()
            if not name and (is_interactive or is_text):
                name = (safe(acc.get_description, "") or "").strip()
            editable = bool(st and st.contains(Atspi.StateType.EDITABLE)) if st else False
            enabled = bool(st and st.contains(Atspi.StateType.ENABLED)) if st else True
            read_only_state = getattr(Atspi.StateType, "READ_ONLY", None)
            read_only = bool(
                st and read_only_state is not None and st.contains(read_only_state)
            ) if st else False
            if is_text and not name:
                txt = safe(acc.get_text_iface)
                if txt:
                    cc = safe(txt.get_character_count, 0) or 0
                    if cc > 0:
                        name = (safe(lambda: txt.get_text(0, min(cc, 160))) or "").strip()
            # Skip duplicate static Text children repeating an enclosing interactive label
            # BEFORE making expensive action/bounds D-Bus round-trips.
            dup_text = (
                kind == "Text"
                and bool(parent_label)
                and bool(name)
                and (name == parent_label or name in parent_label)
            )
            n_act = 0
            if not dup_text and (is_interactive or bool(name)):
                act = safe(acc.get_action_iface)
                n_act = (safe(act.get_n_actions, 0) or 0) if act else 0
            is_editable_doc = (kind == "Document" and enabled and editable and not read_only)
            is_doc = (kind == "Document" and (not in_doc or is_editable_doc))
            keep_prelim = (
                not dup_text
                and (
                    is_interactive
                    or is_doc
                    or (n_act > 0 and bool(name))
                    or (is_text and bool(name))
                )
            )
            if keep_prelim:
                bounds = node_bounds(acc)
                if bounds is not None:
                    focused = bool(st and st.contains(Atspi.StateType.FOCUSED)) if st else False
                    selected = bool(
                        st and (
                            st.contains(Atspi.StateType.SELECTED)
                            or st.contains(Atspi.StateType.CHECKED)
                        )
                    ) if st else False
                    password = (role_raw == "password text")
                    val = None
                    has_value_iface = False
                    has_editable_text_iface = False
                    if kind in ("Edit", "Slider") or editable:
                        if not password:
                            txt = safe(acc.get_text_iface)
                            if txt:
                                cc = safe(txt.get_character_count, 0) or 0
                                if cc > 0:
                                    val = safe(lambda: txt.get_text(0, min(cc, 240)))
                        if kind == "Edit" and not editable and not read_only and enabled:
                            has_editable_text_iface = safe(acc.get_editable_text_iface) is not None
                        if not password and kind in ("Edit", "Slider"):
                            vif = safe(acc.get_value_iface)
                            if vif is not None:
                                has_value_iface = True
                                if val is None or role_raw in ("spin button", "slider"):
                                    cv = safe(vif.get_current_value)
                                    if cv is not None:
                                        val = f"{cv:g}"
                    non_input_actionable = kind in (
                        "Button",
                        "Hyperlink",
                        "MenuItem",
                        "TabItem",
                        "CheckBox",
                        "RadioButton",
                        "ListItem",
                        "TreeItem",
                    )
                    value_writable = (
                        enabled
                        and not read_only
                        and not non_input_actionable
                        and (editable or has_editable_text_iface or has_value_iface)
                    )
                    text_editable = is_editable_doc
                    elements.append({
                        "key": key,
                        "kind": kind,
                        "name": name[:160],
                        "value": val,
                        "focused": focused,
                        "enabled": enabled,
                        "value_writable": value_writable,
                        "text_editable": text_editable,
                        "invoke_pattern": n_act > 0,
                        "select_pattern": (kind == "TabItem" or kind == "ListItem" or kind == "TreeItem"),
                        "selected": selected,
                        "password": password,
                        "inside_doc": in_doc,
                        "shallow": depth <= 6,
                        "bounds": bounds,
                    })
                    if is_interactive and name:
                        next_parent_label = name
        n = safe(acc.get_child_count, 0) or 0
        if depth < max_depth:
            if n > 160:
                truncated = True
            cap = min(n, 160)
            for idx in range(cap - 1, -1, -1):
                ch = safe(lambda idx=idx: acc.get_child_at_index(idx))
                if ch is not None:
                    ckey = f"{key}/{idx}" if key else str(idx)
                    stack.append((ch, ckey, depth + 1, next_in_doc, next_parent_label))
        elif n > 0:
            truncated = True
    return elements, truncated

def resolve_key(root, key):
    cur = root
    for part in key.split("/"):
        if not part:
            continue
        idx = int(part)
        cur = safe(lambda: cur.get_child_at_index(idx))
        if cur is None:
            return None
    return cur

def center_of(acc):
    b = node_bounds(acc)
    if not b:
        return None
    return [(b[0] + b[2]) // 2, (b[1] + b[3]) // 2]

def extract_folder_path(root, title):
    home = os.path.expanduser("~")
    home_base = os.path.basename(home.rstrip("/"))
    home_aliases = {"主文件夹", "主目录", "home", home_base.lower()}
    root_aliases = {"计算机", "文件系统", "computer", "filesystem", "/"}

    tokens = []
    entries = []
    stack = [(root, 0)]
    visited = 0
    while stack and visited < 450:
        acc, depth = stack.pop()
        visited += 1
        role = (safe(acc.get_role_name, "") or "").lower()
        if depth > 0 and role not in ("push button", "toggle button", "label"):
            st = safe(acc.get_state_set)
            if st and not st.contains(Atspi.StateType.SHOWING):
                continue
        name = (safe(acc.get_name, "") or "").strip()
        if role == "panel" and name in ("内容视图", "Content View", "Canvas"):
            continue
        if role in ("table cell", "list item", "tree item", "menu", "menu item"):
            continue
        if role in ("entry", "text"):
            txt = safe(acc.get_text_iface)
            if txt:
                cc = safe(txt.get_character_count, 0) or 0
                if 0 < cc <= 512:
                    val = (safe(lambda: txt.get_text(0, cc)) or "").strip()
                    if val.startswith("/") or val.startswith("~/"):
                        entries.append(val)
        elif role in ("push button", "toggle button") and name:
            tokens.append(("btn", name))
        elif role == "label" and name == "/":
            tokens.append(("sep", "/"))
        if depth < 16:
            n = safe(acc.get_child_count, 0) or 0
            for idx in range(min(n, 40) - 1, -1, -1):
                ch = safe(lambda idx=idx: acc.get_child_at_index(idx))
                if ch is not None:
                    stack.append((ch, depth + 1))

    for raw in entries:
        cand = os.path.expanduser(raw)
        if os.path.isdir(cand):
            return cand

    # Reconstruct breadcrumb sequences like: btn('主文件夹'), sep('/'), btn('a'), sep('/'), btn('b')
    runs = []
    cur = []
    for i, (kind, val) in enumerate(tokens):
        if kind == "sep":
            if not cur and i > 0 and tokens[i - 1][0] == "btn":
                cur.append(tokens[i - 1][1])
            continue
        if cur:
            if i > 0 and tokens[i - 1][0] == "sep":
                cur.append(val)
            else:
                runs.append(cur)
                cur = []
    if cur:
        runs.append(cur)

    best = None
    title_t = (title or "").strip()
    for segs in runs:
        if not segs:
            continue
        first_l = segs[0].lower()
        if first_l in home_aliases:
            cand = os.path.join(home, *segs[1:]) if len(segs) > 1 else home
        elif first_l in root_aliases:
            cand = os.path.join("/", *segs[1:]) if len(segs) > 1 else "/"
        elif segs[0].startswith("/"):
            cand = os.path.join(*segs)
        else:
            cand = os.path.join(home, *segs)
        if os.path.isdir(cand):
            if title_t and os.path.basename(cand.rstrip("/")) == title_t:
                return cand
            best = best or cand
    return best

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
        if not ATSPI_OK:
            print(json.dumps({"ok": False, "error": ATSPI_ERR}), flush=True)
            continue
        op = req.get("op")
        root = find_root_frame(req.get("pid", 0), req.get("title", ""))
        if op == "read":
            if not root:
                print(json.dumps({"ok": True, "elements": [], "truncated": False}), flush=True)
            else:
                els, trunc = walk_tree(
                    root,
                    int(req.get("max_elements", 400)),
                    int(req.get("max_depth", 16)),
                    bool(req.get("include_text", False)),
                )
                print(json.dumps({"ok": True, "elements": els, "truncated": trunc}), flush=True)
        elif op == "folder_path":
            if not root:
                print(json.dumps({"ok": True, "folder": None}), flush=True)
            else:
                folder = extract_folder_path(root, req.get("title", ""))
                print(json.dumps({"ok": True, "folder": folder}), flush=True)
        elif op in ("invoke", "set_value", "click"):
            if not root:
                print(json.dumps({"ok": False, "error": "window-not-found"}), flush=True)
                continue
            acc = resolve_key(root, req.get("key", ""))
            if not acc:
                print(json.dumps({"ok": False, "error": "element-not-found"}), flush=True)
                continue
            ctr = center_of(acc)
            if op == "click":
                print(json.dumps({"ok": True, "done": False, "center": ctr}), flush=True)
            elif op == "invoke":
                done = False
                role_now = (safe(acc.get_role_name, "") or "").lower()
                # Qt/GTK radio buttons toggled solely via AT-SPI2 Action::do_action(0) can flip
                # their checked indicator without firing toolkit clicked() handlers (e.g.
                # view-switching dialogs); prefer a genuine X11 click at center when available.
                if role_now == "radio button" and ctr is not None:
                    print(json.dumps({"ok": True, "done": False, "center": ctr}), flush=True)
                    continue
                if req.get("select_only") or role_now == "page tab":
                    parent = safe(acc.get_parent)
                    sel = safe(parent.get_selection_iface) if parent else None
                    idx = safe(acc.get_index_in_parent, -1)
                    if sel is not None and idx is not None and idx >= 0:
                        done = bool(safe(lambda: sel.select_child(idx), False))
                if not done:
                    act = safe(acc.get_action_iface)
                    if act and (safe(act.get_n_actions, 0) or 0) > 0:
                        done = bool(safe(lambda: act.do_action(0), False))
                print(json.dumps({"ok": True, "done": done, "center": ctr}), flush=True)
            elif op == "set_value":
                done = False
                role_now = (safe(acc.get_role_name, "") or "").lower()
                raw_txt = str(req.get("text", ""))
                # For spinbuttons/sliders (e.g., GTK SpinScale), commit via AT-SPI2 Value interface
                # so the underlying toolkit Adjustment updates immediately rather than leaving
                # uncommitted text in the entry buffer.
                if role_now in ("spin button", "slider"):
                    vif = safe(acc.get_value_iface)
                    if vif is not None:
                        try:
                            num = float(raw_txt.strip())
                            done = bool(safe(lambda: vif.set_current_value(num), False))
                        except Exception:
                            pass
                if not done:
                    target_ed = acc
                    ed = safe(acc.get_editable_text_iface)
                    if ed is None and role_now == "combo box":
                        nc = safe(acc.get_child_count, 0) or 0
                        for ci in range(min(nc, 8)):
                            ch = safe(lambda ci=ci: acc.get_child_at_index(ci))
                            if ch is not None and safe(ch.get_editable_text_iface) is not None:
                                target_ed = ch
                                ed = safe(ch.get_editable_text_iface)
                                break
                    if ed is not None:
                        comp = safe(target_ed.get_component_iface)
                        if comp is not None:
                            safe(comp.grab_focus)
                        done = bool(safe(lambda: ed.set_text_contents(raw_txt), False))
                        if done and comp is not None:
                            safe(comp.grab_focus)
                combo_readonly = False
                if not done and role_now == "combo box":
                    # Read-only dropdowns (HTML <select>, GTK/Qt ComboBox) expose option items
                    # as child menu/list items instead of EditableText. Select a matching option
                    # directly via AT-SPI2 Selection / Action before falling back to keystrokes.
                    want_l = raw_txt.strip().lower()
                    exact_hit = None
                    prefix_hits = []
                    if want_l:
                        q = [(acc, 0)]
                        visited = 0
                        while q and visited < 96:
                            node, depth = q.pop(0)
                            visited += 1
                            if depth >= 3:
                                continue
                            nc = safe(node.get_child_count, 0) or 0
                            for ci in range(min(nc, 64)):
                                ch = safe(lambda node=node, ci=ci: node.get_child_at_index(ci))
                                if ch is None:
                                    continue
                                ch_role = (safe(ch.get_role_name, "") or "").lower()
                                ch_name = (safe(ch.get_name, "") or "").strip()
                                ch_l = ch_name.lower()
                                if ch_role in ("menu item", "list item", "radio menu item", "check menu item"):
                                    if ch_l == want_l:
                                        exact_hit = (node, ci, ch)
                                        break
                                    elif ch_l.startswith(want_l):
                                        prefix_hits.append((node, ci, ch))
                                q.append((ch, depth + 1))
                            if exact_hit is not None:
                                break
                    chosen = exact_hit if exact_hit is not None else (prefix_hits[0] if len(prefix_hits) == 1 else None)
                    if chosen is not None:
                        p_node, p_idx, item = chosen
                        sel = safe(p_node.get_selection_iface)
                        if sel is not None:
                            done = bool(safe(lambda: sel.select_child(p_idx), False))
                        if not done:
                            act = safe(item.get_action_iface)
                            if act and (safe(act.get_n_actions, 0) or 0) > 0:
                                done = bool(safe(lambda: act.do_action(0), False))
                    if not done:
                        combo_readonly = True
                        b = node_bounds(acc)
                        if b:
                            w = max(1, b[2] - b[0])
                            ctr = [b[0] + min(max(w // 3, 12), min(48, w - 1)), (b[1] + b[3]) // 2]
                print(json.dumps({"ok": True, "done": done, "center": ctr, "combo_readonly": combo_readonly}), flush=True)
        else:
            print(json.dumps({"ok": False, "error": "unknown-op"}), flush=True)
    except Exception as e:
        print(json.dumps({"ok": False, "error": str(e)}), flush=True)
"#;

struct WorkerProc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl WorkerProc {
    fn spawn() -> Result<Self> {
        let mut child = Command::new("python3")
            .args(["-u", "-c", ATSPI_WORKER_PY])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| anyhow!("Failed to spawn AT-SPI2 worker: {}", e))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("No worker stdin"))?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("No worker stdout"))?,
        );
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    fn request(&mut self, payload: &Value) -> Result<Value> {
        writeln!(self.stdin, "{}", payload)?;
        self.stdin.flush()?;
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line)?;
        if n == 0 {
            return Err(anyhow!("AT-SPI2 worker exited"));
        }
        Ok(serde_json::from_str(&line)?)
    }
}

impl Drop for WorkerProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct A11yWorker {
    inner: Mutex<Option<WorkerProc>>,
}

impl A11yWorker {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    fn call(&self, payload: Value) -> Result<Value> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(WorkerProc::spawn()?);
        }
        let res = match guard.as_mut() {
            Some(worker) => worker.request(&payload),
            None => Err(anyhow!("AT-SPI2 worker unavailable")),
        };
        if res.is_err() {
            *guard = None;
            if let Ok(mut w) = WorkerProc::spawn() {
                let retry = w.request(&payload);
                if retry.is_ok() {
                    *guard = Some(w);
                }
                return retry;
            }
        }
        res
    }

    pub fn read_tree_sync(
        &self,
        target: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
        include_text: bool,
    ) -> Result<UiaTreeSnapshot> {
        let bounds = target.bounds.clone().unwrap_or_default();
        let resp = match self.call(json!({
            "op": "read",
            "pid": target.pid,
            "title": target.title,
            "max_elements": max_elements,
            "max_depth": max_depth,
            "include_text": include_text,
        })) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("AT-SPI2 unavailable ({}), returning empty tree", e);
                return Ok(UiaTreeSnapshot {
                    window_id: target.id.clone(),
                    title: target.title.clone(),
                    bounds,
                    elements: Vec::new(),
                    truncated: false,
                });
            }
        };
        let elements: Vec<UiaElement> = resp
            .get("elements")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let truncated = resp
            .get("truncated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Ok(UiaTreeSnapshot {
            window_id: target.id.clone(),
            title: target.title.clone(),
            bounds,
            elements,
            truncated,
        })
    }

    pub fn read_file_manager_folder_sync(&self, target: &WindowInfo) -> Option<String> {
        let resp = self
            .call(json!({
                "op": "folder_path",
                "pid": target.pid,
                "title": target.title,
            }))
            .ok()?;
        resp.get("folder")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
    }

    fn click_center(&self, target: &WindowInfo, center: Option<[i32; 2]>) -> bool {
        let Some([cx, cy]) = center else {
            return false;
        };
        with_x11(|conn, _sn, root, _sw, _sh, atoms| {
            if let Some(win) = parse_window_id(&target.id) {
                let _ = focus_window_x11(conn, atoms, root, win);
            }
            Ok(click_abs_x11(conn, root, cx, cy).is_ok())
        })
        .unwrap_or(false)
    }

    pub fn invoke_sync(&self, target: &WindowInfo, key: &str, select_only: bool) -> Result<bool> {
        let resp = self.call(json!({
            "op": "invoke",
            "pid": target.pid,
            "title": target.title,
            "key": key,
            "select_only": select_only,
        }))?;
        if resp.get("done").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Ok(true);
        }
        let center = parse_center(&resp);
        Ok(self.click_center(target, center))
    }

    pub fn set_value_sync(&self, target: &WindowInfo, key: &str, text: &str) -> Result<bool> {
        let resp = self.call(json!({
            "op": "set_value",
            "pid": target.pid,
            "title": target.title,
            "key": key,
            "text": text,
        }))?;
        if resp.get("done").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Ok(true);
        }
        let center = parse_center(&resp);
        if !self.click_center(target, center) {
            return Ok(false);
        }
        if resp
            .get("combo_readonly")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            // Read-only dropdowns (<select>, GTK/Qt ComboBox) ignore Ctrl+V paste;
            // use real XTest type-ahead keystrokes + Enter after opening the popup.
            std::thread::sleep(std::time::Duration::from_millis(90));
            let mut chords: Vec<(String, Vec<String>)> = text
                .trim()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == ' ')
                .take(16)
                .map(|c| {
                    let k = if c == ' ' {
                        "space".to_string()
                    } else {
                        c.to_ascii_lowercase().to_string()
                    };
                    (k, Vec::new())
                })
                .collect();
            if !chords.is_empty() {
                chords.push(("enter".to_string(), Vec::new()));
                return Ok(send_keys_sync(target, &chords));
            }
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(35));
        let _ = send_keys_sync(target, &[("a".into(), vec!["ctrl".into()])]);
        Ok(paste_text_sync(target, text))
    }

    pub fn click_sync(&self, target: &WindowInfo, key: &str) -> Result<bool> {
        let resp = self.call(json!({
            "op": "click",
            "pid": target.pid,
            "title": target.title,
            "key": key,
        }))?;
        let center = parse_center(&resp);
        Ok(self.click_center(target, center))
    }
}

fn parse_center(v: &Value) -> Option<[i32; 2]> {
    let arr = v.get("center")?.as_array()?;
    Some([arr.first()?.as_i64()? as i32, arr.get(1)?.as_i64()? as i32])
}
