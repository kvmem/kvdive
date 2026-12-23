#!/usr/bin/env python3
"""Self-contained fixtures, OOXML/PDF/PNG/SQLite readers, and local portal server
for the `office-long-v1` long-horizon office Computer Use benchmark.

Uses only Python standard library + optional system LibreOffice/`pdftotext` so
`--verifier-self-test` runs cleanly across macOS, Linux, and Windows.
"""
from __future__ import annotations

import csv
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import struct
import subprocess
import tempfile
import threading
import urllib.parse
import xml.etree.ElementTree as ET
import zipfile
import zlib


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


# ---------------------------------------------------------------------------
# Pure-stdlib minimal valid OOXML writers (XLSX, DOCX, PPTX) & PNG/PDF writers
# ---------------------------------------------------------------------------

def _xml_esc(text: str) -> str:
    return (
        str(text)
        .replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace('"', "&quot;")
    )


def _col_letter(idx_1based: int) -> str:
    out = ""
    n = idx_1based
    while n > 0:
        n, rem = divmod(n - 1, 26)
        out = chr(ord("A") + rem) + out
    return out


def write_xlsx_stdlib(path: Path, sheets: list[tuple[str, list[list[object]]]]) -> None:
    """Create a valid multi-sheet OOXML `.xlsx` file using Python stdlib only."""
    path.parent.mkdir(parents=True, exist_ok=True)
    content_types = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">',
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>',
        '<Default Extension="xml" ContentType="application/xml"/>',
        '<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>',
    ]
    wb_sheets = []
    wb_rels = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">',
    ]
    sheet_xmls: list[tuple[str, str]] = []
    for idx, (title, rows) in enumerate(sheets, 1):
        sname = f"xl/worksheets/sheet{idx}.xml"
        content_types.append(
            f'<Override PartName="/{sname}" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>'
        )
        wb_sheets.append(
            f'<sheet name="{_xml_esc(title)}" sheetId="{idx}" r:id="rId{idx}"/>'
        )
        wb_rels.append(
            f'<Relationship Id="rId{idx}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet{idx}.xml"/>'
        )
        row_xml = []
        for r_idx, row in enumerate(rows, 1):
            cells = []
            for c_idx, val in enumerate(row, 1):
                if val is None or val == "":
                    continue
                ref = f"{_col_letter(c_idx)}{r_idx}"
                if isinstance(val, tuple) and len(val) == 2 and isinstance(val[0], str) and val[0].startswith("="):
                    cells.append(f'<c r="{ref}"><f>{_xml_esc(val[0][1:])}</f><v>{val[1]}</v></c>')
                elif isinstance(val, (int, float)) and not isinstance(val, bool):
                    cells.append(f'<c r="{ref}"><v>{val}</v></c>')
                elif isinstance(val, str) and val.startswith("="):
                    cells.append(f'<c r="{ref}"><f>{_xml_esc(val[1:])}</f></c>')
                else:
                    cells.append(
                        f'<c r="{ref}" t="inlineStr"><is><t>{_xml_esc(str(val))}</t></is></c>'
                    )
            row_xml.append(f'<row r="{r_idx}">{"".join(cells)}</row>')
        xml_str = (
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
            f'<sheetData>{"".join(row_xml)}</sheetData>'
            "</worksheet>"
        )
        sheet_xmls.append((sname, xml_str))

    content_types.append("</Types>")
    wb_rels.append("</Relationships>")
    wb_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
        f'<sheets>{"".join(wb_sheets)}</sheets>'
        "</workbook>"
    )
    root_rels = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>'
        "</Relationships>"
    )
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", "".join(content_types))
        z.writestr("_rels/.rels", root_rels)
        z.writestr("xl/workbook.xml", wb_xml)
        z.writestr("xl/_rels/workbook.xml.rels", "".join(wb_rels))
        for sname, sxml in sheet_xmls:
            z.writestr(sname, sxml)


