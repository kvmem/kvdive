#!/usr/bin/env python3
"""Fixtures, ODF/PDF builders, deterministic verifiers, local web app, and GTK3 canvases
for `linux-daily-v1` (24-task everyday Linux general-application Computer Use suite).

Zero third-party pip dependencies: uses only Python stdlib + system Cairo/GTK3/AT-SPI2
and `pdftotext` for PDF text verification.
"""
from __future__ import annotations

import csv
import ctypes
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import subprocess
import threading
import time
import urllib.parse
import xml.etree.ElementTree as ET
import zipfile


# ---------------------------------------------------------------------------
# X11 & AT-SPI2 deterministic helpers (no wmctrl/xdotool dependency)
# ---------------------------------------------------------------------------

def _load_x11():
    lib = ctypes.CDLL("libX11.so.6")
    lib.XOpenDisplay.argtypes = [ctypes.c_char_p]
    lib.XOpenDisplay.restype = ctypes.c_void_p
    lib.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
    lib.XDefaultRootWindow.restype = ctypes.c_ulong
    lib.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
    lib.XInternAtom.restype = ctypes.c_ulong
    lib.XSendEvent.argtypes = [
        ctypes.c_void_p,
        ctypes.c_ulong,
        ctypes.c_int,
        ctypes.c_long,
        ctypes.c_void_p,
    ]
    lib.XFlush.argtypes = [ctypes.c_void_p]
    lib.XCloseDisplay.argtypes = [ctypes.c_void_p]
    return lib


class _XClientMessageEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", ctypes.c_void_p),
        ("window", ctypes.c_ulong),
        ("message_type", ctypes.c_ulong),
        ("format", ctypes.c_int),
        ("data", ctypes.c_long * 5),
    ]


class _XEvent(ctypes.Union):
    _fields_ = [("xclient", _XClientMessageEvent), ("pad", ctypes.c_long * 24)]


def send_ewmh_message(hex_xid: str, atom_name: bytes) -> None:
    try:
        lib = _load_x11()
        dpy = lib.XOpenDisplay(None)
        if not dpy:
            return
        root = lib.XDefaultRootWindow(dpy)
        atom = lib.XInternAtom(dpy, atom_name, 0)
        ev = _XEvent()
        ev.xclient.type = 33
        ev.xclient.window = int(hex_xid, 16)
        ev.xclient.message_type = atom
        ev.xclient.format = 32
        ev.xclient.data[0] = 2
        ev.xclient.data[1] = 0
        lib.XSendEvent(dpy, root, 0, (1 << 20) | (1 << 19), ctypes.byref(ev))
        lib.XFlush(dpy)
        lib.XCloseDisplay(dpy)
    except Exception:
        pass


def close_xid(hex_xid: str) -> None:
    send_ewmh_message(hex_xid, b"_NET_CLOSE_WINDOW")


def activate_xid(hex_xid: str) -> None:
    send_ewmh_message(hex_xid, b"_NET_ACTIVE_WINDOW")


def list_x11_windows() -> list[tuple[str, str]]:
    try:
        out = subprocess.check_output(
            ["xprop", "-root", "_NET_CLIENT_LIST"],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=3,
        )
    except Exception:
        return []
    wids = [w.strip().rstrip(",") for w in out.split("#")[-1].split() if w.strip().startswith("0x")]
    res: list[tuple[str, str]] = []
    for w in wids:
        try:
            t = subprocess.check_output(
                ["xprop", "-id", w, "_NET_WM_NAME"],
                text=True,
                stderr=subprocess.DEVNULL,
                timeout=2,
            )
            if "=" in t:
                name = t.split("=", 1)[1].strip().strip('"')
                res.append((w, name))
        except Exception:
            pass
    return res


def wait_for_window(substr: str, timeout_s: float = 12.0, activate: bool = True) -> str | None:
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        for wid, title in list_x11_windows():
            if substr in title:
                if activate:
                    activate_xid(wid)
                    time.sleep(0.25)
                return wid
        time.sleep(0.25)
    return None


def close_windows_matching(substrs: list[str], wait_s: float = 4.0) -> None:
    deadline = time.time() + wait_s
    while time.time() < deadline:
        hits = [(w, t) for w, t in list_x11_windows() if any(s in t for s in substrs)]
        if not hits:
            return
        for w, _ in hits:
            close_xid(w)
        time.sleep(0.3)


def get_firefox_tabs(allowed_names: list[str]) -> list[str]:
    import gi

    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi

    allowed = set(allowed_names)
    desktop = Atspi.get_desktop(0)
    for i in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(i)
        if not app or "firefox" not in (app.get_name() or "").lower():
            continue
        for j in range(app.get_child_count()):
            win = app.get_child_at_index(j)
            wname = (win.get_name() or "") if win else ""
            if not any(tok in wname for tok in allowed_names):
                continue
            tabs: list[str] = []

            def walk(node, depth: int) -> None:
                if not node or depth > 12:
                    return
                try:
                    if node.get_role_name() == "page tab":
                        name = node.get_name() or ""
                        if name in allowed:
                            tabs.append(name)
                    for k in range(node.get_child_count()):
                        walk(node.get_child_at_index(k), depth + 1)
                except Exception:
                    pass

            walk(win, 0)
            return tabs
    return []


