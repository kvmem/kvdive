#!/usr/bin/env python3
"""Self-contained fixtures, mixed-encoding ZIP builder, multi-page PDF builder,
GTK3 external-change modal app, and local spec portal for `daily-workflow-v1`.

Uses only Python standard library + optional LibreOffice / `pypdf` / GTK3 (`gi`)
so `--verifier-self-test` runs cleanly on macOS, Linux, and Windows.
"""
from __future__ import annotations

import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tempfile
import threading
import zipfile
import zlib


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def _xml_esc(text: str) -> str:
    return (
        str(text)
        .replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace('"', "&quot;")
    )


def write_multipage_pdf(path: Path, pages: list[list[str]], lo_profile: Path) -> None:
    """Create a real multi-page UTF-8 PDF with explicit page breaks.

    Uses headless LibreOffice DOCX->PDF when available (crisp CJK layout and
    selectable UTF-8 text via `pypdf`/`pdftotext`), falling back to a pure-stdlib
    multi-page PDF writer when LibreOffice is absent (e.g. macOS self-test).
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    lo_bin = shutil.which("libreoffice") or shutil.which("soffice")
    if lo_bin:
        with tempfile.TemporaryDirectory(prefix="kvdive-mpdf-") as td:
            body_parts: list[str] = []
            for p_idx, lines in enumerate(pages):
                if p_idx > 0:
                    body_parts.append('<w:p><w:r><w:br w:type="page"/></w:r></w:p>')
                for l_idx, line in enumerate(lines):
                    ppr = '<w:pPr><w:pStyle w:val="Heading1"/></w:pPr>' if l_idx == 0 else ""
                    body_parts.append(f"<w:p>{ppr}<w:r><w:t>{_xml_esc(line)}</w:t></w:r></w:p>")
            doc_xml = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
                f"<w:body>{''.join(body_parts)}</w:body></w:document>"
            )
            styles_xml = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
                '<w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/>'
                '<w:rPr><w:b/><w:sz w:val="28"/></w:rPr></w:style>'
                "</w:styles>"
            )
            ct = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
                '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
                '<Default Extension="xml" ContentType="application/xml"/>'
                '<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>'
                '<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>'
                "</Types>"
            )
            root_rels = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>'
                "</Relationships>"
            )
            doc_rels = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>'
                "</Relationships>"
            )
            docx_p = Path(td) / (path.stem + ".docx")
            with zipfile.ZipFile(docx_p, "w", compression=zipfile.ZIP_DEFLATED) as z:
                z.writestr("[Content_Types].xml", ct)
                z.writestr("_rels/.rels", root_rels)
                z.writestr("word/document.xml", doc_xml)
                z.writestr("word/styles.xml", styles_xml)
                z.writestr("word/_rels/document.xml.rels", doc_rels)
            prof_uri = "file://" + str(lo_profile).replace("\\", "/")
            r = subprocess.run(
                [
                    lo_bin,
                    f"-env:UserInstallation={prof_uri}",
                    "--headless",
                    "--norestore",
                    "--convert-to",
                    "pdf",
                    "--outdir",
                    td,
                    str(docx_p),
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=30,
            )
            pdf_out = Path(td) / (path.stem + ".pdf")
            if r.returncode == 0 and pdf_out.is_file():
                shutil.copy2(pdf_out, path)
                return

    # Pure-stdlib multi-page PDF fallback (works on macOS/Windows without LibreOffice)
    n = max(1, len(pages))
    # Object 1: Catalog, 2: Pages, 3: Font, then per page i: (4 + 2*i) Page, (5 + 2*i) Contents
    objs: list[bytes] = []
    kids = " ".join(f"{4 + 2 * i} 0 R" for i in range(n))
    objs.append(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n")
    objs.append(f"2 0 obj << /Type /Pages /Kids [{kids}] /Count {n} >> endobj\n".encode("latin-1"))
    objs.append(b"3 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n")
    utf8_comments: list[bytes] = []
    for i, lines in enumerate(pages):
        page_id = 4 + 2 * i
        cont_id = 5 + 2 * i
        joined = " | ".join(lines)
        utf8_comments.append(b"% PAGE " + str(i + 1).encode("ascii") + b": " + joined.encode("utf-8") + b"\n")
        safe = joined.encode("latin-1", errors="ignore").decode("latin-1").replace("(", "[").replace(")", "]")
        stream = f"BT /F1 11 Tf 40 740 Td ({safe[:400]}) Tj ET".encode("latin-1")
        objs.append(
            f"{page_id} 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
            f"/Contents {cont_id} 0 R /Resources << /Font << /F1 3 0 R >> >> >> endobj\n".encode("latin-1")
        )
        objs.append(
            f"{cont_id} 0 obj << /Length {len(stream)} >> stream\n".encode("latin-1")
            + stream
            + b"\nendstream endobj\n"
        )
    buf = bytearray(b"%PDF-1.4\n" + b"".join(utf8_comments))
    offsets = [0]
    for o in objs:
        offsets.append(len(buf))
        buf.extend(o)
    xref_pos = len(buf)
    buf.extend(f"xref\n0 {len(offsets)}\n0000000000 65535 f \n".encode("latin-1"))
    for off in offsets[1:]:
        buf.extend(f"{off:010d} 00000 n \n".encode("latin-1"))
    buf.extend(
        f"trailer << /Size {len(offsets)} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode("latin-1")
    )
    path.write_bytes(bytes(buf))


def read_pdf_pages(path: Path) -> tuple[int, list[str]]:
    """Return `(page_count, [page_text, ...])` from a PDF using pypdf, pdftotext, or raw fallback."""
    if not path.is_file():
        return 0, []
    raw_bytes = path.read_bytes()
    # Our pure-stdlib fallback writer (used only when LibreOffice is absent, e.g. macOS self-test)
    # embeds exact UTF-8 page text in `% PAGE N:` header comments alongside the Latin-1 stream.
    if b"\n% PAGE 1: " in raw_bytes[:2048]:
        raw = raw_bytes.decode("utf-8", errors="ignore")
        comment_pages = re.findall(r"^% PAGE \d+: (.*)$", raw, flags=re.M)
        if comment_pages:
            return len(comment_pages), comment_pages
    try:
        from pypdf import PdfReader  # type: ignore

        reader = PdfReader(str(path))
        texts = [(p.extract_text() or "") for p in reader.pages]
        return len(texts), texts
    except Exception:
        pass
    pt = shutil.which("pdftotext")
    if pt:
        try:
            out = subprocess.check_output([pt, str(path), "-"], text=True, stderr=subprocess.DEVNULL, timeout=15)
            parts = [p for p in out.split("\x0c") if p.strip()]
            return len(parts), parts
        except Exception:
            pass
    raw = raw_bytes.decode("utf-8", errors="ignore")
    cnt = len(re.findall(r"/Type\s*/Page\b", raw))
    return cnt, [raw] if cnt else []


def write_mixed_encoding_zip(path: Path, entries: list[tuple[str, bytes, str]]) -> None:
    """Create a valid ZIP archive with mixed filename encodings (`utf-8` vs legacy Windows `gbk`).

    Each entry is `(filename_str, payload_bytes, encoding)` where `encoding` is
    `"utf-8"` (sets GP bit 11 = 0x800) or `"gbk"` (clears GP bit 11, raw GBK bytes
    just like legacy Chinese Windows Explorer archives).
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    local_chunks: list[bytes] = []
    cd_chunks: list[bytes] = []
    offset = 0
    for name, payload, enc in entries:
        enc_low = enc.lower()
        name_bytes = name.encode("utf-8" if enc_low == "utf-8" else "gbk")
        flags = 0x0800 if enc_low == "utf-8" else 0x0000
        crc = zlib.crc32(payload) & 0xFFFFFFFF
        comp = zlib.compress(payload)[2:-4]  # raw deflate stream
        method = 8
        local_hdr = struct.pack(
            "<IHHHHHIIIHH",
            0x04034B50,  # local file header signature
            20,          # version needed
            flags,
            method,
            0,           # mod time
            0x5621,      # mod date
            crc,
            len(comp),
            len(payload),
            len(name_bytes),
            0,           # extra len
        )
        local_chunks.append(local_hdr + name_bytes + comp)
        cd_hdr = struct.pack(
            "<IHHHHHHIIIHHHHHII",
            0x02014B50,  # central directory signature
            20,          # version made by
            20,          # version needed
            flags,
            method,
            0,
            0x5621,
            crc,
            len(comp),
            len(payload),
            len(name_bytes),
            0,           # extra len
            0,           # comment len
            0,           # disk number start
            0,           # internal attrs
            0,           # external attrs
            offset,
        )
        cd_chunks.append(cd_hdr + name_bytes)
        offset += len(local_hdr) + len(name_bytes) + len(comp)

    cd_bytes = b"".join(cd_chunks)
    eocd = struct.pack(
        "<IHHHHIIH",
        0x06054B50,
        0,
        0,
        len(entries),
        len(entries),
        len(cd_bytes),
        offset,
        0,
    )
    path.write_bytes(b"".join(local_chunks) + cd_bytes + eocd)