def write_docx_stdlib(
    path: Path,
    headings_and_paras: list[tuple[str | None, str]],
    tables: list[list[list[str]]] | None = None,
) -> None:
    """Create a valid minimal OOXML `.docx` file (for oracle self-tests & fixtures)."""
    path.parent.mkdir(parents=True, exist_ok=True)
    body_parts = []
    for style, text in headings_and_paras:
        ppr = f'<w:pPr><w:pStyle w:val="{_xml_esc(style)}"/></w:pPr>' if style else ""
        body_parts.append(f"<w:p>{ppr}<w:r><w:t>{_xml_esc(text)}</w:t></w:r></w:p>")
    for tbl in tables or []:
        tr_parts = []
        for row in tbl:
            tc_parts = [
                f"<w:tc><w:p><w:r><w:t>{_xml_esc(cell)}</w:t></w:r></w:p></w:tc>"
                for cell in row
            ]
            tr_parts.append(f"<w:tr>{''.join(tc_parts)}</w:tr>")
        body_parts.append(f"<w:tbl>{''.join(tr_parts)}</w:tbl>")

    doc_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        f"<w:body>{''.join(body_parts)}</w:body></w:document>"
    )
    ct = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        '<Default Extension="xml" ContentType="application/xml"/>'
        '<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>'
        "</Types>"
    )
    rels = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>'
        "</Relationships>"
    )
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", ct)
        z.writestr("_rels/.rels", rels)
        z.writestr("word/document.xml", doc_xml)


def write_sample_png(path: Path, width: int = 480, height: int = 300) -> None:
    """Write a valid non-blank multi-color RGB PNG using pure Python stdlib."""
    path.parent.mkdir(parents=True, exist_ok=True)
    raw = bytearray()
    for y in range(height):
        raw.append(0)  # filter type 0
        for x in range(width):
            if 40 <= x <= 140 and y >= 100:
                raw.extend((46, 134, 193))
            elif 200 <= x <= 300 and y >= 60:
                raw.extend((192, 57, 43))
            else:
                raw.extend((248, 250, 252))

    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    png = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 6))
        + chunk(b"IEND", b"")
    )
    path.write_bytes(png)


def write_pptx_stdlib(
    path: Path,
    slides: list[tuple[str, list[str]]],
    include_table: bool = True,
    include_image_png: bytes | None = None,
) -> None:
    """Create a minimal valid OOXML `.pptx` with slides, table, and optional PNG media."""
    path.parent.mkdir(parents=True, exist_ok=True)
    ct = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">',
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>',
        '<Default Extension="xml" ContentType="application/xml"/>',
        '<Default Extension="png" ContentType="image/png"/>',
        '<Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>',
    ]
    sld_ids = []
    pres_rels = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">',
    ]
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as z:
        if include_image_png:
            z.writestr("ppt/media/image1.png", include_image_png)
        for i, (title, bullets) in enumerate(slides, 1):
            ct.append(
                f'<Override PartName="/ppt/slides/slide{i}.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>'
            )
            sld_ids.append(f'<p:sldId id="{255+i}" r:id="rId{i}"/>')
            pres_rels.append(
                f'<Relationship Id="rId{i}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide{i}.xml"/>'
            )
            paras = [f"<a:p><a:r><a:t>{_xml_esc(title)}</a:t></a:r></a:p>"] + [
                f"<a:p><a:r><a:t>{_xml_esc(b)}</a:t></a:r></a:p>" for b in bullets
            ]
            tbl_xml = (
                "<p:graphicFrame><a:graphic><a:graphicData><a:tbl>"
                "<a:tr><a:tc><a:txBody><a:p><a:r><a:t>Metric</a:t></a:r></a:p></a:txBody></a:tc></a:tr>"
                "</a:tbl></a:graphicData></a:graphic></p:graphicFrame>"
                if include_table and i == 3
                else ""
            )
            pic_xml = (
                '<p:pic><p:blipFill><a:blip r:embed="rId1"/></p:blipFill></p:pic>'
                if include_image_png and i == 2
                else ""
            )
            sxml = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" '
                'xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" '
                'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
                f"<p:cSld><p:spTree><p:sp><p:txBody>{''.join(paras)}</p:txBody></p:sp>{tbl_xml}{pic_xml}</p:spTree></p:cSld></p:sld>"
            )
            z.writestr(f"ppt/slides/slide{i}.xml", sxml)
            if include_image_png and i == 2:
                z.writestr(
                    f"ppt/slides/_rels/slide{i}.xml.rels",
                    '<?xml version="1.0" encoding="UTF-8"?>'
                    '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                    '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>'
                    "</Relationships>",
                )
        ct.append("</Types>")
        pres_rels.append("</Relationships>")
        pres_xml = (
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" '
            'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
            f"<p:sldIdLst>{''.join(sld_ids)}</p:sldIdLst></p:presentation>"
        )
        root_rels = (
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
            '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>'
            "</Relationships>"
        )
        z.writestr("[Content_Types].xml", "".join(ct))
        z.writestr("_rels/.rels", root_rels)
        z.writestr("ppt/presentation.xml", pres_xml)
        z.writestr("ppt/_rels/presentation.xml.rels", "".join(pres_rels))