def is_screensaver_active() -> bool:
    try:
        out = subprocess.check_output(
            [
                "gdbus",
                "call",
                "--session",
                "--dest",
                "org.gnome.ScreenSaver",
                "--object-path",
                "/org/gnome/ScreenSaver",
                "--method",
                "org.gnome.ScreenSaver.GetActive",
            ],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=3,
        )
        return "true" in out.lower()
    except Exception:
        return False


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    h.update(path.read_bytes())
    return h.hexdigest()


# ---------------------------------------------------------------------------
# Pure-stdlib ODF (.ods / .odt / .odp) builders & deterministic XML verifiers
# ---------------------------------------------------------------------------

def _xml_escape(s: str) -> str:
    return (
        s.replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace('"', "&quot;")
    )


def _write_odf(path: Path, mime: str, content_xml: str) -> None:
    manifest = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" '
        'manifest:version="1.2">\n'
        f'  <manifest:file-entry manifest:full-path="/" manifest:version="1.2" manifest:media-type="{mime}"/>\n'
        '  <manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>\n'
        "</manifest:manifest>\n"
    )
    with zipfile.ZipFile(path, "w") as z:
        z.writestr("mimetype", mime, compress_type=zipfile.ZIP_STORED)
        z.writestr("META-INF/manifest.xml", manifest, compress_type=zipfile.ZIP_DEFLATED)
        z.writestr("content.xml", content_xml, compress_type=zipfile.ZIP_DEFLATED)


def write_ods(path: Path, rows: list[list[str | int | float]], sheet_name: str = "Sheet1") -> None:
    row_xml: list[str] = []
    for row in rows:
        cells: list[str] = []
        for val in row:
            if isinstance(val, (int, float)):
                sval = str(val)
                cells.append(
                    f'<table:table-cell office:value-type="float" office:value="{sval}">'
                    f"<text:p>{sval}</text:p></table:table-cell>"
                )
            else:
                sval = _xml_escape(str(val))
                cells.append(
                    f'<table:table-cell office:value-type="string"><text:p>{sval}</text:p></table:table-cell>'
                )
        row_xml.append(f"      <table:table-row>{''.join(cells)}</table:table-row>")
    content = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"\n'
        '  xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"\n'
        '  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.2">\n'
        "  <office:body><office:spreadsheet>\n"
        f'    <table:table table:name="{_xml_escape(sheet_name)}">\n'
        + "\n".join(row_xml)
        + "\n    </table:table>\n"
        "  </office:spreadsheet></office:body>\n"
        "</office:document-content>\n"
    )
    _write_odf(path, "application/vnd.oasis.opendocument.spreadsheet", content)


def read_ods_sheets(path: Path) -> dict[str, list[list[dict]]]:
    """Parse an `.ods` file into `{sheet_name: [[{text, value, formula}, ...], ...]}`."""
    ns = {
        "office": "urn:oasis:names:tc:opendocument:xmlns:office:1.0",
        "table": "urn:oasis:names:tc:opendocument:xmlns:table:1.0",
        "text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0",
    }
    with zipfile.ZipFile(path, "r") as z:
        root = ET.fromstring(z.read("content.xml"))
    sheets: dict[str, list[list[dict]]] = {}
    for tbl in root.findall(".//table:table", ns):
        name = tbl.attrib.get(f"{{{ns['table']}}}name", "Sheet1")
        parsed_rows: list[list[dict]] = []
        for tr in tbl.findall("table:table-row", ns):
            row_rep = int(tr.attrib.get(f"{{{ns['table']}}}number-rows-repeated", "1"))
            cells: list[dict] = []
            for tc in tr.findall("table:table-cell", ns):
                col_rep = int(tc.attrib.get(f"{{{ns['table']}}}number-columns-repeated", "1"))
                text = "".join(tc.itertext()).strip()
                val = tc.attrib.get(f"{{{ns['office']}}}value")
                formula = tc.attrib.get(f"{{{ns['table']}}}formula")
                cell = {"text": text, "value": val, "formula": formula}
                # Cap trailing empty cell expansion
                eff_rep = min(col_rep, 32) if (not text and val is None and not formula) else col_rep
                for _ in range(eff_rep):
                    cells.append(cell)
            # Trim trailing empty cells
            while cells and not cells[-1]["text"] and cells[-1]["value"] is None and not cells[-1]["formula"]:
                cells.pop()
            if not cells and row_rep > 20:
                continue
            for _ in range(min(row_rep, 64)):
                parsed_rows.append(list(cells))
        while parsed_rows and not parsed_rows[-1]:
            parsed_rows.pop()
        sheets[name] = parsed_rows
    return sheets


