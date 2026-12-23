#![cfg(target_os = "linux")]

use crate::capture_linux::capture_grid_48x32_b64;
use anyhow::{anyhow, Result};
use kv_core::types::{Rect, WindowAction, WindowInfo};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

pub struct XAtoms {
    pub net_client_list_stacking: Atom,
    pub net_client_list: Atom,
    pub net_active_window: Atom,
    pub net_wm_name: Atom,
    pub utf8_string: Atom,
    pub net_wm_pid: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_hidden: Atom,
    pub net_wm_state_above: Atom,
    pub net_wm_state_skip_taskbar: Atom,
    pub net_wm_state_max_vert: Atom,
    pub net_wm_state_max_horz: Atom,
    pub net_wm_window_type: Atom,
    pub net_wm_window_type_desktop: Atom,
    pub net_wm_window_type_dock: Atom,
    pub net_wm_window_type_toolbar: Atom,
    pub net_wm_window_type_menu: Atom,
    pub net_wm_window_type_dropdown_menu: Atom,
    pub net_wm_window_type_popup_menu: Atom,
    pub net_wm_window_type_tooltip: Atom,
    pub net_wm_window_type_notification: Atom,
    pub net_wm_window_type_splash: Atom,
    pub net_wm_user_time: Atom,
    pub net_wm_user_time_window: Atom,
    pub net_close_window: Atom,
    pub net_supporting_wm_check: Atom,
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub wm_change_state: Atom,
    pub wm_state: Atom,
}

impl XAtoms {
    pub fn intern(conn: &RustConnection) -> Result<Self> {
        // Pipeline all 30 InternAtom requests in a single X11 round-trip instead of 30 serial waits.
        let c01 = conn.intern_atom(false, b"_NET_CLIENT_LIST_STACKING")?;
        let c02 = conn.intern_atom(false, b"_NET_CLIENT_LIST")?;
        let c03 = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW")?;
        let c04 = conn.intern_atom(false, b"_NET_WM_NAME")?;
        let c05 = conn.intern_atom(false, b"UTF8_STRING")?;
        let c06 = conn.intern_atom(false, b"_NET_WM_PID")?;
        let c07 = conn.intern_atom(false, b"_NET_WM_STATE")?;
        let c08 = conn.intern_atom(false, b"_NET_WM_STATE_HIDDEN")?;
        let c09 = conn.intern_atom(false, b"_NET_WM_STATE_ABOVE")?;
        let c10 = conn.intern_atom(false, b"_NET_WM_STATE_SKIP_TASKBAR")?;
        let c11 = conn.intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_VERT")?;
        let c12 = conn.intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_HORZ")?;
        let c13 = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE")?;
        let c14 = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DESKTOP")?;
        let c15 = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DOCK")?;
        let c16 = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_TOOLBAR")?;
        let c17 = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_MENU")?;
        let c18 = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU")?;
        let c19 = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?;
        let c20 = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_TOOLTIP")?;
        let c21 = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_NOTIFICATION")?;
        let c22 = conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_SPLASH")?;
        let c23 = conn.intern_atom(false, b"_NET_WM_USER_TIME")?;
        let c24 = conn.intern_atom(false, b"_NET_WM_USER_TIME_WINDOW")?;
        let c25 = conn.intern_atom(false, b"_NET_CLOSE_WINDOW")?;
        let c26 = conn.intern_atom(false, b"_NET_SUPPORTING_WM_CHECK")?;
        let c27 = conn.intern_atom(false, b"WM_PROTOCOLS")?;
        let c28 = conn.intern_atom(false, b"WM_DELETE_WINDOW")?;
        let c29 = conn.intern_atom(false, b"WM_CHANGE_STATE")?;
        let c30 = conn.intern_atom(false, b"WM_STATE")?;
        conn.flush()?;
        Ok(Self {
            net_client_list_stacking: c01.reply()?.atom,
            net_client_list: c02.reply()?.atom,
            net_active_window: c03.reply()?.atom,
            net_wm_name: c04.reply()?.atom,
            utf8_string: c05.reply()?.atom,
            net_wm_pid: c06.reply()?.atom,
            net_wm_state: c07.reply()?.atom,
            net_wm_state_hidden: c08.reply()?.atom,
            net_wm_state_above: c09.reply()?.atom,
            net_wm_state_skip_taskbar: c10.reply()?.atom,
            net_wm_state_max_vert: c11.reply()?.atom,
            net_wm_state_max_horz: c12.reply()?.atom,
            net_wm_window_type: c13.reply()?.atom,
            net_wm_window_type_desktop: c14.reply()?.atom,
            net_wm_window_type_dock: c15.reply()?.atom,
            net_wm_window_type_toolbar: c16.reply()?.atom,
            net_wm_window_type_menu: c17.reply()?.atom,
            net_wm_window_type_dropdown_menu: c18.reply()?.atom,
            net_wm_window_type_popup_menu: c19.reply()?.atom,
            net_wm_window_type_tooltip: c20.reply()?.atom,
            net_wm_window_type_notification: c21.reply()?.atom,
            net_wm_window_type_splash: c22.reply()?.atom,
            net_wm_user_time: c23.reply()?.atom,
            net_wm_user_time_window: c24.reply()?.atom,
            net_close_window: c25.reply()?.atom,
            net_supporting_wm_check: c26.reply()?.atom,
            wm_protocols: c27.reply()?.atom,
            wm_delete_window: c28.reply()?.atom,
            wm_change_state: c29.reply()?.atom,
            wm_state: c30.reply()?.atom,
        })
    }
}

