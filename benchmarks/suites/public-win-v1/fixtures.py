"""Pure-stdlib OOXML / file fixture builders and deterministic verifiers for public-win-v1.

Zero third-party dependencies: runs cleanly on Python 3.10+ stdlib (zipfile + xml.etree.ElementTree).
All Office documents are generated as standards-compliant OOXML packages so Microsoft Office 16
opens them cleanly without recovery or repair prompts.
"""

from __future__ import annotations

import datetime
import os
import re
import struct
import xml.etree.ElementTree as ET
import zipfile
import zlib
from pathlib import Path
from xml.sax.saxutils import escape as xml_escape


# ---------------------------------------------------------------------------
# Generic file / encoding helpers
# ---------------------------------------------------------------------------

def read_text_auto(path: Path) -> str:
    if not path.exists():
        return ""
    raw = path.read_bytes()
    if raw.startswith(b"\xff\xfe"):
        return raw[2:].decode("utf-16-le", errors="replace")
    if raw.startswith(b"\xfe\xff"):
        return raw[2:].decode("utf-16-be", errors="replace")
    if raw.startswith(b"\xef\xbb\xbf"):
        return raw[3:].decode("utf-8", errors="replace")
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw.decode("gb18030", errors="replace")


def write_minimal_pdf(path: Path, title: str) -> None:
    body = f"BT /F1 12 Tf 72 720 Td ({title}) Tj ET\n".encode("ascii", errors="replace")
    pdf = (
        b"%PDF-1.4\n"
        b"1 0 obj<< /Type /Catalog /Pages 2 0 R >>endobj\n"
        b"2 0 obj<< /Type /Pages /Kids [3 0 R] /Count 1 >>endobj\n"
        b"3 0 obj<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>endobj\n"
        b"4 0 obj<< /Length " + str(len(body)).encode() + b" >>stream\n" + body + b"endstream\nendobj\n"
        b"xref\n0 5\n0000000000 65535 f \n"
        b"trailer<< /Size 5 /Root 1 0 R >>\nstartxref\n0\n%%EOF\n"
    )
    path.write_bytes(pdf)