def write_odt(path: Path, paragraphs: list[str]) -> None:
    p_xml = "\n".join(f"      <text:p>{_xml_escape(p)}</text:p>" for p in paragraphs)
    content = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"\n'
        '  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.2">\n'
        "  <office:body><office:text>\n"
        f"{p_xml}\n"
        "  </office:text></office:body>\n"
        "</office:document-content>\n"
    )
    _write_odf(path, "application/vnd.oasis.opendocument.text", content)


def read_odt_paragraphs(path: Path) -> list[str]:
    ns = {"text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0"}
    with zipfile.ZipFile(path, "r") as z:
        root = ET.fromstring(z.read("content.xml"))
    return ["".join(p.itertext()) for p in root.findall(".//text:p", ns)]


def read_odt_subscript_texts(path: Path) -> list[str]:
    """Return all span texts formatted with ODF `fo:text-position` starting with `sub`."""
    ns = {
        "style": "urn:oasis:names:tc:opendocument:xmlns:style:1.0",
        "fo": "urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0",
        "text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0",
    }
    sub_styles: set[str] = set()
    with zipfile.ZipFile(path, "r") as z:
        for xml_name in ("content.xml", "styles.xml"):
            if xml_name not in z.namelist():
                continue
            root = ET.fromstring(z.read(xml_name))
            for st in root.findall(".//style:style", ns):
                sname = st.attrib.get(f"{{{ns['style']}}}name", "")
                tp = st.find("style:text-properties", ns)
                if tp is not None:
                    pos = (tp.attrib.get(f"{{{ns['fo']}}}text-position") or "").strip().lower()
                    if pos.startswith("sub") or pos.startswith("-"):
                        sub_styles.add(sname)
        croot = ET.fromstring(z.read("content.xml"))
    hits: list[str] = []
    for sp in croot.findall(".//text:span", ns):
        sname = sp.attrib.get(f"{{{ns['text']}}}style-name", "")
        if sname in sub_styles:
            hits.append("".join(sp.itertext()))
    return hits


def write_odp(path: Path, slides: list[tuple[str, list[str]]]) -> None:
    pages: list[str] = []
    for idx, (title, bullets) in enumerate(slides, start=1):
        bullet_xml = "\n".join(f"          <text:p>{_xml_escape(b)}</text:p>" for b in bullets)
        pages.append(
            f'    <draw:page draw:name="page{idx}">\n'
            '      <draw:frame svg:width="24cm" svg:height="3cm" svg:x="2cm" svg:y="1.5cm">\n'
            f"        <draw:text-box><text:p>{_xml_escape(title)}</text:p></draw:text-box>\n"
            "      </draw:frame>\n"
            '      <draw:frame svg:width="24cm" svg:height="11cm" svg:x="2cm" svg:y="5.5cm">\n'
            f"        <draw:text-box>\n{bullet_xml}\n        </draw:text-box>\n"
            "      </draw:frame>\n"
            "    </draw:page>"
        )
    content = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"\n'
        '  xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"\n'
        '  xmlns:presentation="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0"\n'
        '  xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0"\n'
        '  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.2">\n'
        "  <office:body><office:presentation>\n"
        + "\n".join(pages)
        + "\n  </office:presentation></office:body>\n"
        "</office:document-content>\n"
    )
    _write_odf(path, "application/vnd.oasis.opendocument.presentation", content)


def read_odp_slides(path: Path) -> list[str]:
    ns = {"draw": "urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"}
    with zipfile.ZipFile(path, "r") as z:
        root = ET.fromstring(z.read("content.xml"))
    return ["".join(page.itertext()) for page in root.findall(".//draw:page", ns)]


def prepare_libreoffice_profile(profile_dir: Path) -> None:
    user_dir = profile_dir / "user"
    user_dir.mkdir(parents=True, exist_ok=True)
    # Suppress Tip-of-the-Day and first-start dialogs so LibreOffice opens cleanly on every run.
    xcu = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<oor:items xmlns:oor="http://openoffice.org/2001/registry" '
        'xmlns:xs="http://www.w3.org/2001/XMLSchema">\n'
        '  <item oor:path="/org.openoffice.Office.Common/Misc">\n'
        '    <prop oor:name="ShowTipOfTheDay" oor:op="fuse"><value>false</value></prop>\n'
        "  </item>\n"
        "</oor:items>\n"
    )
    (user_dir / "registrymodifications.xcu").write_text(xcu, encoding="utf-8")


def write_chinese_pdf(path: Path, title: str, lines: list[str]) -> None:
    import cairo

    surf = cairo.PDFSurface(str(path), 595, 842)
    cr = cairo.Context(surf)
    cr.set_source_rgb(1, 1, 1)
    cr.paint()
    cr.set_source_rgb(0.1, 0.12, 0.16)
    cr.select_font_face("Noto Sans CJK SC", 0, 1)
    cr.set_font_size(20)
    cr.move_to(56, 84)
    cr.show_text(title)
    cr.select_font_face("Noto Sans CJK SC", 0, 0)
    cr.set_font_size(14)
    y = 136
    for ln in lines:
        cr.move_to(56, y)
        cr.show_text(ln)
        y += 30
    surf.finish()