struct X11Session {
    conn: RustConnection,
    screen_num: usize,
    root: Window,
    sw: i32,
    sh: i32,
    atoms: XAtoms,
}

impl X11Session {
    fn open() -> Result<Self> {
        let (conn, screen_num, root, sw, sh) = connect_x11()?;
        let atoms = XAtoms::intern(&conn)?;
        Ok(Self {
            conn,
            screen_num,
            root,
            sw,
            sh,
            atoms,
        })
    }
}

static SHARED_X11: OnceLock<Mutex<Option<X11Session>>> = OnceLock::new();

/// Run an X11 operation against a persistent connection with pre-interned atoms,
/// transparently reconnecting once if the X server dropped the socket.
pub fn with_x11<T, F>(f: F) -> Result<T>
where
    F: Fn(&RustConnection, usize, Window, i32, i32, &XAtoms) -> Result<T>,
{
    let cell = SHARED_X11.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(X11Session::open()?);
    }
    let res = {
        let s = guard
            .as_ref()
            .ok_or_else(|| anyhow!("X11 session unavailable"))?;
        f(&s.conn, s.screen_num, s.root, s.sw, s.sh, &s.atoms)
    };
    if res.is_err() {
        let broken = guard
            .as_ref()
            .map(|s| s.conn.poll_for_event().is_err())
            .unwrap_or(true);
        if broken {
            *guard = Some(X11Session::open()?);
            let s = guard
                .as_ref()
                .ok_or_else(|| anyhow!("X11 session unavailable after reconnect"))?;
            return f(&s.conn, s.screen_num, s.root, s.sw, s.sh, &s.atoms);
        }
    }
    res
}

pub fn connect_x11() -> Result<(RustConnection, usize, Window, i32, i32)> {
    let (conn, screen_num) = RustConnection::connect(None)
        .map_err(|e| anyhow!("X11 connect failed (check DISPLAY/XAUTHORITY): {}", e))?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let sw = screen.width_in_pixels as i32;
    let sh = screen.height_in_pixels as i32;
    Ok((conn, screen_num, root, sw, sh))
}

fn prop_u32_list(conn: &RustConnection, win: Window, prop: Atom, prop_type: Atom) -> Vec<u32> {
    conn.get_property(false, win, prop, prop_type, 0, 1024)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default()
}