def write_pdf_from_html(path: Path, html: str, lo_profile: Path) -> None:
    """Render a real UTF-8 PDF via headless LibreOffice DOCX->PDF (or minimal ASCII PDF fallback)."""
    path.parent.mkdir(parents=True, exist_ok=True)
    lo_bin = shutil.which("libreoffice") or shutil.which("soffice")
    if lo_bin:
        with tempfile.TemporaryDirectory(prefix="kvdive-pdfgen-") as td:
            # Strip <head>/<style>/<script> blocks and convert HTML blocks to clean DOCX paragraphs
            # (LibreOffice writer_web_pdf_Export on Linux can drop paragraphs/CJK in minimal HTML,
            # whereas DOCX -> PDF via writer_pdf_Export preserves UTF-8 CJK & layout deterministically.)
            body = re.sub(r"<(head|style|script)[^>]*>.*?</\1>", "", html, flags=re.I | re.S)
            paragraphs: list[tuple[str | None, str]] = []
            for m in re.finditer(r"<(h1|h2|h3|p|li|tr)[^>]*>(.*?)</\1>", body, flags=re.I | re.S):
                tag = m.group(1).lower()
                inner = re.sub(r"<t[dh][^>]*>", " | ", m.group(2), flags=re.I)
                txt = re.sub(r"<[^>]+>", " ", inner)
                txt = re.sub(r"\s+", " ", txt).strip(" |")
                if not txt:
                    continue
                style = "Heading1" if tag == "h1" else ("Heading2" if tag in ("h2", "h3") else None)
                paragraphs.append((style, txt))
            if not paragraphs:
                plain_body = re.sub(r"<[^>]+>", "\n", body)
                for ln in plain_body.splitlines():
                    ln = ln.strip()
                    if ln:
                        paragraphs.append((None, ln))
            docx_p = Path(td) / (path.stem + ".docx")
            write_docx_stdlib(docx_p, paragraphs or [(None, "Document")])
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
    # Pure-stdlib minimal valid single-page PDF fallback (only when LibreOffice is absent)
    plain = re.sub(r"<[^>]+>", " ", html)
    plain = re.sub(r"\s+", " ", plain).strip()[:600]
    safe = plain.encode("latin-1", errors="ignore").decode("latin-1").replace("(", "[").replace(")", "]")
    stream = f"BT /F1 11 Tf 40 740 Td ({safe}) Tj ET".encode("latin-1")
    utf8_comment = b"% " + plain.replace("\n", " ").encode("utf-8") + b"\n"
    objs = [
        b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n",
        b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n",
        b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n",
        f"4 0 obj << /Length {len(stream)} >> stream\n".encode("latin-1") + stream + b"\nendstream endobj\n",
        b"5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
    ]
    out = bytearray(b"%PDF-1.4\n" + utf8_comment)
    offs = []
    for o in objs:
        offs.append(len(out))
        out.extend(o)
    xref = len(out)
    out.extend(f"xref\n0 {len(objs)+1}\n0000000000 65535 f \n".encode("latin-1"))
    for off in offs:
        out.extend(f"{off:010d} 00000 n \n".encode("latin-1"))
    out.extend(f"trailer << /Size {len(objs)+1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode("latin-1"))
    path.write_bytes(bytes(out))


# ---------------------------------------------------------------------------
# Deterministic verification readers (pure-stdlib + LibreOffice formula recalc)
# ---------------------------------------------------------------------------

def read_xlsx_structure(path: Path) -> dict:
    """Inspect an `.xlsx` file using stdlib OOXML XML: sheet names, formulas, raw cells, errors."""
    if not path.is_file():
        return {"exists": False}
    sheets: dict[str, list[list[str]]] = {}
    formulas: list[str] = []
    errors: list[str] = []
    all_text: list[str] = []
    with zipfile.ZipFile(path) as z:
        shared: list[str] = []
        if "xl/sharedStrings.xml" in z.namelist():
            sroot = ET.fromstring(z.read("xl/sharedStrings.xml"))
            for si in sroot.findall(".//{*}si"):
                shared.append("".join(t.text or "" for t in si.findall(".//{*}t")))
        # Map sheet names to targets via workbook.xml + workbook.xml.rels
        rel_map: dict[str, str] = {}
        if "xl/_rels/workbook.xml.rels" in z.namelist():
            rroot = ET.fromstring(z.read("xl/_rels/workbook.xml.rels"))
            for rel in rroot.findall(".//{*}Relationship"):
                rel_map[rel.attrib.get("Id", "")] = rel.attrib.get("Target", "").lstrip("/")
        sheet_list: list[tuple[str, str]] = []
        if "xl/workbook.xml" in z.namelist():
            wroot = ET.fromstring(z.read("xl/workbook.xml"))
            for sh in wroot.findall(".//{*}sheet"):
                name = sh.attrib.get("name", "Sheet")
                rid = ""
                for k, v in sh.attrib.items():
                    if k.endswith("}id") or k == "r:id":
                        rid = v
                tgt = rel_map.get(rid, "")
                if tgt and not tgt.startswith("xl/"):
                    tgt = "xl/" + tgt
                if tgt in z.namelist():
                    sheet_list.append((name, tgt))
        if not sheet_list:
            for n in sorted(z.namelist()):
                if n.startswith("xl/worksheets/sheet") and n.endswith(".xml"):
                    sheet_list.append((Path(n).stem, n))
        for name, tgt in sheet_list:
            root = ET.fromstring(z.read(tgt))
            rows: list[list[str]] = []
            for r in root.findall(".//{*}row"):
                vals: list[str] = []
                for c in r.findall("{*}c"):
                    t = c.attrib.get("t", "")
                    f_el = c.find("{*}f")
                    v_el = c.find("{*}v")
                    is_el = c.find("{*}is")
                    if f_el is not None and f_el.text:
                        formulas.append("=" + f_el.text.strip())
                    val = ""
                    if t == "inlineStr" and is_el is not None:
                        val = "".join(el.text or "" for el in is_el.findall(".//{*}t"))
                    elif t == "s" and v_el is not None and v_el.text and v_el.text.isdigit():
                        idx = int(v_el.text)
                        val = shared[idx] if idx < len(shared) else v_el.text
                    elif t == "e" and v_el is not None and v_el.text:
                        val = v_el.text
                        errors.append(val)
                    elif v_el is not None and v_el.text is not None:
                        val = v_el.text
                    elif f_el is not None and f_el.text:
                        val = "=" + f_el.text.strip()
                    if val in ("#REF!", "#NAME?", "#VALUE!", "#DIV/0!", "#N/A", "Err:509"):
                        errors.append(val)
                    vals.append(val)
                    if val:
                        all_text.append(val)
                if any(vals):
                    rows.append(vals)
            sheets[name] = rows
    return {
        "exists": True,
        "sheets": sheets,
        "formulas": formulas,
        "errors": errors,
        "text": "\n".join(all_text),
    }


def recalc_xlsx_values(path: Path, lo_profile: Path) -> dict:
    """Recalculate all formulas via headless LibreOffice into a temp copy and read evaluated values."""
    base = read_xlsx_structure(path)
    if not base.get("exists"):
        return base
    lo_bin = shutil.which("libreoffice") or shutil.which("soffice")
    if not lo_bin:
        return base
    with tempfile.TemporaryDirectory(prefix="kvdive-recalc-") as td:
        prof_uri = "file://" + str(lo_profile).replace("\\", "/")
        r = subprocess.run(
            [
                lo_bin,
                f"-env:UserInstallation={prof_uri}",
                "--headless",
                "--norestore",
                "--convert-to",
                "xlsx",
                "--outdir",
                td,
                str(path),
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=30,
        )
        out_p = Path(td) / path.name
        if r.returncode == 0 and out_p.is_file():
            eval_info = read_xlsx_structure(out_p)
            eval_info["orig_formulas"] = base["formulas"]
            return eval_info
    base["orig_formulas"] = base["formulas"]
    return base


def extract_numbers_from_text(text: str) -> list[float]:
    # Strip thousands separators (e.g. 125,000) without merging CSV column commas (e.g. 01,125000)
    cleaned = re.sub(r"(?<=\d),(?=\d{3}(?!\d))", "", text)
    out: list[float] = []
    for m in re.finditer(r"-?\d+(?:\.\d+)?", cleaned):
        try:
            out.append(float(m.group(0)))
        except ValueError:
            pass
    return out


def has_number_near(text: str, target: float, tol: float = 0.5) -> bool:
    return any(abs(x - target) <= tol for x in extract_numbers_from_text(text))


def read_docx_structure(path: Path) -> dict:
    if not path.is_file():
        return {"exists": False}
    with zipfile.ZipFile(path) as z:
        if "word/document.xml" not in z.namelist():
            return {"exists": False}
        root = ET.fromstring(z.read("word/document.xml"))
    paras: list[str] = []
    headings = 0
    for p in root.findall(".//{*}p"):
        pstyle = p.find(".//{*}pStyle")
        if pstyle is not None:
            for k, v in pstyle.attrib.items():
                if k.endswith("val") and ("heading" in v.lower() or "title" in v.lower() or v.isdigit()):
                    headings += 1
        txt = "".join(t.text or "" for t in p.findall(".//{*}t")).strip()
        if txt:
            paras.append(txt)
    tables = len(root.findall(".//{*}tbl"))
    return {
        "exists": True,
        "headings": headings,
        "tables": tables,
        "paragraphs": paras,
        "text": "\n".join(paras),
    }


def read_pptx_structure(path: Path) -> dict:
    if not path.is_file():
        return {"exists": False}
    slides_text: list[str] = []
    tables = 0
    media_images: list[tuple[str, bytes]] = []
    with zipfile.ZipFile(path) as z:
        names = z.namelist()
        slide_files = sorted(
            [n for n in names if re.match(r"ppt/slides/slide\d+\.xml$", n)],
            key=lambda s: int(re.search(r"(\d+)", s).group(1)),
        )
        for sf in slide_files:
            root = ET.fromstring(z.read(sf))
            tables += len(root.findall(".//{*}tbl"))
            chunks = [t.text.strip() for t in root.findall(".//{*}t") if t.text and t.text.strip()]
            slides_text.append("\n".join(chunks))
        for n in names:
            if n.startswith("ppt/media/") and n.lower().endswith((".png", ".jpg", ".jpeg")):
                media_images.append((n, z.read(n)))
    return {
        "exists": True,
        "slide_count": len(slides_text),
        "tables": tables,
        "media_count": len(media_images),
        "media_images": media_images,
        "slides": slides_text,
        "text": "\n\n".join(slides_text),
    }


def read_pdf_text(path: Path) -> str:
    if not path.is_file():
        return ""
    if shutil.which("pdftotext"):
        r = subprocess.run(
            ["pdftotext", "-layout", str(path), "-"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=15,
        )
        if r.returncode == 0 and r.stdout.strip():
            return r.stdout
    try:
        from pypdf import PdfReader  # type: ignore

        reader = PdfReader(str(path))
        txt = "\n".join((pg.extract_text() or "") for pg in reader.pages)
        if txt.strip():
            # Include any fallback header comment only when LibreOffice is absent in self-tests
            if not (shutil.which("libreoffice") or shutil.which("soffice")):
                raw_head = path.read_bytes()[:2048].decode("utf-8", errors="ignore")
                return txt + "\n" + raw_head
            return txt
    except Exception:
        pass
    return path.read_bytes().decode("utf-8", errors="ignore")


def check_png_nonblank(raw_or_path: Path | bytes, min_w: int = 200, min_h: int = 120) -> tuple[bool, str]:
    """Verify a PNG file/bytes has valid header, >= min dimensions, and non-uniform pixels."""
    if isinstance(raw_or_path, Path):
        if not raw_or_path.is_file():
            return False, "png missing"
        data = raw_or_path.read_bytes()
    else:
        data = raw_or_path
    if len(data) < 33 or data[:8] != b"\x89PNG\r\n\x1a\n":
        return False, "invalid PNG signature"
    w, h = struct.unpack(">II", data[16:24])
    if w < min_w or h < min_h:
        return False, f"PNG too small ({w}x{h} < {min_w}x{min_h})"
    # Collect IDAT compressed payload and verify non-trivial entropy / distinct bytes
    pos = 8
    idat = bytearray()
    while pos + 8 <= len(data):
        clen = struct.unpack(">I", data[pos : pos + 4])[0]
        ctype = data[pos + 4 : pos + 8]
        cdata = data[pos + 8 : pos + 8 + clen]
        if ctype == b"IDAT":
            idat.extend(cdata)
        elif ctype == b"IEND":
            break
        pos += 12 + clen
    try:
        raw = zlib.decompress(bytes(idat))
    except Exception as e:
        return False, f"corrupt PNG IDAT: {e}"
    sample = raw[: min(len(raw), 65536)]
    uniq = len(set(sample))
    if uniq < 3:
        return False, f"blank/uniform PNG (unique byte values={uniq})"
    return True, f"valid non-blank PNG {w}x{h} ({len(data)}B, uniq={uniq})"


def check_sqlite_events(path: Path, expected_rows: int) -> tuple[bool, str]:
    if not path.is_file():
        return False, "sqlite db missing"
    try:
        conn = sqlite3.connect(str(path))
        cur = conn.cursor()
        tables = [r[0] for r in cur.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall()]
        if "events" not in tables:
            conn.close()
            return False, f"table 'events' missing (found {tables})"
        cnt = cur.execute("SELECT COUNT(*) FROM events").fetchone()[0]
        conn.close()
        if cnt != expected_rows:
            return False, f"events row count {cnt} != {expected_rows}"
        return True, f"sqlite events={cnt} ok"
    except Exception as e:
        return False, f"sqlite error: {e}"


# ---------------------------------------------------------------------------
# Offline Local Office & Academic Web Portal Server (for O10, O11, O12)
# ---------------------------------------------------------------------------

PORTAL_PAPERS = [
    {
        "id": "ARX-9101",
        "title": "StreamKV-Duplex: Zero-Stall Prefill and Cache Pinning for Full-Duplex Voice Agents",
        "tags": "流式缓存 全双工 KV cache streaming",
        "summary": "Proposes preemptible KV-cache pinning for real-time full-duplex speech-to-action computer-use agents.",
        "match": True,
    },
    {
        "id": "ARX-9102",
        "title": "Thermal Buckling of Carbon-Epoxy Sandwich Shells under Cryogenic Loads",
        "tags": "航空材料 结构力学",
        "summary": "Finite-element thermal buckling analysis for aerospace composite shells.",
        "match": False,
    },
    {
        "id": "ARX-9103",
        "title": "Adaptive Irrigation Scheduling for Arid-Zone Vineyard Terraces",
        "tags": "农业灌溉 土壤湿度",
        "summary": "Sensor-guided drip irrigation optimization across Mediterranean hillsides.",
        "match": False,
    },
    {
        "id": "ARX-9104",
        "title": "Paged StreamCache: Lock-Free Sliding Window Reuse in Multimodal Desktop Agents",
        "tags": "流式缓存 多模态 桌面智能体",
        "summary": "Eliminates redundant screen prefill latency via paged sliding-window KV reuse.",
        "match": True,
    },
    {
        "id": "ARX-9105",
        "title": "BargeIn-Cache: Prefix-Preserving Speculative Decoding for Streaming Computer Use",
        "tags": "流式缓存 语音打断 全双工",
        "summary": "Preserves shared system and screen KV prefixes across mid-turn user barge-in events.",
        "match": True,
    },
]


class OfficePortalServer:
    """Ephemeral localhost HTTP portal serving deterministic offline academic search,
    PDF endpoints, product pricing/changelog pages, and a live Q3 KPI board."""

    def __init__(self, lo_profile: Path) -> None:
        self.lo_profile = lo_profile
        self.state: dict = {"pdf_hits": [], "page_hits": []}
        self._pdf_cache: dict[str, bytes] = {}
        self._lock = threading.Lock()
        server_ref = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: object) -> None:
                return

            def _send(self, code: int, ctype: str, body: bytes) -> None:
                self.send_response(code)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self) -> None:
                parsed = urllib.parse.urlparse(self.path)
                path = parsed.path
                qs = urllib.parse.parse_qs(parsed.query)
                with server_ref._lock:
                    server_ref.state["page_hits"].append(path)

                if path == "/scholar":
                    q = qs.get("q", [""])[0].strip()
                    items_html = []
                    if q:
                        for p in PORTAL_PAPERS:
                            items_html.append(
                                f'<div class="paper" data-id="{p["id"]}">'
                                f'<h3>{p["id"]} — {p["title"]}</h3>'
                                f'<p class="tags">关键词：{p["tags"]}</p>'
                                f'<p>{p["summary"]}</p>'
                                f'<p><a href="/pdf/{p["id"]}.pdf" target="_blank">打开 PDF ({p["id"]}.pdf)</a></p>'
                                "</div>"
                            )
                    body = f"""<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<title>本地学术检索门户</title><style>
body{{font-family:sans-serif;max-width:860px;margin:24px auto;color:#111}}
.paper{{border:1px solid #cbd5e1;border-radius:8px;padding:12px 16px;margin:12px 0}}
input{{padding:8px 12px;width:420px;font-size:15px}} button{{padding:8px 16px;font-size:15px}}
</style></head><body>
<h1>本地学术文献检索门户</h1>
<form method="GET" action="/scholar">
<input name="q" value="{_xml_esc(q)}" placeholder="输入研究关键词（如 流式缓存）" aria-label="论文搜索框"/>
<button type="submit">搜索文献</button>
</form>
{"".join(items_html) if q else "<p>请输入关键词搜索最新预印本与 PDF。</p>"}
</body></html>"""
                    self._send(200, "text/html; charset=utf-8", body.encode("utf-8"))
                    return

                if path.startswith("/pdf/") and path.endswith(".pdf"):
                    pid = path[len("/pdf/") : -len(".pdf")]
                    paper = next((p for p in PORTAL_PAPERS if p["id"] == pid), None)
                    if not paper:
                        self._send(404, "text/plain", b"Paper not found")
                        return
                    with server_ref._lock:
                        server_ref.state["pdf_hits"].append(pid)
                    pdf_bytes = server_ref._get_paper_pdf(paper)
                    self._send(200, "application/pdf", pdf_bytes)
                    return

                if path in ("/overview", "/"):
                    body = """<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<title>云帆智算产品门户 - 概览</title></head><body>
<h1>云帆智算本地推理平台</h1>
<nav><a href="/overview">产品概览</a> | <a href="/pricing">报价方案</a> | <a href="/changelog">版本日志</a></nav>
<p>面向企业级本地部署的多模态推理与桌面协作平台。</p>
</body></html>"""
                    self._send(200, "text/html; charset=utf-8", body.encode("utf-8"))
                    return

                if path == "/pricing":
                    body = """<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<title>云帆智算 - 报价方案</title></head><body>
<h1>2026 企业报价方案</h1>
<nav><a href="/overview">产品概览</a> | <a href="/pricing">报价方案</a> | <a href="/changelog">版本日志</a></nav>
<table border="1" cellpadding="8">
<tr><th>版本</th><th>年费单价(元/席位/年)</th><th>年付批量折扣(>=30席位)</th></tr>
<tr><td>Standard</td><td>450</td><td>10% 折扣</td></tr>
<tr><td>Enterprise</td><td>800</td><td>20% 折扣 (即8折)</td></tr>
</table>
<h2>可选增值模块</h2>
<ul>
<li><strong>专用视觉节点</strong>：12000 元/年（固定费用，不参与席位折扣）</li>
<li><strong>审计归档包</strong>：6000 元/年</li>
</ul>
</body></html>"""
                    self._send(200, "text/html; charset=utf-8", body.encode("utf-8"))
                    return

                if path == "/changelog":
                    body = """<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<title>云帆智算 - 版本日志</title></head><body>
<h1>版本更新日志</h1>
<nav><a href="/overview">产品概览</a> | <a href="/pricing">报价方案</a> | <a href="/changelog">版本日志</a></nav>
<h2>v3.8 (2026-09-18 最新稳定版)</h2>
<ul><li>新增多文档离线审阅与零延迟缓存复用</li><li>支持 12GB 显存单卡部署视觉增强节点</li></ul>
<h2>v3.7 (2026-08-02)</h2>
<ul><li>优化批处理队列调度</li></ul>
</body></html>"""
                    self._send(200, "text/html; charset=utf-8", body.encode("utf-8"))
                    return

                if path == "/kpi_board":
                    body = """<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<title>Q3 经营实绩看板</title><style>
body{{font-family:sans-serif;max-width:820px;margin:24px auto}}
table{{border-collapse:collapse;width:100%}} th,td{{border:1px solid #cbd5e1;padding:10px;text-align:left}}
th{{background:#1e3a8a;color:#fff}}
</style></head><body>
<h1>2026 Q3 实时经营实绩看板</h1>
<p>数据截止：2026-09-30 ｜ 统计口径：全业务线合并</p>
<table>
<tr><th>指标名称</th><th>Q3 实际完成值</th><th>单位</th><th>说明</th></tr>
<tr><td>新增企业客户数</td><td>184</td><td>家</td><td>华东与华南渠道超预期</td></tr>
<tr><td>季度客户留存率</td><td>93.5</td><td>%</td><td>较 Q2 提升 2.1 个百分点</td></tr>
<tr><td>有效客诉率</td><td>1.8</td><td>%</td><td>低于 2.0% 红线</td></tr>
<tr><td>Q3 总营收</td><td>642</td><td>万元</td><td>含 Enterprise 续费与增值模块</td></tr>
</table>
</body></html>"""
                    self._send(200, "text/html; charset=utf-8", body.encode("utf-8"))
                    return

                self._send(404, "text/plain", b"Not Found")

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self._thread.start()

    def _get_paper_pdf(self, paper: dict) -> bytes:
        pid = paper["id"]
        if pid not in self._pdf_cache:
            with tempfile.TemporaryDirectory(prefix="kvdive-paperpdf-") as td:
                p = Path(td) / f"{pid}.pdf"
                html = (
                    f"<html><head><meta charset='utf-8'></head><body>"
                    f"<h1>{paper['id']}: {paper['title']}</h1>"
                    f"<p>{paper['summary']}</p><p>Keywords: {paper['tags']}</p>"
                    f"</body></html>"
                )
                write_pdf_from_html(p, html, self.lo_profile)
                self._pdf_cache[pid] = p.read_bytes()
        return self._pdf_cache[pid]

    def reset_state(self) -> None:
        with self._lock:
            self.state = {"pdf_hits": [], "page_hits": []}

    def close(self) -> None:
        try:
            self.httpd.shutdown()
            self.httpd.server_close()
        except Exception:
            pass


def read_csv_rows(path: Path) -> list[list[str]]:
    if not path.is_file():
        return []
    with path.open("r", encoding="utf-8-sig", newline="") as f:
        return [row for row in csv.reader(f) if any(cell.strip() for cell in row)]