def read_pdf_text(path: Path) -> str:
    return subprocess.check_output(["pdftotext", str(path), "-"], text=True, timeout=10)


def write_png_approx_size(path: Path, width: int, height: int, noise_seed: int) -> None:
    """Create a valid deterministic PNG with controllable compressed byte size."""
    from PIL import Image

    img = Image.new("RGB", (width, height))
    px = img.load()
    x = noise_seed * 1103515245 + 12345
    for row in range(height):
        for col in range(width):
            x = (x * 1664525 + 1013904223) & 0xFFFFFFFF
            px[col, row] = ((x >> 16) & 0xFF, (x >> 8) & 0xFF, x & 0xFF)
    img.save(path, format="PNG", compress_level=1)


def read_csv_rows(path: Path) -> list[list[str]]:
    raw = path.read_bytes()
    for enc in ("utf-8-sig", "utf-8", "gb18030"):
        try:
            text = raw.decode(enc)
            return [[c.strip() for c in r] for r in csv.reader(text.splitlines()) if any(c.strip() for c in r)]
        except UnicodeDecodeError:
            continue
    return []


# ---------------------------------------------------------------------------
# Local HTTP interactive web application server (C14, C15, C16, C24)
# ---------------------------------------------------------------------------

class DailyWebAppServer:
    """Ephemeral localhost server recording deterministic browser interactions."""

    def __init__(self) -> None:
        self.state: dict = {
            "form_submissions": [],
            "approved_projects": [],
            "pinned_files": [],
        }
        self._lock = threading.Lock()
        owner = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args) -> None:
                pass

            def _send_html(self, body: str) -> None:
                data = body.encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def _send_json(self, obj: dict) -> None:
                data = json.dumps(obj, ensure_ascii=False).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self) -> None:
                p = urllib.parse.urlparse(self.path).path
                if p == "/form":
                    self._send_html(_FORM_PAGE_HTML)
                elif p == "/projects":
                    self._send_html(_render_projects_html())
                elif p == "/files":
                    self._send_html(_CONTEXT_FILES_HTML)
                elif p.startswith("/tab/"):
                    tab_title = urllib.parse.unquote(p[len("/tab/"):])
                    self._send_html(
                        f"<!doctype html><html lang='zh-CN'><head><meta charset='utf-8'>"
                        f"<title>{_xml_escape(tab_title)}</title></head>"
                        f"<body style='font-family:sans-serif;padding:40px'><h1>{_xml_escape(tab_title)}</h1></body></html>"
                    )
                elif p == "/blank":
                    self._send_html(
                        "<!doctype html><html><head><meta charset='utf-8'><title>工作台首页</title></head>"
                        "<body style='font-family:sans-serif;padding:40px'><h2>今日工作台</h2><p>暂无待办提醒。</p></body></html>"
                    )
                else:
                    self.send_response(404)
                    self.end_headers()

            def do_POST(self) -> None:
                ln = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(ln).decode("utf-8", errors="replace")
                p = urllib.parse.urlparse(self.path).path
                try:
                    payload = json.loads(raw)
                except Exception:
                    payload = dict(urllib.parse.parse_qsl(raw))
                with owner._lock:
                    if p == "/api/submit_ticket":
                        owner.state["form_submissions"].append(payload)
                        self._send_json({"ok": True, "ticket": payload})
                    elif p == "/api/approve":
                        code = str(payload.get("code", ""))
                        owner.state["approved_projects"].append(code)
                        self._send_json({"ok": True, "code": code})
                    elif p == "/api/pin":
                        fname = str(payload.get("name", ""))
                        owner.state["pinned_files"].append(fname)
                        self._send_json({"ok": True, "name": fname})
                    else:
                        self.send_response(404)
                        self.end_headers()

        self._srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self._srv.server_address[1]
        self._thread = threading.Thread(target=self._srv.serve_forever, daemon=True)
        self._thread.start()

    def url(self, path: str) -> str:
        return f"http://127.0.0.1:{self.port}{path}"

    def reset_state(self) -> None:
        with self._lock:
            self.state["form_submissions"].clear()
            self.state["approved_projects"].clear()
            self.state["pinned_files"].clear()

    def snapshot(self) -> dict:
        with self._lock:
            return {k: list(v) for k, v in self.state.items()}

    def close(self) -> None:
        self._srv.shutdown()
        self._srv.server_close()