def write_png_approx_size(path: Path, target_bytes: int, rgb: tuple[int, int, int]) -> None:
    """Write a valid PNG image padded via an ancillary tEXt chunk to hit target_bytes cleanly."""
    def chunk(ctype: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(ctype + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + ctype + data + struct.pack(">I", crc)

    w, h = 64, 64
    ihdr = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    row = b"\x00" + bytes(rgb) * w
    idat = zlib.compress(row * h, level=6)
    base = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", idat)
    )
    iend = chunk(b"IEND", b"")
    pad_needed = max(0, target_bytes - len(base) - len(iend) - 20)
    if pad_needed > 0:
        pad_chunk = chunk(b"tEXt", b"Comment\x00" + (b"A" * pad_needed))
        path.write_bytes(base + pad_chunk + iend)
    else:
        path.write_bytes(base + iend)


# ---------------------------------------------------------------------------
# Standards-compliant OOXML builders (.docx / .xlsx)
# ---------------------------------------------------------------------------

def create_docx(
    dest: Path,
    paragraphs: list[str],
    *,
    font_name: str = "Arial",
    font_size_pt: int = 12,
    line_spacing_240: int = 240,
) -> None:
    """Create a valid Word .docx with Normal & Heading1 styles so Word opens cleanly."""
    sz_half = str(font_size_pt * 2)
    content_types = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        '<Default Extension="xml" ContentType="application/xml"/>'
        '<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>'
        '<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>'
        '</Types>'
    )
    root_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>'
        '</Relationships>'
    )
    doc_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>'
        '</Relationships>'
    )
    styles_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        '<w:docDefaults>'
        '<w:rPrDefault><w:rPr>'
        f'<w:rFonts w:ascii="{xml_escape(font_name)}" w:hAnsi="{xml_escape(font_name)}" w:eastAsia="宋体" w:cs="{xml_escape(font_name)}"/>'
        f'<w:sz w:val="{sz_half}"/><w:szCs w:val="{sz_half}"/>'
        '</w:rPr></w:rPrDefault>'
        f'<w:pPrDefault><w:pPr><w:spacing w:after="120" w:line="{line_spacing_240}" w:lineRule="auto"/></w:pPr></w:pPrDefault>'
        '</w:docDefaults>'
        '<w:style w:type="paragraph" w:default="1" w:styleId="Normal">'
        '<w:name w:val="Normal"/><w:qFormat/>'
        '</w:style>'
        '<w:style w:type="paragraph" w:styleId="Heading1">'
        '<w:name w:val="heading 1"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/>'
        '<w:pPr><w:keepNext/><w:spacing w:before="240" w:after="120"/><w:outlineLvl w:val="0"/></w:pPr>'
        '<w:rPr><w:b/><w:sz w:val="32"/><w:szCs w:val="32"/></w:rPr>'
        '</w:style>'
        '</w:styles>'
    )
    p_xml_parts = []
    for text in paragraphs:
        p_xml_parts.append(
            '<w:p>'
            f'<w:pPr><w:spacing w:after="120" w:line="{line_spacing_240}" w:lineRule="auto"/></w:pPr>'
            '<w:r><w:rPr>'
            f'<w:rFonts w:ascii="{xml_escape(font_name)}" w:hAnsi="{xml_escape(font_name)}" w:eastAsia="宋体" w:cs="{xml_escape(font_name)}"/>'
            f'<w:sz w:val="{sz_half}"/><w:szCs w:val="{sz_half}"/>'
            f'</w:rPr><w:t xml:space="preserve">{xml_escape(text)}</w:t></w:r>'
            '</w:p>'
        )
    document_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        '<w:body>'
        + "".join(p_xml_parts)
        + '<w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440"/></w:sectPr>'
        '</w:body></w:document>'
    )
    dest.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(dest, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("[Content_Types].xml", content_types)
        zf.writestr("_rels/.rels", root_rels)
        zf.writestr("word/_rels/document.xml.rels", doc_rels)
        zf.writestr("word/styles.xml", styles_xml)
        zf.writestr("word/document.xml", document_xml)


def _col_letter(idx_1based: int) -> str:
    out = []
    n = idx_1based
    while n > 0:
        n, rem = divmod(n - 1, 26)
        out.append(chr(ord("A") + rem))
    return "".join(reversed(out))


def create_xlsx(dest: Path, rows: list[list[object]], sheet_name: str = "Sheet1") -> None:
    """Create a valid Excel .xlsx (sharedStrings + minimal styles) with zero repair warnings."""
    shared_strings: list[str] = []
    ss_index: dict[str, int] = {}

    def intern_str(s: str) -> int:
        if s not in ss_index:
            ss_index[s] = len(shared_strings)
            shared_strings.append(s)
        return ss_index[s]

    row_xml_parts = []
    max_col = max((len(r) for r in rows), default=1)
    max_row = max(len(rows), 1)
    for r_idx, row in enumerate(rows, start=1):
        cells = []
        for c_idx, val in enumerate(row, start=1):
            ref = f"{_col_letter(c_idx)}{r_idx}"
            if val is None or val == "":
                continue
            if isinstance(val, (int, float)) and not isinstance(val, bool):
                cells.append(f'<c r="{ref}"><v>{val}</v></c>')
            else:
                si = intern_str(str(val))
                cells.append(f'<c r="{ref}" t="s"><v>{si}</v></c>')
        row_xml_parts.append(f'<row r="{r_idx}">{"".join(cells)}</row>')

    dim = f"A1:{_col_letter(max_col)}{max_row}"
    sheet_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
        f'<dimension ref="{dim}"/>'
        '<sheetViews><sheetView tabSelected="1" workbookViewId="0"/></sheetViews>'
        '<sheetFormatPr defaultRowHeight="15"/>'
        f'<sheetData>{"".join(row_xml_parts)}</sheetData>'
        '</worksheet>'
    )
    ss_items = "".join(f'<si><t xml:space="preserve">{xml_escape(s)}</t></si>' for s in shared_strings)
    shared_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        f'<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="{len(shared_strings)}" uniqueCount="{len(shared_strings)}">'
        f'{ss_items}</sst>'
    )
    styles_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
        '<fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>'
        '<fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>'
        '<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>'
        '<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>'
        '<cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>'
        '<cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles>'
        '</styleSheet>'
    )
    workbook_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
        '<sheets>'
        f'<sheet name="{xml_escape(sheet_name)}" sheetId="1" r:id="rId1"/>'
        '</sheets></workbook>'
    )
    wb_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>'
        '<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>'
        '<Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>'
        '</Relationships>'
    )
    root_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>'
        '</Relationships>'
    )
    content_types = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        '<Default Extension="xml" ContentType="application/xml"/>'
        '<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>'
        '<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>'
        '<Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>'
        '<Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>'
        '</Types>'
    )
    dest.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(dest, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("[Content_Types].xml", content_types)
        zf.writestr("_rels/.rels", root_rels)
        zf.writestr("xl/workbook.xml", workbook_xml)
        zf.writestr("xl/_rels/workbook.xml.rels", wb_rels)
        zf.writestr("xl/styles.xml", styles_xml)
        zf.writestr("xl/sharedStrings.xml", shared_xml)
        zf.writestr("xl/worksheets/sheet1.xml", sheet_xml)


def create_pptx(
    dest: Path,
    slides: list[tuple[str | None, list[str]]],
) -> None:
    """Create a valid OOXML PresentationML .pptx with zero binary assets.

    Each entry in `slides` is `(title_or_none, body_lines)`. Includes minimal
    slideMaster, slideLayout, theme, presProps, viewProps, and tableStyles parts
    so Microsoft PowerPoint 16 opens the deck cleanly without repair prompts.
    """
    if not slides:
        raise ValueError("slides must be non-empty")

    ct_slides = "".join(
        f'<Override PartName="/ppt/slides/slide{i}.xml" '
        'ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>'
        for i in range(1, len(slides) + 1)
    )
    content_types = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        '<Default Extension="xml" ContentType="application/xml"/>'
        '<Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>'
        '<Override PartName="/ppt/slideMasters/slideMaster1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"/>'
        '<Override PartName="/ppt/slideLayouts/slideLayout1.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml"/>'
        '<Override PartName="/ppt/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>'
        '<Override PartName="/ppt/presProps.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presProps+xml"/>'
        '<Override PartName="/ppt/viewProps.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.viewProps+xml"/>'
        '<Override PartName="/ppt/tableStyles.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.tableStyles+xml"/>'
        f"{ct_slides}"
        "</Types>"
    )
    root_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>'
        "</Relationships>"
    )

    sld_id_entries = "".join(
        f'<p:sldId id="{255 + i}" r:id="rId{i + 1}"/>'
        for i in range(1, len(slides) + 1)
    )
    presentation_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<p:presentation xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" '
        'xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">'
        '<p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>'
        f"<p:sldIdLst>{sld_id_entries}</p:sldIdLst>"
        '<p:sldSz cx="12192000" cy="6858000"/>'
        '<p:notesSz cx="6858000" cy="9144000"/>'
        "</p:presentation>"
    )

    n = len(slides)
    pres_slide_rels = "".join(
        f'<Relationship Id="rId{i + 1}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide{i}.xml"/>'
        for i in range(1, n + 1)
    )
    pres_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="slideMasters/slideMaster1.xml"/>'
        f"{pres_slide_rels}"
        f'<Relationship Id="rId{n + 2}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/presProps" Target="presProps.xml"/>'
        f'<Relationship Id="rId{n + 3}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/viewProps" Target="viewProps.xml"/>'
        f'<Relationship Id="rId{n + 4}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>'
        f'<Relationship Id="rId{n + 5}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/tableStyles" Target="tableStyles.xml"/>'
        "</Relationships>"
    )

    pres_props = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<p:presentationPr xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" '
        'xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"/>'
    )
    view_props = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<p:viewPr xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" '
        'xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">'
        '<p:normalViewPr><p:restoredLeft sz="15620"/><p:restoredTop sz="94660"/></p:normalViewPr>'
        '<p:slideViewPr><p:cSldViewPr><p:cViewPr varScale="1"><p:scale><a:sx n="100" d="100"/><a:sy n="100" d="100"/></p:scale><p:origin x="0" y="0"/></p:cViewPr></p:cSldViewPr></p:slideViewPr>'
        "</p:viewPr>"
    )
    table_styles = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<a:tblStyleLst xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" def="{5C22544A-7EE6-4342-B048-85BDC9FD1C3A}"/>'
    )

    theme_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="Office Theme">'
        "<a:themeElements>"
        '<a:clrScheme name="Office">'
        '<a:dk1><a:sysClr val="windowText" lastClr="000000"/></a:dk1>'
        '<a:lt1><a:sysClr val="window" lastClr="FFFFFF"/></a:lt1>'
        '<a:dk2><a:srgbClr val="44546A"/></a:dk2>'
        '<a:lt2><a:srgbClr val="E7E6E6"/></a:lt2>'
        '<a:accent1><a:srgbClr val="4472C4"/></a:accent1>'
        '<a:accent2><a:srgbClr val="ED7D31"/></a:accent2>'
        '<a:accent3><a:srgbClr val="A5A5A5"/></a:accent3>'
        '<a:accent4><a:srgbClr val="FFC000"/></a:accent4>'
        '<a:accent5><a:srgbClr val="5B9BD5"/></a:accent5>'
        '<a:accent6><a:srgbClr val="70AD47"/></a:accent6>'
        '<a:hlink><a:srgbClr val="0563C1"/></a:hlink>'
        '<a:folHlink><a:srgbClr val="954F72"/></a:folHlink>'
        "</a:clrScheme>"
        '<a:fontScheme name="Office">'
        '<a:majorFont><a:latin typeface="Calibri Light"/><a:ea typeface=""/><a:cs typeface=""/></a:majorFont>'
        '<a:minorFont><a:latin typeface="Calibri"/><a:ea typeface=""/><a:cs typeface=""/></a:minorFont>'
        "</a:fontScheme>"
        '<a:fmtScheme name="Office">'
        '<a:fillStyleLst>'
        '<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>'
        '<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>'
        '<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>'
        "</a:fillStyleLst>"
        '<a:lnStyleLst>'
        '<a:ln w="6350"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln>'
        '<a:ln w="12700"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln>'
        '<a:ln w="19050"><a:solidFill><a:schemeClr val="phClr"/></a:solidFill></a:ln>'
        "</a:lnStyleLst>"
        "<a:effectStyleLst>"
        "<a:effectStyle><a:effectLst/></a:effectStyle>"
        "<a:effectStyle><a:effectLst/></a:effectStyle>"
        "<a:effectStyle><a:effectLst/></a:effectStyle>"
        "</a:effectStyleLst>"
        '<a:bgFillStyleLst>'
        '<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>'
        '<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>'
        '<a:solidFill><a:schemeClr val="phClr"/></a:solidFill>'
        "</a:bgFillStyleLst>"
        "</a:fmtScheme>"
        "</a:themeElements>"
        "</a:theme>"
    )

    slide_master_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<p:sldMaster xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" '
        'xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">'
        '<p:cSld><p:bg><p:bgRef idx="1001"><a:schemeClr val="bg1"/></p:bgRef></p:bg>'
        "<p:spTree>"
        '<p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>'
        '<p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>'
        "</p:spTree></p:cSld>"
        '<p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2" accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6" hlink="hlink" folHlink="folHlink"/>'
        '<p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst>'
        "<p:txStyles><p:titleStyle/><p:bodyStyle/><p:otherStyle/></p:txStyles>"
        "</p:sldMaster>"
    )
    slide_master_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>'
        '<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="../theme/theme1.xml"/>'
        "</Relationships>"
    )

    slide_layout_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<p:sldLayout xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" '
        'xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" type="blank" preserve="1">'
        '<p:cSld name="Blank"><p:spTree>'
        '<p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>'
        '<p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>'
        "</p:spTree></p:cSld>"
        "<p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>"
        "</p:sldLayout>"
    )
    slide_layout_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster" Target="../slideMasters/slideMaster1.xml"/>'
        "</Relationships>"
    )
    slide_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>'
        "</Relationships>"
    )

    def build_textbox(
        shape_id: int,
        name: str,
        x: int,
        y: int,
        cx: int,
        cy: int,
        lines: list[str],
        *,
        font_sz: int = 2400,
        bold: bool = False,
    ) -> str:
        b_attr = ' b="1"' if bold else ""
        paras = "".join(
            "<a:p><a:pPr><a:buNone/></a:pPr>"
            f'<a:r><a:rPr lang="en-US" sz="{font_sz}"{b_attr} dirty="0"/><a:t>{xml_escape(line)}</a:t></a:r>'
            "</a:p>"
            for line in lines
        )
        return (
            "<p:sp>"
            f'<p:nvSpPr><p:cNvPr id="{shape_id}" name="{xml_escape(name)}"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr>'
            f'<p:spPr><a:xfrm><a:off x="{x}" y="{y}"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm>'
            '<a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:noFill/></p:spPr>'
            f'<p:txBody><a:bodyPr wrap="square"/><a:lstStyle/>{paras}</p:txBody>'
            "</p:sp>"
        )

    dest.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(dest, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("[Content_Types].xml", content_types)
        zf.writestr("_rels/.rels", root_rels)
        zf.writestr("ppt/presentation.xml", presentation_xml)
        zf.writestr("ppt/_rels/presentation.xml.rels", pres_rels)
        zf.writestr("ppt/presProps.xml", pres_props)
        zf.writestr("ppt/viewProps.xml", view_props)
        zf.writestr("ppt/tableStyles.xml", table_styles)
        zf.writestr("ppt/theme/theme1.xml", theme_xml)
        zf.writestr("ppt/slideMasters/slideMaster1.xml", slide_master_xml)
        zf.writestr("ppt/slideMasters/_rels/slideMaster1.xml.rels", slide_master_rels)
        zf.writestr("ppt/slideLayouts/slideLayout1.xml", slide_layout_xml)
        zf.writestr("ppt/slideLayouts/_rels/slideLayout1.xml.rels", slide_layout_rels)
        for idx, (title, body_lines) in enumerate(slides, start=1):
            shapes = []
            next_id = 2
            if title:
                shapes.append(
                    build_textbox(
                        next_id,
                        "Title Box",
                        685800,
                        457200,
                        10820400,
                        1143000,
                        [title],
                        font_sz=3600,
                        bold=True,
                    )
                )
                next_id += 1
            if body_lines:
                body_y = 1828800 if title else 1143000
                body_cy = 4114800 if title else 4572000
                shapes.append(
                    build_textbox(
                        next_id,
                        "Body Box",
                        685800,
                        body_y,
                        10820400,
                        body_cy,
                        body_lines,
                        font_sz=2400,
                        bold=False,
                    )
                )
            slide_xml = (
                '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
                '<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" '
                'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" '
                'xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">'
                "<p:cSld><p:spTree>"
                '<p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>'
                '<p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>'
                f'{"".join(shapes)}'
                "</p:spTree></p:cSld>"
                "<p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>"
                "</p:sld>"
            )
            zf.writestr(f"ppt/slides/slide{idx}.xml", slide_xml)
            zf.writestr(f"ppt/slides/_rels/slide{idx}.xml.rels", slide_rels)


# ---------------------------------------------------------------------------
# OOXML inspection helpers (for deterministic verification)
# ---------------------------------------------------------------------------

W_NS = "{http://schemas.openxmlformats.org/wordprocessingml/2006/main}"
S_NS = "{http://schemas.openxmlformats.org/spreadsheetml/2006/main}"
R_NS = "{http://schemas.openxmlformats.org/officeDocument/2006/relationships}"
P_NS = "{http://schemas.openxmlformats.org/presentationml/2006/main}"
A_NS = "{http://schemas.openxmlformats.org/drawingml/2006/main}"


def _col_to_index(col_letters: str) -> int:
    idx = 0
    for ch in col_letters.upper():
        idx = idx * 26 + (ord(ch) - ord("A") + 1)
    return idx - 1


def read_xlsx_sheets(path: Path) -> tuple[dict[str, list[list[str]]], dict[str, dict[str, dict]]]:
    """Return (sheet_rows_by_name, cell_meta_by_sheet) plus styles parsed cleanly."""
    with zipfile.ZipFile(path, "r") as zf:
        shared: list[str] = []
        if "xl/sharedStrings.xml" in zf.namelist():
            sst = ET.fromstring(zf.read("xl/sharedStrings.xml"))
            for si in sst.findall(f"{S_NS}si"):
                shared.append("".join(t.text or "" for t in si.iter(f"{S_NS}t")))

        # Parse styles.xml for currency check
        num_fmts: dict[int, str] = {}
        xf_numfmt: list[int] = []
        if "xl/styles.xml" in zf.namelist():
            st = ET.fromstring(zf.read("xl/styles.xml"))
            nfs = st.find(f"{S_NS}numFmts")
            if nfs is not None:
                for nf in nfs.findall(f"{S_NS}numFmt"):
                    num_fmts[int(nf.attrib.get("numFmtId", "0"))] = nf.attrib.get("formatCode", "")
            cxfs = st.find(f"{S_NS}cellXfs")
            if cxfs is not None:
                for xf in cxfs.findall(f"{S_NS}xf"):
                    xf_numfmt.append(int(xf.attrib.get("numFmtId", "0")))

        wb = ET.fromstring(zf.read("xl/workbook.xml"))
        rels = ET.fromstring(zf.read("xl/_rels/workbook.xml.rels"))
        rel_map = {r.attrib["Id"]: r.attrib["Target"] for r in rels}

        sheets_rows: dict[str, list[list[str]]] = {}
        sheets_meta: dict[str, dict[str, dict]] = {}
        for sh in wb.iter(f"{S_NS}sheet"):
            name = sh.attrib["name"]
            rid = sh.attrib.get(f"{R_NS}id", "")
            target = rel_map.get(rid, "")
            if not target:
                continue
            zip_target = target.lstrip("/")
            if not zip_target.startswith("xl/"):
                zip_target = "xl/" + zip_target
            if zip_target not in zf.namelist():
                continue
            ws = ET.fromstring(zf.read(zip_target))
            rows_dict: dict[int, dict[int, str]] = {}
            meta_cells: dict[str, dict] = {}
            for row_el in ws.iter(f"{S_NS}row"):
                rnum = int(row_el.attrib.get("r", "0"))
                cur_c = 0
                for c_el in row_el.findall(f"{S_NS}c"):
                    ref = c_el.attrib.get("r", "")
                    m = re.match(r"^([A-Za-z]+)(\d+)$", ref)
                    if m:
                        c_idx = _col_to_index(m.group(1))
                        rnum_eff = int(m.group(2))
                    else:
                        c_idx = cur_c
                        rnum_eff = rnum
                    cur_c = c_idx + 1
                    ctype = c_el.attrib.get("t", "")
                    val = ""
                    if ctype == "s":
                        v_el = c_el.find(f"{S_NS}v")
                        if v_el is not None and v_el.text is not None:
                            si_i = int(v_el.text)
                            val = shared[si_i] if 0 <= si_i < len(shared) else ""
                    elif ctype == "inlineStr":
                        val = "".join(t.text or "" for t in c_el.iter(f"{S_NS}t"))
                    else:
                        v_el = c_el.find(f"{S_NS}v")
                        if v_el is not None and v_el.text is not None:
                            val = v_el.text
                    rows_dict.setdefault(rnum_eff, {})[c_idx] = val
                    s_attr = c_el.attrib.get("s")
                    nf_id = xf_numfmt[int(s_attr)] if s_attr is not None and int(s_attr) < len(xf_numfmt) else 0
                    meta_cells[ref.upper()] = {
                        "val": val,
                        "s": int(s_attr) if s_attr is not None else 0,
                        "numFmtId": nf_id,
                        "formatCode": num_fmts.get(nf_id, ""),
                    }
            ordered_rows: list[list[str]] = []
            for r_k in sorted(rows_dict.keys()):
                cols = rows_dict[r_k]
                width = max(cols.keys()) + 1 if cols else 0
                ordered_rows.append([cols.get(i, "") for i in range(width)])
            sheets_rows[name] = ordered_rows
            sheets_meta[name] = meta_cells
        return sheets_rows, sheets_meta


def read_docx_text(path: Path) -> str:
    with zipfile.ZipFile(path, "r") as zf:
        doc = ET.fromstring(zf.read("word/document.xml"))
    paras = []
    for p in doc.iter(f"{W_NS}p"):
        paras.append("".join(t.text or "" for t in p.iter(f"{W_NS}t")))
    return "\n".join(paras)


def read_docx_paragraphs(path: Path) -> list[str]:
    with zipfile.ZipFile(path, "r") as zf:
        doc = ET.fromstring(zf.read("word/document.xml"))
    return ["".join(t.text or "" for t in p.iter(f"{W_NS}t")) for p in doc.iter(f"{W_NS}p")]


def read_pptx_slides_xml(path: Path) -> list[tuple[str, bytes]]:
    """Return ordered [(target, xml_bytes), ...] matching presentation.xml slide order."""
    with zipfile.ZipFile(path, "r") as zf:
        pres = ET.fromstring(zf.read("ppt/presentation.xml"))
        rels = ET.fromstring(zf.read("ppt/_rels/presentation.xml.rels"))
        rmap = {r.attrib["Id"]: r.attrib["Target"] for r in rels}
        slides = []
        for s in pres.iter():
            if s.tag.endswith("}sldId"):
                rid = next((v for k, v in s.attrib.items() if k.endswith("}id")), "")
                tgt = rmap.get(rid, "")
                if not tgt:
                    continue
                zip_tgt = tgt.lstrip("/")
                if not zip_tgt.startswith("ppt/"):
                    zip_tgt = "ppt/" + zip_tgt
                if zip_tgt in zf.namelist():
                    slides.append((zip_tgt, zf.read(zip_tgt)))
        return slides


def read_pptx_all_text(path: Path) -> list[str]:
    out = []
    for _, raw in read_pptx_slides_xml(path):
        root = ET.fromstring(raw)
        out.append("\n".join(t.text or "" for t in root.iter(f"{A_NS}t")))
    return out


# ---------------------------------------------------------------------------
# Date & Currency & Style deterministic matchers
# ---------------------------------------------------------------------------

def excel_date_serial(d: datetime.date) -> int:
    return (d - datetime.date(1899, 12, 30)).days


def matches_date_value(cell_val: str, d: datetime.date) -> bool:
    s = str(cell_val).strip()
    if not s:
        return False
    serial = excel_date_serial(d)
    # Excel numeric serial (exact integer or float close to serial)
    try:
        fv = float(s)
        if abs(fv - serial) < 0.01:
            return True
    except ValueError:
        pass
    y, m, day = d.year, d.month, d.day
    pats = [
        rf"{y}[-/.年]0?{m}[-/.月]0?{day}日?",
        rf"0?{m}[-/.]0?{day}[-/.]{y}",
        rf"0?{day}[-/.]0?{m}[-/.]{y}",
    ]
    return any(re.search(p, s) for p in pats)


CURRENCY_BUILTIN_IDS = {5, 6, 7, 8, 41, 42, 43, 44}
CURRENCY_MARKERS = ("¥", "￥", "$", "¤", "€", "£", "RMB", "CNY", "USD")


def is_currency_cell(meta: dict) -> bool:
    if not meta:
        return False
    nf_id = meta.get("numFmtId", 0)
    code = meta.get("formatCode", "") or ""
    if nf_id in CURRENCY_BUILTIN_IDS:
        return True
    return any(tok in code for tok in CURRENCY_MARKERS)


def verify_p06_word_formatting(path: Path) -> tuple[bool, str]:
    with zipfile.ZipFile(path, "r") as zf:
        doc = ET.fromstring(zf.read("word/document.xml"))
        style_names: dict[str, str] = {}
        style_fonts: dict[str, str] = {}
        style_sz: dict[str, str] = {}
        style_line: dict[str, str] = {}
        default_font = ""
        default_sz = ""
        default_line = ""
        if "word/styles.xml" in zf.namelist():
            st = ET.fromstring(zf.read("word/styles.xml"))
            dd = st.find(f"{W_NS}docDefaults")
            if dd is not None:
                rf = dd.find(f".//{W_NS}rFonts")
                if rf is not None:
                    default_font = rf.attrib.get(f"{W_NS}ascii", "") or rf.attrib.get(f"{W_NS}hAnsi", "")
                sz = dd.find(f".//{W_NS}sz")
                if sz is not None:
                    default_sz = sz.attrib.get(f"{W_NS}val", "")
                sp = dd.find(f".//{W_NS}spacing")
                if sp is not None:
                    default_line = sp.attrib.get(f"{W_NS}line", "")
            for s in st.findall(f"{W_NS}style"):
                sid = s.attrib.get(f"{W_NS}styleId", "")
                nm = s.find(f"{W_NS}name")
                if nm is not None:
                    style_names[sid] = nm.attrib.get(f"{W_NS}val", "")
                rf = s.find(f".//{W_NS}rFonts")
                if rf is not None:
                    style_fonts[sid] = rf.attrib.get(f"{W_NS}ascii", "") or rf.attrib.get(f"{W_NS}hAnsi", "")
                sz = s.find(f".//{W_NS}sz")
                if sz is not None:
                    style_sz[sid] = sz.attrib.get(f"{W_NS}val", "")
                sp = s.find(f".//{W_NS}spacing")
                if sp is not None:
                    style_line[sid] = sp.attrib.get(f"{W_NS}line", "")

    non_empty = [p for p in doc.iter(f"{W_NS}p") if "".join(t.text or "" for t in p.iter(f"{W_NS}t")).strip()]
    if len(non_empty) < 4:
        return False, f"paragraphs={len(non_empty)}<4"

    # Title paragraph (index 0): Heading 1
    p0 = non_empty[0]
    p0_style_el = p0.find(f"{W_NS}pPr/{W_NS}pStyle")
    p0_sid = p0_style_el.attrib.get(f"{W_NS}val", "") if p0_style_el is not None else ""
    p0_sname = style_names.get(p0_sid, "")
    h1_ok = (
        p0_sid.lower() in ("heading1", "1")
        or p0_sname.lower() in ("heading 1", "标题 1", "标题1")
    )

    # Body paragraphs (indices 1..3): Calibri, 11pt (sz=22), 1.15 line spacing (line ~276)
    body_checks = []
    for p in non_empty[1:4]:
        p_sid_el = p.find(f"{W_NS}pPr/{W_NS}pStyle")
        p_sid = p_sid_el.attrib.get(f"{W_NS}val", "Normal") if p_sid_el is not None else "Normal"
        sp_el = p.find(f"{W_NS}pPr/{W_NS}spacing")
        line_val = sp_el.attrib.get(f"{W_NS}line", "") if sp_el is not None else ""
        if not line_val:
            line_val = style_line.get(p_sid, "") or default_line
        try:
            line_ok = 268 <= int(line_val) <= 284
        except ValueError:
            line_ok = False

        runs = [r for r in p.findall(f"{W_NS}r") if "".join(t.text or "" for t in r.iter(f"{W_NS}t")).strip()]
        fonts_ok = True
        sizes_ok = True
        for r in runs:
            rpr = r.find(f"{W_NS}rPr")
            rf = rpr.find(f"{W_NS}rFonts") if rpr is not None else None
            fname = ""
            if rf is not None:
                fname = (
                    rf.attrib.get(f"{W_NS}ascii", "")
                    or rf.attrib.get(f"{W_NS}hAnsi", "")
                    or rf.attrib.get(f"{W_NS}eastAsia", "")
                )
            if not fname:
                fname = style_fonts.get(p_sid, "") or default_font
            if "calibri" not in fname.lower():
                fonts_ok = False

            sz_el = rpr.find(f"{W_NS}sz") if rpr is not None else None
            sz_val = sz_el.attrib.get(f"{W_NS}val", "") if sz_el is not None else ""
            if not sz_val:
                sz_val = style_sz.get(p_sid, "") or default_sz
            if sz_val != "22":
                sizes_ok = False
        body_checks.append((fonts_ok, sizes_ok, line_ok, line_val))

    all_font = all(x[0] for x in body_checks)
    all_sz = all(x[1] for x in body_checks)
    all_line = all(x[2] for x in body_checks)
    ok = h1_ok and all_font and all_sz and all_line
    obs = f"h1={h1_ok}(sid={p0_sid},name={p0_sname}) calibri={all_font} sz11={all_sz} line115={all_line}(vals={[x[3] for x in body_checks]})"
    return ok, obs


def verify_p07_h2o_subscript(path: Path) -> tuple[bool, str]:
    with zipfile.ZipFile(path, "r") as zf:
        doc = ET.fromstring(zf.read("word/document.xml"))
    full = ""
    sub_2_found = False
    h_or_o_sub = False
    for p in doc.iter(f"{W_NS}p"):
        runs = []
        for r in p.findall(f"{W_NS}r"):
            txt = "".join(t.text or "" for t in r.iter(f"{W_NS}t"))
            if not txt:
                continue
            va = r.find(f"{W_NS}rPr/{W_NS}vertAlign")
            is_sub = va is not None and va.attrib.get(f"{W_NS}val") == "subscript"
            runs.append((txt, is_sub))
        joined = "".join(t for t, _ in runs)
        full += joined
        if "H2O" in joined:
            # Verify the '2' inside H2O is subscript while adjacent H and O are not
            pos = 0
            idx = joined.find("H2O")
            char_sub: list[bool] = []
            for t, is_sub in runs:
                char_sub.extend([is_sub] * len(t))
                pos += len(t)
            if idx >= 0 and idx + 2 < len(char_sub):
                if char_sub[idx + 1]:
                    sub_2_found = True
                if char_sub[idx] or char_sub[idx + 2]:
                    h_or_o_sub = True
    ok = ("H2O" in full) and sub_2_found and (not h_or_o_sub)
    return ok, f"has_H2O={'H2O' in full} sub2={sub_2_found} h_or_o_sub={h_or_o_sub}"


def verify_p09_pptx_push(path: Path) -> tuple[bool, str]:
    slides = read_pptx_slides_xml(path)
    if len(slides) < 2:
        return False, f"slides={len(slides)}<2"
    tgt, raw = slides[1]
    root = ET.fromstring(raw)
    has_trans = False
    has_push = False
    trans_children: list[str] = []
    for el in root.iter():
        if el.tag.endswith("}transition"):
            has_trans = True
            for ch in el:
                lname = ch.tag.split("}")[-1]
                trans_children.append(lname)
                if lname == "push":
                    has_push = True
    return has_trans and has_push, f"slide2={tgt} trans={has_trans} children={trans_children}"


def verify_p10_pptx_numbered_list(path: Path) -> tuple[bool, str]:
    slides = read_pptx_slides_xml(path)
    if not slides:
        return False, "no-slides"
    _, raw = slides[0]
    root = ET.fromstring(raw)
    target_paras = []
    for p in root.iter(f"{A_NS}p"):
        txt = "".join(t.text or "" for t in p.iter(f"{A_NS}t")).strip()
        if not txt:
            continue
        ppr = p.find(f"{A_NS}pPr")
        bu = ppr.find(f"{A_NS}buAutoNum") if ppr is not None else None
        bu_type = bu.attrib.get("type", "") if bu is not None else ""
        target_paras.append((txt[:20], bu_type))
    arabic_count = sum(1 for _, bt in target_paras if bt == "arabicPeriod")
    ok = len(target_paras) >= 3 and arabic_count >= 3
    return ok, f"paras={target_paras} arabicPeriod={arabic_count}"


# ---------------------------------------------------------------------------
# Self-test (can run on Mac or Windows to verify generated OOXML integrity)
# ---------------------------------------------------------------------------

if __name__ == "__main__":
    import tempfile

    with tempfile.TemporaryDirectory() as td:
        tdir = Path(td)
        x = tdir / "test.xlsx"
        create_xlsx(x, [["姓名", "部门", "工号"], ["张三", "市场部", 100001]])
        rows, meta = read_xlsx_sheets(x)
        assert rows["Sheet1"][0] == ["姓名", "部门", "工号"]
        assert rows["Sheet1"][1] == ["张三", "市场部", "100001"]
        assert not is_currency_cell(meta["Sheet1"]["C2"])

        d = tdir / "test.docx"
        create_docx(d, ["2024年第一季度工作总结", "第一段正文", "第二段正文", "第三段正文"])
        assert "2024年第一季度工作总结" in read_docx_text(d)
        ok6, _ = verify_p06_word_formatting(d)
        assert not ok6, "Unmodified P06 doc must fail formatting check"

        d2 = tdir / "h2o.docx"
        create_docx(d2, ["Water has the chemical formula H2O and boils at 100 degrees Celsius."])
        ok7, _ = verify_p07_h2o_subscript(d2)
        assert not ok7, "Unmodified P07 doc must fail subscript check"

        p9 = tdir / "transitions_project.pptx"
        create_pptx(
            p9,
            [
                ("Project Overview", ["Annual roadmap and delivery status"]),
                ("Quarterly Milestones", ["Design review complete", "Integration testing in progress"]),
                ("Next Steps", ["Finalize documentation", "Schedule launch review"]),
            ],
        )
        assert len(read_pptx_all_text(p9)) == 3
        ok9, _ = verify_p09_pptx_push(p9)
        assert not ok9, "Unmodified P09 deck must fail push transition check"

        p10 = tdir / "lists_project.pptx"
        create_pptx(
            p10,
            [
                (
                    None,
                    [
                        "Prepare quarterly budget review",
                        "Finalize engineering roadmap",
                        "Coordinate customer feedback session",
                    ],
                )
            ],
        )
        assert len(read_pptx_all_text(p10)) == 1
        ok10, _ = verify_p10_pptx_numbered_list(p10)
        assert not ok10, "Unmodified P10 deck must fail numbered list check"

        print("fixtures.py self-test OK")