fn prop_string(conn: &RustConnection, win: Window, prop: Atom, prop_type: Atom) -> Option<String> {
    let r = conn
        .get_property(false, win, prop, prop_type, 0, 4096)
        .ok()?
        .reply()
        .ok()?;
    if r.value.is_empty() {
        return None;
    }
    let s = String::from_utf8_lossy(&r.value)
        .trim_end_matches('\0')
        .to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn window_title(conn: &RustConnection, atoms: &XAtoms, win: Window) -> String {
    prop_string(conn, win, atoms.net_wm_name, atoms.utf8_string)
        .or_else(|| prop_string(conn, win, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into()))
        .unwrap_or_default()
}

fn window_class_name(conn: &RustConnection, win: Window) -> String {
    let Ok(cookie) = conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
    else {
        return String::new();
    };
    let Ok(reply) = cookie.reply() else {
        return String::new();
    };
    let parts: Vec<String> = reply
        .value
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    parts
        .get(1)
        .or_else(|| parts.first())
        .cloned()
        .unwrap_or_default()
}

pub fn window_pid(conn: &RustConnection, atoms: &XAtoms, win: Window) -> u32 {
    prop_u32_list(conn, win, atoms.net_wm_pid, AtomEnum::CARDINAL.into())
        .first()
        .copied()
        .unwrap_or(0)
}

fn proc_exe_and_start(pid: u32) -> (String, String) {
    if pid == 0 {
        return (String::new(), String::new());
    }
    let exe = fs::read_link(format!("/proc/{}/exe", pid))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let start = fs::read_to_string(format!("/proc/{}/stat", pid))
        .ok()
        .and_then(|s| {
            let after_comm = s.rsplit_once(')')?.1;
            after_comm.split_whitespace().nth(19).map(|v| v.to_string())
        })
        .unwrap_or_default();
    (exe, start)
}

fn is_system_binary_path(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.starts_with("/usr/")
        || s.starts_with("/bin/")
        || s.starts_with("/sbin/")
        || s.starts_with("/lib/")
        || s.starts_with("/lib64/")
        || s.starts_with("/etc/")
        || s.starts_with("/proc/")
        || s.starts_with("/sys/")
        || s.starts_with("/snap/")
}

fn extract_existing_posix_file_arg(args: &[String], cwd: Option<&Path>) -> Option<String> {
    for raw in args.iter().skip(1).rev() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            continue;
        }
        let candidate_str = if let Some(rest) = trimmed.strip_prefix("file://") {
            let decoded = rest.replace("%20", " ");
            if !decoded.starts_with('/') {
                continue;
            }
            decoded
        } else if trimmed.contains("://") {
            continue;
        } else {
            trimmed.to_string()
        };
        let path = if candidate_str.starts_with('/') {
            std::path::PathBuf::from(&candidate_str)
        } else if let Some(dir) = cwd {
            dir.join(&candidate_str)
        } else {
            continue;
        };
        if !is_system_binary_path(&path) && path.is_file() {
            return Some(path.to_string_lossy().into_owned());
        }
    }
    None
}

fn proc_open_file_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let raw = fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
    let args: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    if args.len() < 2 {
        return None;
    }
    let cwd = fs::read_link(format!("/proc/{}/cwd", pid)).ok();
    extract_existing_posix_file_arg(&args, cwd.as_deref())
}