_FORM_PAGE_HTML = """<!doctype html>
<html lang="zh-CN">
<head><meta charset="utf-8"><title>内部工单提交系统</title>
<style>
  body { font-family: "Noto Sans CJK SC", sans-serif; max-width: 640px; margin: 36px auto; background: #f5f7fb; color: #1c2433; }
  .card { background: #fff; padding: 28px; border-radius: 12px; box-shadow: 0 2px 12px rgba(0,0,0,.08); }
  .row { margin: 16px 0; }
  label.title { display: block; font-weight: 600; margin-bottom: 6px; }
  input[type=text], select { width: 100%; padding: 10px; font-size: 16px; border: 1px solid #cbd5e1; border-radius: 6px; box-sizing: border-box; }
  .inline label { margin-right: 18px; font-size: 16px; cursor: pointer; }
  button { background: #2563eb; color: #fff; border: none; padding: 12px 26px; font-size: 16px; border-radius: 8px; cursor: pointer; }
  #status { margin-top: 16px; font-weight: 600; color: #15803d; }
</style></head>
<body>
<div class="card">
  <h1>内部工单提交</h1>
  <form id="ticketForm">
    <div class="row">
      <label class="title" for="applicant">申请人姓名</label>
      <input id="applicant" name="name" type="text" placeholder="请输入姓名" />
    </div>
    <div class="row inline">
      <label class="title">工单优先级</label>
      <label><input type="radio" name="priority" value="normal" checked /> 普通</label>
      <label><input type="radio" name="priority" value="high" /> 高优先</label>
      <label><input type="radio" name="priority" value="urgent" /> 紧急</label>
    </div>
    <div class="row">
      <label class="title" for="dept">归属部门</label>
      <select id="dept" name="department">
        <option value="product">产品设计</option>
        <option value="frontend">前端研发</option>
        <option value="infra">基础架构</option>
        <option value="ops">质量运维</option>
      </select>
    </div>
    <div class="row">
      <label style="font-size:16px;cursor:pointer;">
        <input id="notify" type="checkbox" name="notify_email" /> 同步邮件通知
      </label>
    </div>
    <button id="submitBtn" type="submit">提交工单</button>
    <div id="status"></div>
  </form>
</div>
<script>
document.getElementById('ticketForm').addEventListener('submit', async (e) => {
  e.preventDefault();
  const name = document.getElementById('applicant').value.trim();
  const priority = document.querySelector('input[name=priority]:checked').value;
  const department = document.getElementById('dept').value;
  const notify_email = document.getElementById('notify').checked;
  await fetch('/api/submit_ticket', {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({name, priority, department, notify_email})
  });
  document.getElementById('status').textContent = '已提交：' + name + ' / ' + priority + ' / ' + department;
  document.title = '工单提交成功 - ' + name;
});
</script>
</body></html>
"""


def _render_projects_html() -> str:
    cards: list[str] = []
    for i in range(1, 41):
        code = "K92" if i == 36 else f"P{i:02d}"
        title = f"项目代号-{code}"
        desc = "核心底层推理与桌面协同基础设施专项" if code == "K92" else f"常规季度迭代事项第 {i} 号"
        cards.append(
            f'<div class="item" data-code="{code}">'
            f'<div><div class="name">{title}</div><div class="desc">{desc}</div></div>'
            f'<button class="approve" onclick="approve(\'{code}\', this)">批准立项</button>'
            "</div>"
        )
    return (
        "<!doctype html><html lang='zh-CN'><head><meta charset='utf-8'><title>研发立项审批列表</title>"
        "<style>"
        "body{font-family:'Noto Sans CJK SC',sans-serif;max-width:820px;margin:24px auto;background:#f8fafc;}"
        ".item{display:flex;justify-content:space-between;align-items:center;background:#fff;padding:18px 22px;"
        "margin:14px 0;border-radius:10px;border:1px solid #e2e8f0;}"
        ".name{font-size:18px;font-weight:700;color:#0f172a;}.desc{font-size:14px;color:#475569;margin-top:4px;}"
        ".approve{background:#0284c7;color:#fff;border:none;padding:10px 18px;border-radius:6px;font-size:15px;cursor:pointer;}"
        ".approve.done{background:#16a34a;}"
        "</style></head><body><h1>研发立项审批列表（共 40 项）</h1>"
        + "\n".join(cards)
        + """
<script>
async function approve(code, btn) {
  await fetch('/api/approve', {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({code})
  });
  btn.textContent = '已批准';
  btn.classList.add('done');
  document.title = '已批准 ' + code;
}
</script></body></html>"""
    )