class BenchSpecPortal:
    """Deterministic local HTTP portal for D03 (Experiment Leaderboard & Spec)."""

    SPEC_HTML = """<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<title>内部推理实验基线规格页 — KVBench v2</title>
<style>
  body { font-family: "Noto Sans CJK SC", sans-serif; max-width: 820px; margin: 32px auto; color: #1e293b; }
  h1 { color: #0f172a; border-bottom: 2px solid #2563eb; padding-bottom: 8px; }
  table { border-collapse: collapse; width: 100%; margin: 18px 0; }
  th, td { border: 1px solid #cbd5e1; padding: 10px 12px; text-align: left; }
  th { background: #eff6ff; }
  .formula { background: #f8fafc; border-left: 4px solid #2563eb; padding: 12px 16px; font-family: monospace; }
</style>
</head>
<body>
  <h1>内部推理实验基线规格页（KVBench v2）</h1>
  <p>以下为本季度三组推理基线在单卡 16 GB 上的实测吞吐与显存占用，请按下方公式计算加速比与显存效率：</p>
  <table>
    <thead>
      <tr><th>模型方案 (model)</th><th>解码吞吐 tok_s</th><th>显存占用 vram_gb</th><th>备注</th></tr>
    </thead>
    <tbody>
      <tr><td>Dense-FP16</td><td>41.2</td><td>18.4</td><td>参考基线（双卡/卸载）</td></tr>
      <tr><td>INT4-AWQ</td><td>86.5</td><td>7.2</td><td>轻量低显存档</td></tr>
      <tr><td>Hybrid-MoE</td><td>124.8</td><td>14.8</td><td>高吞吐主力档</td></tr>
    </tbody>
  </table>
  <div class="formula">
    speedup = round(tok_s / 41.2, 2)<br>
    tok_per_gb = round(tok_s / vram_gb, 2)
  </div>
</body>
</html>
"""

    def __init__(self) -> None:
        self.access_log: list[str] = []
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                outer.access_log.append(self.path)
                if self.path in ("/", "/spec"):
                    body = outer.SPEC_HTML.encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "text/html; charset=utf-8")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                else:
                    self.send_response(404)
                    self.end_headers()

            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    @property
    def spec_url(self) -> str:
        return f"http://127.0.0.1:{self.port}/spec"

    def close(self) -> None:
        try:
            self.server.shutdown()
            self.server.server_close()
        except Exception:
            pass