pub fn window_rect_root(conn: &RustConnection, root: Window, win: Window) -> Option<Rect> {
    let geom = conn.get_geometry(win).ok()?.reply().ok()?;
    let tr = conn
        .translate_coordinates(win, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    let left = tr.dst_x as i32;
    let top = tr.dst_y as i32;
    let w = geom.width as i32;
    let h = geom.height as i32;
    Some(Rect {
        left,
        top,
        right: left + w,
        bottom: top + h,
    })
}

pub fn window_states(conn: &RustConnection, atoms: &XAtoms, win: Window) -> Vec<Atom> {
    prop_u32_list(conn, win, atoms.net_wm_state, AtomEnum::ATOM.into())
}

pub fn window_types(conn: &RustConnection, atoms: &XAtoms, win: Window) -> Vec<Atom> {
    prop_u32_list(conn, win, atoms.net_wm_window_type, AtomEnum::ATOM.into())
}

/// Filter out desktop/dock/menu/tooltip/splash shell surfaces and untitled skip-taskbar
/// floating widgets (e.g. remote-desktop toolbars or desktop icon layers)
/// so they never pollute the normal application window list or hijack focus.
pub fn is_shell_or_ghost_window(
    conn: &RustConnection,
    atoms: &XAtoms,
    win: Window,
    title: &str,
    states: &[Atom],
) -> bool {
    let types = window_types(conn, atoms, win);
    if types.iter().any(|t| {
        *t == atoms.net_wm_window_type_desktop
            || *t == atoms.net_wm_window_type_dock
            || *t == atoms.net_wm_window_type_toolbar
            || *t == atoms.net_wm_window_type_menu
            || *t == atoms.net_wm_window_type_dropdown_menu
            || *t == atoms.net_wm_window_type_popup_menu
            || *t == atoms.net_wm_window_type_tooltip
            || *t == atoms.net_wm_window_type_notification
            || *t == atoms.net_wm_window_type_splash
    }) {
        return true;
    }
    if states.contains(&atoms.net_wm_state_skip_taskbar) && title.trim().is_empty() {
        return true;
    }
    false
}

fn read_user_time(conn: &RustConnection, atoms: &XAtoms, win: Window) -> u32 {
    if let Some(t) = prop_u32_list(conn, win, atoms.net_wm_user_time, AtomEnum::CARDINAL.into())
        .first()
        .copied()
        .filter(|&v| v != 0)
    {
        return t;
    }
    if let Some(tw) = prop_u32_list(
        conn,
        win,
        atoms.net_wm_user_time_window,
        AtomEnum::WINDOW.into(),
    )
    .first()
    .copied()
    .filter(|&w| w != 0)
    {
        if let Some(t) = prop_u32_list(conn, tw, atoms.net_wm_user_time, AtomEnum::CARDINAL.into())
            .first()
            .copied()
            .filter(|&v| v != 0)
        {
            return t;
        }
    }
    0
}

fn top_level_frame(conn: &RustConnection, root: Window, win: Window) -> Window {
    let mut cur = win;
    for _ in 0..8 {
        let Some(tr) = conn.query_tree(cur).ok().and_then(|c| c.reply().ok()) else {
            break;
        };
        if tr.parent == 0 || tr.parent == root {
            return cur;
        }
        cur = tr.parent;
    }
    cur
}

pub fn is_protected_title(title: &str) -> bool {
    let t = title.trim();
    t == "KV-Dive HUD" || t == "KV-Dive Halo" || t.starts_with("KV-Dive")
}

/// Enumerate top-level client windows using EWMH `_NET_CLIENT_LIST_STACKING`,
/// falling back to viewable root children when running in a bare X11 display (e.g. Xephyr).
pub fn collect_client_windows(conn: &RustConnection, atoms: &XAtoms, root: Window) -> Vec<Window> {
    let mut list = prop_u32_list(
        conn,
        root,
        atoms.net_client_list_stacking,
        AtomEnum::WINDOW.into(),
    );
    if !list.is_empty() {
        list.reverse();
        return list;
    }
    let fallback = prop_u32_list(conn, root, atoms.net_client_list, AtomEnum::WINDOW.into());
    if !fallback.is_empty() {
        return fallback;
    }

    // Bare X server fallback (no EWMH WM): inspect viewable mapped windows directly.
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Some(tree) = conn.query_tree(root).ok().and_then(|c| c.reply().ok()) else {
        return out;
    };
    let mut stack: Vec<(Window, u8)> = tree.children.into_iter().rev().map(|w| (w, 0u8)).collect();
    while let Some((w, depth)) = stack.pop() {
        if !seen.insert(w) || depth > 3 {
            continue;
        }
        let Ok(attr_c) = conn.get_window_attributes(w) else {
            continue;
        };
        let Ok(attr) = attr_c.reply() else {
            continue;
        };
        if attr.map_state != MapState::VIEWABLE {
            continue;
        }
        let has_name = !window_title(conn, atoms, w).is_empty();
        let has_class = !window_class_name(conn, w).is_empty();
        let has_wm_state = !prop_u32_list(conn, w, atoms.wm_state, atoms.wm_state).is_empty();
        if has_name || has_class || has_wm_state {
            if let Some(r) = window_rect_root(conn, root, w) {
                if r.width() >= 40 && r.height() >= 30 {
                    out.push(w);
                    continue;
                }
            }
        }
        if let Some(sub) = conn.query_tree(w).ok().and_then(|c| c.reply().ok()) {
            for child in sub.children.into_iter().rev() {
                stack.push((child, depth + 1));
            }
        }
    }
    out
}

pub fn active_window_id(
    conn: &RustConnection,
    atoms: &XAtoms,
    root: Window,
    clients: &[Window],
) -> Option<Window> {
    if let Some(w) = prop_u32_list(conn, root, atoms.net_active_window, AtomEnum::WINDOW.into())
        .first()
        .copied()
        .filter(|&w| w != 0)
    {
        return Some(w);
    }
    let focus = conn.get_input_focus().ok()?.reply().ok()?.focus;
    if focus == 0 || focus == root || focus == 1 {
        return clients.first().copied();
    }
    let client_set: HashSet<Window> = clients.iter().copied().collect();
    let mut cur = focus;
    for _ in 0..8 {
        if client_set.contains(&cur) {
            return Some(cur);
        }
        let Some(tr) = conn.query_tree(cur).ok().and_then(|c| c.reply().ok()) else {
            break;
        };
        if tr.parent == 0 || tr.parent == root {
            break;
        }
        cur = tr.parent;
    }
    clients.first().copied()
}

fn infer_folder_from_window(title: &str, name: &str) -> Option<String> {
    let low_name = name.to_lowercase();
    let is_file_mgr = low_name.contains("nautilus")
        || low_name.contains("dolphin")
        || low_name.contains("thunar")
        || low_name.contains("nemo")
        || low_name.contains("pcmanfm")
        || low_name.contains("files");
    if !is_file_mgr {
        return None;
    }
    let trimmed = title.trim();
    if trimmed.starts_with('/') && Path::new(trimmed).is_dir() {
        return Some(trimmed.to_string());
    }
    if let Ok(home) = std::env::var("HOME") {
        let candidate = Path::new(&home).join(trimmed);
        if candidate.is_dir() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn parse_window_id(id: &str) -> Option<Window> {
    if let Some(hex) = id.strip_prefix("0x").or_else(|| id.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        id.parse::<u32>().ok()
    }
}

pub fn list_windows_sync(foreground_only: bool, with_frame: bool) -> Result<Vec<WindowInfo>> {
    with_x11(|conn, screen_num, root, sw, sh, atoms| {
        let mut clients = collect_client_windows(conn, atoms, root);
        let active = active_window_id(conn, atoms, root, &clients);
        if foreground_only {
            if let Some(act) = active {
                if let Some(pos) = clients.iter().position(|&w| w == act) {
                    if pos > 0 {
                        clients.swap(0, pos);
                    }
                }
            }
        }
        let self_pid = std::process::id();

        let mut out = Vec::new();
        for win in clients {
            let pid = window_pid(conn, atoms, win);
            if pid != 0 && pid == self_pid {
                continue;
            }
            let title = window_title(conn, atoms, win);
            let class_name = window_class_name(conn, win);
            if title.is_empty() && class_name.is_empty() {
                continue;
            }
            if is_protected_title(&title) {
                continue;
            }
            let states = window_states(conn, atoms, win);
            if is_shell_or_ghost_window(conn, atoms, win, &title, &states) {
                continue;
            }
            let is_active = Some(win) == active;
            let min = states.contains(&atoms.net_wm_state_hidden);
            if foreground_only && !is_active && !out.is_empty() {
                continue;
            }
            let rect = window_rect_root(conn, root, win);
            if let Some(ref r) = rect {
                if !min && (r.width() < 40 || r.height() < 30) {
                    continue;
                }
            }
            let (exe, start) = proc_exe_and_start(pid);
            let name = if !class_name.is_empty() {
                class_name
            } else {
                Path::new(&exe)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("app")
                    .to_string()
            };
            let bounds = rect.as_ref().map(|r| r.bounds_str());
            let frame = if with_frame && !min {
                rect.as_ref().and_then(|r| {
                    let l = r.left.max(0);
                    let t = r.top.max(0);
                    let rr = r.right.min(sw);
                    let bb = r.bottom.min(sh);
                    if rr > l && bb > t {
                        capture_grid_48x32_b64(conn, screen_num, root, l, t, rr - l, bb - t)
                    } else {
                        None
                    }
                })
            } else {
                None
            };
            let folder = infer_folder_from_window(&title, &name);
            let doc_path = proc_open_file_path(pid);

            out.push(WindowInfo {
                id: win.to_string(),
                pid,
                start,
                exe,
                name,
                title,
                active: is_active,
                min,
                bounds,
                folder,
                doc_path,
                frame,
                ..Default::default()
            });
            if foreground_only && is_active {
                if out.len() > 1 {
                    if let Some(last) = out.pop() {
                        out.clear();
                        out.push(last);
                    }
                }
                break;
            }
        }
        if !out.iter().any(|w| w.active) {
            if let Some(first_vis) = out.iter_mut().find(|w| !w.min) {
                first_vis.active = true;
            }
        }
        if foreground_only && out.len() > 1 {
            out.retain(|w| w.active);
        }
        Ok(out)
    })
}

fn send_root_client_msg(
    conn: &RustConnection,
    root: Window,
    win: Window,
    msg_type: Atom,
    data: [u32; 5],
) -> Result<()> {
    let ev = ClientMessageEvent::new(32, win, msg_type, data);
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    conn.send_event(false, root, mask, ev)?;
    conn.flush()?;
    Ok(())
}

fn has_ewmh_wm(conn: &RustConnection, atoms: &XAtoms, root: Window) -> bool {
    !prop_u32_list(
        conn,
        root,
        atoms.net_supporting_wm_check,
        AtomEnum::WINDOW.into(),
    )
    .is_empty()
}

pub fn focus_window_x11(
    conn: &RustConnection,
    atoms: &XAtoms,
    root: Window,
    win: Window,
) -> Result<()> {
    let cur_active = prop_u32_list(conn, root, atoms.net_active_window, AtomEnum::WINDOW.into())
        .first()
        .copied()
        .unwrap_or(0);
    // Fast-path: already active and not minimized — skip EWMH messages and settle sleep completely.
    if cur_active == win {
        let states = window_states(conn, atoms, win);
        if !states.contains(&atoms.net_wm_state_hidden) {
            return Ok(());
        }
    }
    let _ = conn.map_window(win);
    if has_ewmh_wm(conn, atoms, root) {
        // Supply a non-zero EWMH pager timestamp (>= current active window's _NET_WM_USER_TIME)
        // so GNOME Mutter's focus-stealing prevention raises and focuses `win` immediately.
        let ts_cur = if cur_active != 0 {
            read_user_time(conn, atoms, cur_active)
        } else {
            0
        };
        let ts_win = read_user_time(conn, atoms, win);
        let ts = ts_cur.max(ts_win);
        let _ = send_root_client_msg(
            conn,
            root,
            win,
            atoms.net_active_window,
            [2, ts, cur_active, 0, 0],
        );
    }
    let frame = top_level_frame(conn, root, win);
    if frame != win {
        let _ = conn.configure_window(
            frame,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
    }
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    conn.flush()?;
    for _ in 0..6 {
        std::thread::sleep(Duration::from_millis(20));
        let now_active =
            prop_u32_list(conn, root, atoms.net_active_window, AtomEnum::WINDOW.into())
                .first()
                .copied();
        if now_active == Some(win) {
            break;
        }
    }
    Ok(())
}

fn close_one_window(
    conn: &RustConnection,
    atoms: &XAtoms,
    root: Window,
    win: Window,
) -> Result<()> {
    let protocols = prop_u32_list(conn, win, atoms.wm_protocols, AtomEnum::ATOM.into());
    if protocols.contains(&atoms.wm_delete_window) {
        let ev = ClientMessageEvent::new(
            32,
            win,
            atoms.wm_protocols,
            [atoms.wm_delete_window, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        let _ = conn.send_event(false, win, EventMask::NO_EVENT, ev);
    }
    if has_ewmh_wm(conn, atoms, root) {
        let _ = send_root_client_msg(conn, root, win, atoms.net_close_window, [0, 2, 0, 0, 0]);
    } else if !protocols.contains(&atoms.wm_delete_window) {
        let _ = conn.destroy_window(win);
    }
    conn.flush()?;
    Ok(())
}

pub fn window_action_sync(target: &WindowInfo, action: WindowAction) -> Result<bool> {
    let win = parse_window_id(&target.id).ok_or_else(|| anyhow!("Invalid X11 window id"))?;
    with_x11(|conn, _screen_num, root, sw, sh, atoms| {
        let ewmh = has_ewmh_wm(conn, atoms, root);

        match action {
            WindowAction::Focus => {
                focus_window_x11(conn, atoms, root, win)?;
                Ok(true)
            }
            WindowAction::Close => {
                close_one_window(conn, atoms, root, win)?;
                for _ in 0..4 {
                    std::thread::sleep(Duration::from_millis(30));
                    if !collect_client_windows(conn, atoms, root).contains(&win) {
                        break;
                    }
                }
                Ok(true)
            }
            WindowAction::CloseAll => {
                let clients = collect_client_windows(conn, atoms, root);
                let mut closed_any = false;
                for w in clients {
                    let pid = window_pid(conn, atoms, w);
                    let (exe, _) = proc_exe_and_start(pid);
                    let cls = window_class_name(conn, w);
                    let same_app = (!target.exe.is_empty() && exe == target.exe)
                        || (!target.name.is_empty() && cls.eq_ignore_ascii_case(&target.name))
                        || w == win;
                    if same_app {
                        let _ = close_one_window(conn, atoms, root, w);
                        closed_any = true;
                    }
                }
                for _ in 0..4 {
                    std::thread::sleep(Duration::from_millis(35));
                    if !collect_client_windows(conn, atoms, root).contains(&win) {
                        break;
                    }
                }
                Ok(closed_any)
            }
            WindowAction::Minimize => {
                let _ =
                    send_root_client_msg(conn, root, win, atoms.wm_change_state, [3, 0, 0, 0, 0]);
                if !ewmh {
                    let _ = conn.unmap_window(win);
                    conn.flush()?;
                }
                Ok(true)
            }
            WindowAction::Maximize => {
                if ewmh {
                    send_root_client_msg(
                        conn,
                        root,
                        win,
                        atoms.net_wm_state,
                        [
                            1,
                            atoms.net_wm_state_max_vert,
                            atoms.net_wm_state_max_horz,
                            2,
                            0,
                        ],
                    )?;
                } else {
                    let aux = ConfigureWindowAux::new()
                        .x(0)
                        .y(0)
                        .width(sw.max(1) as u32)
                        .height(sh.max(1) as u32);
                    conn.configure_window(win, &aux)?;
                    conn.flush()?;
                }
                Ok(true)
            }
            WindowAction::Restore | WindowAction::Fit => {
                if ewmh {
                    send_root_client_msg(
                        conn,
                        root,
                        win,
                        atoms.net_wm_state,
                        [
                            0,
                            atoms.net_wm_state_max_vert,
                            atoms.net_wm_state_max_horz,
                            2,
                            0,
                        ],
                    )?;
                } else {
                    let w = ((sw as f64) * 0.78).round().max(640.0) as u32;
                    let h = ((sh as f64) * 0.80).round().max(480.0) as u32;
                    let x = ((sw as u32).saturating_sub(w) / 2) as i32;
                    let y = ((sh as u32).saturating_sub(h) / 2) as i32;
                    let aux = ConfigureWindowAux::new().x(x).y(y).width(w).height(h);
                    conn.configure_window(win, &aux)?;
                    conn.flush()?;
                }
                focus_window_x11(conn, atoms, root, win)?;
                Ok(true)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_posix_doc_path_handles_abs_rel_file_uri_and_ignores_system_bins() {
        let dir = std::env::temp_dir().join(format!("kvdive_docpath_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let doc = dir.join("quarterly report.txt");
        fs::write(&doc, "ok").unwrap();

        let args_abs = vec![
            "/usr/bin/gedit".into(),
            "-s".into(),
            doc.to_string_lossy().into_owned(),
        ];
        assert_eq!(
            extract_existing_posix_file_arg(&args_abs, None).as_deref(),
            Some(doc.to_string_lossy().as_ref())
        );

        let args_rel = vec!["gedit".into(), "quarterly report.txt".into()];
        assert_eq!(
            extract_existing_posix_file_arg(&args_rel, Some(&dir)).as_deref(),
            Some(doc.to_string_lossy().as_ref())
        );

        let uri = format!("file://{}", doc.to_string_lossy().replace(' ', "%20"));
        let args_uri = vec!["libreoffice".into(), "--writer".into(), uri];
        assert_eq!(
            extract_existing_posix_file_arg(&args_uri, None).as_deref(),
            Some(doc.to_string_lossy().as_ref())
        );

        let args_sys = vec!["python3".into(), "/usr/bin/env".into(), "--flag".into()];
        assert_eq!(extract_existing_posix_file_arg(&args_sys, None), None);

        let _ = fs::remove_dir_all(&dir);
    }
}