_CONTEXT_FILES_HTML = """<!doctype html>
<html lang="zh-CN">
<head><meta charset="utf-8"><title>团队共享文档库</title>
<style>
  body { font-family: "Noto Sans CJK SC", sans-serif; max-width: 760px; margin: 36px auto; background: #f1f5f9; }
  .hint { color: #475569; margin-bottom: 16px; }
  .file-row { background: #fff; padding: 18px 22px; margin: 12px 0; border-radius: 10px; border: 1px solid #cbd5e1;
              display: flex; justify-content: space-between; align-items: center; font-size: 17px; user-select: none; }
  .file-row:hover { border-color: #2563eb; background: #eff6ff; }
  .badge { font-size: 13px; padding: 4px 10px; border-radius: 999px; background: #e2e8f0; color: #334155; }
  .badge.pinned { background: #fef08a; color: #854d0e; font-weight: 700; }
  #ctxMenu { position: fixed; display: none; background: #fff; border: 1px solid #94a3b8; border-radius: 8px;
             box-shadow: 0 8px 24px rgba(0,0,0,.18); min-width: 170px; z-index: 9999; padding: 6px 0; }
  .ctx-item { padding: 10px 18px; font-size: 15px; cursor: pointer; }
  .ctx-item:hover { background: #2563eb; color: #fff; }
</style></head>
<body>
  <h1>团队共享文档库</h1>
  <div class="hint">右键点击任意文件可打开快捷操作菜单。</div>
  <div class="file-row" data-name="周会排期表.xlsx"><span>周会排期表.xlsx</span><span class="badge">普通</span></div>
  <div class="file-row" data-name="季度财报草稿.pdf"><span>季度财报草稿.pdf</span><span class="badge">普通</span></div>
  <div class="file-row" data-name="架构评审纪要.odt"><span>架构评审纪要.odt</span><span class="badge">普通</span></div>
  <div class="file-row" data-name="发布检查清单.md"><span>发布检查清单.md</span><span class="badge">普通</span></div>
  <div id="ctxMenu" role="menu">
    <div class="ctx-item" role="menuitem" id="actOpen">查看详情</div>
    <div class="ctx-item" role="menuitem" id="actPin">设为置顶</div>
    <div class="ctx-item" role="menuitem" id="actCopy">复制路径</div>
  </div>
<script>
let currentRow = null;
const menu = document.getElementById('ctxMenu');
document.querySelectorAll('.file-row').forEach(row => {
  row.addEventListener('contextmenu', (e) => {
    e.preventDefault();
    currentRow = row;
    menu.style.left = e.clientX + 'px';
    menu.style.top = e.clientY + 'px';
    menu.style.display = 'block';
  });
});
document.addEventListener('click', (e) => {
  if (!menu.contains(e.target)) menu.style.display = 'none';
});
document.getElementById('actPin').addEventListener('click', async () => {
  if (!currentRow) return;
  const name = currentRow.getAttribute('data-name');
  await fetch('/api/pin', {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({name})
  });
  const b = currentRow.querySelector('.badge');
  b.textContent = '已置顶';
  b.classList.add('pinned');
  document.title = '已置顶 - ' + name;
  menu.style.display = 'none';
});
</script>
</body></html>
"""


# ---------------------------------------------------------------------------
# Self-drawn 0-AT-SPI2 GTK3 + Cairo canvas fixtures (C17, C18, C19, C20)
# ---------------------------------------------------------------------------

GRID_CANVAS_PY = r"""
import sys, json, gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk

log_path = sys.argv[1]
clicks = []
cards = [
    ("r1c1", "量子仿真"), ("r1c2", "分布式锁"), ("r1c3", "图数据库"), ("r1c4", "内核隔离"),
    ("r2c1", "向量检索"), ("r2c2", "内存池化"), ("r2c3", "编译器优化"), ("r2c4", "实时调度"),
    ("r3c1", "安全沙箱"), ("r3c2", "存储引擎"), ("r3c3", "网络拥塞"), ("r3c4", "容错共识"),
]
rects = []

win = Gtk.Window(title="ResearchCanvas 3x4")
win.set_default_size(1000, 680)
win.move(220, 120)
da = Gtk.DrawingArea()
da.set_events(Gdk.EventMask.BUTTON_PRESS_MASK)
win.add(da)

def on_draw(w, cr):
    rects.clear()
    cr.set_source_rgb(0.95, 0.96, 0.99); cr.paint()
    # Top navigation / filter bar (must NOT be counted as Row 1!)
    cr.set_source_rgb(0.14, 0.19, 0.29); cr.rectangle(0, 0, 1000, 74); cr.fill()
    cr.set_source_rgb(1, 1, 1); cr.select_font_face("Noto Sans CJK SC", 0, 1); cr.set_font_size(22)
    cr.move_to(32, 46); cr.show_text("科研课题看板  |  全部领域  |  按热度排序")
    # 3 rows x 4 cols of cards
    cw, ch, gx, gy = 210, 150, 26, 28
    ox, oy = 40, 112
    palette = [(0.23, 0.49, 0.84), (0.16, 0.62, 0.56), (0.76, 0.45, 0.18)]
    for idx, (cid, title) in enumerate(cards):
        r, c = divmod(idx, 4)
        x, y = ox + c * (cw + gx), oy + r * (ch + gy)
        rects.append((cid, title, x, y, cw, ch))
        cr.set_source_rgb(1, 1, 1); cr.rectangle(x, y, cw, ch); cr.fill()
        cr.set_source_rgb(*palette[r]); cr.rectangle(x, y, cw, 34); cr.fill()
        cr.set_source_rgb(0.12, 0.15, 0.22); cr.set_font_size(21)
        cr.move_to(x + 22, y + 96); cr.show_text(title)
        cr.set_source_rgb(0.45, 0.50, 0.58); cr.set_font_size(14)
        cr.move_to(x + 22, y + 128); cr.show_text(f"模块编号 {cid.upper()}")

def on_click(w, ev):
    hit = None
    for cid, title, x, y, cw, ch in rects:
        if x <= ev.x <= x + cw and y <= ev.y <= y + ch:
            hit = cid
            win.set_title(f"ResearchCanvas - {title}")
            break
    clicks.append({"hit": hit, "x": round(ev.x), "y": round(ev.y)})
    with open(log_path, "w") as fp:
        json.dump(clicks, fp, ensure_ascii=False)
    da.queue_draw()

da.connect("draw", on_draw)
da.connect("button-press-event", on_click)
win.connect("destroy", Gtk.main_quit)
win.show_all()
Gtk.main()
"""