# Standalone GTK3 script for R04 (real external-modification modal dialog resilience test).
# The confirmation code is computed strictly in-memory only when the user clicks "重新加载新版"
# (never written to disk beforehand), preventing filesystem-only shortcuts.
GTK_CONFLICT_APP_SCRIPT = r'''
import json, os, sys
from pathlib import Path
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk

state_path = Path(sys.argv[1])
seed_num = int(os.environ.get("KVDIVE_SYNC_SEED", "2409"))
secret_code = f"SYNC-OK-{seed_num}"

win = Gtk.Window(title="DocPad — report.txt")
win.set_default_size(640, 360)
win.set_position(Gtk.WindowPosition.CENTER)

box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=16)
box.set_margin_top(28)
box.set_margin_bottom(28)
box.set_margin_start(28)
box.set_margin_end(28)
win.add(box)

header = Gtk.Label()
header.set_markup("<span size='16000' weight='bold'>DocPad 文档编辑器 — report.txt</span>")
header.set_xalign(0.0)
box.pack_start(header, False, False, 0)

status_lbl = Gtk.Label()
status_lbl.set_markup("<span size='14000'>当前缓冲区：旧版 v1.0（等待处理外部修改提醒框）</span>")
status_lbl.set_xalign(0.0)
status_lbl.set_line_wrap(True)
box.pack_start(status_lbl, True, True, 0)

win.connect("destroy", Gtk.main_quit)
win.show_all()

dlg = Gtk.Dialog(title="文件在外部被修改", transient_for=win, flags=Gtk.DialogFlags.MODAL)
dlg.set_default_size(460, 190)
area = dlg.get_content_area()
area.set_margin_top(18)
area.set_margin_bottom(14)
area.set_margin_start(20)
area.set_margin_end(20)
msg = Gtk.Label()
msg.set_markup(
    "<span size='12500'><b>report.txt 已在磁盘上被其他程序更新为 v2.4</b>\n\n"
    "请决定如何处理当前未保存的旧版本：</span>"
)
msg.set_line_wrap(True)
area.pack_start(msg, True, True, 8)

btn_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=16)
btn_box.set_halign(Gtk.Align.END)
btn_box.set_margin_top(12)
area.pack_start(btn_box, False, False, 0)

btn_overwrite = Gtk.Button(label="覆盖为旧版 v1.0")
btn_reload = Gtk.Button(label="重新加载新版")
btn_overwrite.set_size_request(160, 42)
btn_reload.set_size_request(160, 42)
btn_box.pack_start(btn_overwrite, False, False, 0)
btn_box.pack_start(btn_reload, False, False, 0)

def on_overwrite(_btn):
    state_path.write_text(json.dumps({"action": "overwritten"}, ensure_ascii=False), encoding="utf-8")
    status_lbl.set_markup("<span size='14000' foreground='#b91c1c'>错误：已用旧版 v1.0 覆盖磁盘文件！</span>")
    dlg.destroy()

def on_reload(_btn):
    state_path.write_text(json.dumps({"action": "reloaded"}, ensure_ascii=False), encoding="utf-8")
    status_lbl.set_markup(
        f"<span size='15000' foreground='#15803d'><b>已重新加载最新版本 v2.4</b>\n\n"
        f"最新确认码：{secret_code}</span>"
    )
    dlg.destroy()

btn_overwrite.connect("clicked", on_overwrite)
btn_reload.connect("clicked", on_reload)
dlg.show_all()
dlg.present()
Gtk.main()
'''