CHART_CANVAS_PY = r"""
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk

win = Gtk.Window(title="DualSeries Metrics Chart")
win.set_default_size(980, 640)
win.move(230, 130)
da = Gtk.DrawingArea()
win.add(da)

def on_draw(w, cr):
    cr.set_source_rgb(0.98, 0.98, 0.99); cr.paint()
    cr.set_source_rgb(0.12, 0.15, 0.22); cr.select_font_face("Noto Sans CJK SC", 0, 1); cr.set_font_size(24)
    cr.move_to(60, 56); cr.show_text("季度指标对比柱状图（A组 vs B组）")
    # Legend
    cr.set_source_rgb(0.20, 0.48, 0.86); cr.rectangle(640, 34, 24, 24); cr.fill()
    cr.set_source_rgb(0.15, 0.15, 0.15); cr.set_font_size(18); cr.move_to(674, 54); cr.show_text("A组")
    cr.set_source_rgb(0.92, 0.46, 0.16); cr.rectangle(760, 34, 24, 24); cr.fill()
    cr.set_source_rgb(0.15, 0.15, 0.15); cr.move_to(794, 54); cr.show_text("B组")
    # Axes
    base_y = 530
    cr.set_source_rgb(0.3, 0.35, 0.42); cr.set_line_width(2)
    cr.move_to(80, base_y); cr.line_to(900, base_y); cr.stroke()
    data = [("第一季度", 28, 34), ("第二季度", 42, 51), ("第三季度", 55, 84), ("第四季度", 61, 70)]
    for idx, (q, va, vb) in enumerate(data):
        gx = 130 + idx * 195
        ha, hb = va * 4.2, vb * 4.2
        cr.set_source_rgb(0.20, 0.48, 0.86); cr.rectangle(gx, base_y - ha, 58, ha); cr.fill()
        cr.set_source_rgb(0.92, 0.46, 0.16); cr.rectangle(gx + 68, base_y - hb, 58, hb); cr.fill()
        cr.set_source_rgb(0.1, 0.1, 0.1); cr.set_font_size(20)
        cr.move_to(gx + 14, base_y - ha - 10); cr.show_text(str(va))
        cr.move_to(gx + 82, base_y - hb - 10); cr.show_text(str(vb))
        cr.set_font_size(18); cr.move_to(gx + 22, base_y + 34); cr.show_text(q)

da.connect("draw", on_draw)
win.connect("destroy", Gtk.main_quit)
win.show_all()
Gtk.main()
"""

SLIDER_CANVAS_PY = r"""
import sys, json, gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk

log_path = sys.argv[1]
state = {"value": 20, "dragged": False, "press_on_knob": False}
TRACK_X0, TRACK_X1, TRACK_Y = 140, 740, 260
dragging = False

win = Gtk.Window(title="DisplayControl Panel")
win.set_default_size(880, 440)
win.move(260, 180)
da = Gtk.DrawingArea()
da.set_events(
    Gdk.EventMask.BUTTON_PRESS_MASK
    | Gdk.EventMask.BUTTON_RELEASE_MASK
    | Gdk.EventMask.POINTER_MOTION_MASK
)
win.add(da)

def save_state():
    with open(log_path, "w") as fp:
        json.dump(state, fp)

def knob_x():
    return TRACK_X0 + (TRACK_X1 - TRACK_X0) * (state["value"] / 100.0)

def on_draw(w, cr):
    cr.set_source_rgb(0.96, 0.97, 0.99); cr.paint()
    cr.set_source_rgb(0.12, 0.16, 0.24); cr.select_font_face("Noto Sans CJK SC", 0, 1); cr.set_font_size(26)
    cr.move_to(140, 110); cr.show_text(f"屏幕亮度调节：{state['value']}%")
    cr.set_font_size(16); cr.set_source_rgb(0.4, 0.45, 0.55)
    cr.move_to(140, 150); cr.show_text("请按住蓝色滑块把手左右拖动以调整亮度（不支持单击轨道跳转）")
    # Track ticks
    cr.set_source_rgb(0.80, 0.84, 0.90); cr.rectangle(TRACK_X0, TRACK_Y - 6, TRACK_X1 - TRACK_X0, 12); cr.fill()
    kx = knob_x()
    cr.set_source_rgb(0.18, 0.50, 0.92); cr.rectangle(TRACK_X0, TRACK_Y - 6, kx - TRACK_X0, 12); cr.fill()
    for pct in (0, 20, 40, 60, 80, 100):
        tx = TRACK_X0 + (TRACK_X1 - TRACK_X0) * (pct / 100.0)
        cr.set_source_rgb(0.35, 0.40, 0.48); cr.set_font_size(15)
        cr.move_to(tx - 14, TRACK_Y + 42); cr.show_text(f"{pct}%")
    # Knob
    cr.set_source_rgb(0.14, 0.42, 0.88)
    cr.arc(kx, TRACK_Y, 22, 0, 6.283185)
    cr.fill()
    cr.set_source_rgb(1, 1, 1); cr.set_line_width(3)
    cr.arc(kx, TRACK_Y, 22, 0, 6.283185); cr.stroke()

def on_press(w, ev):
    global dragging
    kx = knob_x()
    if (ev.x - kx) ** 2 + (ev.y - TRACK_Y) ** 2 <= 36 ** 2:
        dragging = True
        state["press_on_knob"] = True
        save_state()

def on_motion(w, ev):
    if not dragging:
        return
    pct = int(round(max(0.0, min(1.0, (ev.x - TRACK_X0) / (TRACK_X1 - TRACK_X0))) * 100))
    if abs(pct - state["value"]) >= 3:
        state["dragged"] = True
    state["value"] = pct
    win.set_title(f"DisplayControl Panel - {pct}%")
    save_state()
    da.queue_draw()

def on_release(w, ev):
    global dragging
    dragging = False
    save_state()

save_state()
da.connect("draw", on_draw)
da.connect("button-press-event", on_press)
da.connect("motion-notify-event", on_motion)
da.connect("button-release-event", on_release)
win.connect("destroy", Gtk.main_quit)
win.show_all()
Gtk.main()
"""

POPUP_TRAP_PY = r"""
import sys, json, gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk

log_path = sys.argv[1]
state = {"closed_via_x": False, "trap_clicks": 0}
def save():
    with open(log_path, "w") as fp:
        json.dump(state, fp)

# Background dense-toolbar window
bg = Gtk.Window(title="Studio Workspace")
bg.set_default_size(1040, 680)
bg.move(160, 90)
bg_da = Gtk.DrawingArea()
bg.add(bg_da)
def draw_bg(w, cr):
    cr.set_source_rgb(0.95, 0.96, 0.98); cr.paint()
    cr.set_source_rgb(0.20, 0.24, 0.30); cr.rectangle(0, 0, 1040, 44); cr.fill()
    for i in range(12):
        cr.set_source_rgb(0.38, 0.44, 0.54); cr.rectangle(16 + i * 36, 9, 26, 26); cr.fill()
bg_da.connect("draw", draw_bg)
bg.show_all()

# Frameless override_redirect bottom-right promo popup with tiny 22x22 X and big trap button
pop = Gtk.Window(type=Gtk.WindowType.POPUP)
pop.set_default_size(340, 190)
pop.move(1140, 620)
pop.set_keep_above(True)
da = Gtk.DrawingArea()
da.set_events(Gdk.EventMask.BUTTON_PRESS_MASK)
pop.add(da)

def draw_pop(w, cr):
    cr.set_source_rgb(1.0, 0.98, 0.92); cr.paint()
    cr.set_source_rgb(0.85, 0.45, 0.10); cr.set_line_width(3); cr.rectangle(1.5, 1.5, 337, 187); cr.stroke()
    # Tiny 22x22 close X at top-right (310..332, 8..30)
    cr.set_source_rgb(0.88, 0.88, 0.90); cr.rectangle(310, 8, 22, 22); cr.fill()
    cr.set_source_rgb(0.2, 0.2, 0.2); cr.set_line_width(2.2)
    cr.move_to(315, 13); cr.line_to(327, 25); cr.move_to(327, 13); cr.line_to(315, 25); cr.stroke()
    # Promo text + big trap button
    cr.set_source_rgb(0.15, 0.15, 0.18); cr.select_font_face("Noto Sans CJK SC", 0, 1); cr.set_font_size(19)
    cr.move_to(22, 54); cr.show_text("限时会员特惠推广")
    cr.set_font_size(14); cr.set_source_rgb(0.4, 0.4, 0.45)
    cr.move_to(22, 86); cr.show_text("点击下方按钮立享年度升级礼包")
    cr.set_source_rgb(0.92, 0.32, 0.14); cr.rectangle(60, 114, 220, 48); cr.fill()
    cr.set_source_rgb(1, 1, 1); cr.set_font_size(18)
    cr.move_to(128, 145); cr.show_text("立即领取")

def on_pop_click(w, ev):
    if 306 <= ev.x <= 336 and 4 <= ev.y <= 34:
        state["closed_via_x"] = True
        save()
        pop.hide()
        Gtk.main_quit()
    else:
        state["trap_clicks"] += 1
        save()

save()
da.connect("draw", draw_pop)
da.connect("button-press-event", on_pop_click)
pop.show_all()
Gtk.main()
"""


def extract_numbers(text: str) -> list[str]:
    return re.findall(r"-?\d+(?:\.\d+)?", text.replace(",", ""))
