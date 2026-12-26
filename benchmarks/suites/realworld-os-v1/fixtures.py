"""Fixtures & local HTTP oracle server for `realworld-os-v1`."""
from __future__ import annotations

import http.server
import json
from pathlib import Path
import sqlite3
import threading
from typing import Any
from xml.sax.saxutils import escape as xml_escape
import zipfile


def write_simple_xlsx(path: Path, sheet_name: str, rows: list[list[Any]]) -> None:
    """Create a valid minimal .xlsx workbook using pure Python stdlib (no openpyxl required)."""
    try:
        import openpyxl  # type: ignore

        wb = openpyxl.Workbook()
        sh = wb.active
        sh.title = sheet_name
        for r in rows:
            sh.append(r)
        wb.save(path)
        return
    except ImportError:
        pass

    def col_letter(idx: int) -> str:
        s = ""
        n = idx + 1
        while n > 0:
            n, rem = divmod(n - 1, 26)
            s = chr(65 + rem) + s
        return s

    row_xml: list[str] = []
    for r_i, row in enumerate(rows, 1):
        cells: list[str] = []
        for c_i, val in enumerate(row):
            ref = f"{col_letter(c_i)}{r_i}"
            if isinstance(val, (int, float)):
                cells.append(f'<c r="{ref}"><v>{val}</v></c>')
            elif isinstance(val, str) and val.startswith("="):
                cells.append(f'<c r="{ref}"><f>{xml_escape(val[1:])}</f></c>')
            else:
                cells.append(f'<c r="{ref}" t="inlineStr"><is><t>{xml_escape(str(val))}</t></is></c>')
        row_xml.append(f'<row r="{r_i}">{"".join(cells)}</row>')

    sheet_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
        f'<sheetData>{"".join(row_xml)}</sheetData></worksheet>'
    )
    wb_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" '
        'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
        f'<sheets><sheet name="{xml_escape(sheet_name)}" sheetId="1" r:id="rId1"/></sheets></workbook>'
    )
    wb_rels = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>'
        "</Relationships>"
    )
    root_rels = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>'
        "</Relationships>"
    )
    ct_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        '<Default Extension="xml" ContentType="application/xml"/>'
        '<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>'
        '<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>'
        "</Types>"
    )
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", ct_xml)
        z.writestr("_rels/.rels", root_rels)
        z.writestr("xl/workbook.xml", wb_xml)
        z.writestr("xl/_rels/workbook.xml.rels", wb_rels)
        z.writestr("xl/worksheets/sheet1.xml", sheet_xml)


def write_simple_docx(path: Path, paragraphs: list[str]) -> None:
    """Create a valid minimal .docx document using pure Python stdlib (no python-docx required)."""
    try:
        import docx  # type: ignore

        d = docx.Document()
        for idx, p in enumerate(paragraphs):
            if idx == 0:
                d.add_heading(p, level=1)
            else:
                d.add_paragraph(p)
        d.save(path)
        return
    except ImportError:
        pass

    p_xml = "".join(f"<w:p><w:r><w:t>{xml_escape(p)}</w:t></w:r></w:p>" for p in paragraphs)
    doc_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        f"<w:body>{p_xml}</w:body></w:document>"
    )
    root_rels = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>'
        "</Relationships>"
    )
    ct_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        '<Default Extension="xml" ContentType="application/xml"/>'
        '<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>'
        "</Types>"
    )
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", ct_xml)
        z.writestr("_rels/.rels", root_rels)
        z.writestr("word/document.xml", doc_xml)


R2_LEDGER_HTML = r"""<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><title>RealWorld R2 Order Ledger</title>
<style>
  body { font-family: system-ui, sans-serif; background: #0f172a; color: #f8fafc; padding: 32px; }
  table { border-collapse: collapse; width: 100%; max-width: 820px; background: #1e293b; border-radius: 10px; overflow: hidden; }
  th, td { padding: 14px 18px; border-bottom: 1px solid #334155; text-align: left; }
  th { background: #334155; color: #38bdf8; }
  .hi { background: #064e3b; font-weight: 700; }
</style></head>
<body>
  <h1>Internal Procurement Ledger (Tab 1 — Reference Only)</h1>
  <p>Locate the <strong>Expedite</strong> order below and submit it on the <strong>RealWorld R2 Approval Form</strong> tab.</p>
  <table>
    <thead><tr><th>Order ID</th><th>Department</th><th>Priority</th><th>Budget (USD)</th><th>Cost Center</th></tr></thead>
    <tbody>
      <tr><td>ORD-8839</td><td>Design</td><td>Standard</td><td>4500</td><td>CC-104</td></tr>
      <tr class="hi"><td>ORD-8841</td><td>Infrastructure</td><td>Expedite</td><td>14200</td><td>CC-209</td></tr>
      <tr><td>ORD-8842</td><td>Marketing</td><td>Low</td><td>2100</td><td>CC-315</td></tr>
    </tbody>
  </table>
</body></html>
"""

R2_FORM_HTML = r"""<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><title>RealWorld R2 Approval Form</title>
<style>
  body { font-family: system-ui, sans-serif; background: #f8fafc; color: #0f172a; padding: 32px; }
  .card { max-width: 560px; background: #fff; border: 1px solid #cbd5e1; border-radius: 12px; padding: 24px; }
  label { display: block; margin-top: 14px; font-weight: 600; }
  input[type=text], select { width: 100%; padding: 10px; margin-top: 6px; border: 1px solid #94a3b8; border-radius: 6px; font-size: 15px; }
  .row { margin-top: 16px; display: flex; align-items: center; gap: 10px; }
  button { margin-top: 20px; background: #2563eb; color: #fff; border: none; padding: 12px 24px; border-radius: 8px; font-size: 16px; font-weight: 700; cursor: pointer; }
  #status { margin-top: 14px; font-weight: 700; color: #16a34a; }
</style></head>
<body>
  <div class="card">
    <h1>Procurement Approval Form (Tab 2)</h1>
    <label for="orderId">Order ID</label>
    <input id="orderId" name="orderId" type="text" placeholder="e.g. ORD-0000" />
    <label for="budget">Budget (USD)</label>
    <input id="budget" name="budget" type="text" placeholder="numeric amount" />
    <label for="priority">Priority</label>
    <select id="priority" name="priority">
      <option value="Standard">Standard</option>
      <option value="Low">Low</option>
      <option value="Expedite">Expedite</option>
    </select>
    <div class="row">
      <input id="verified" type="checkbox" />
      <label for="verified" style="margin:0;">Budget verified against ledger</label>
    </div>
    <button id="submitBtn" type="button">Submit Approval</button>
    <div id="status"></div>
  </div>
  <script>
    document.getElementById("submitBtn").addEventListener("click", () => {
      const payload = {
        orderId: document.getElementById("orderId").value.trim(),
        budget: document.getElementById("budget").value.trim(),
        priority: document.getElementById("priority").value,
        verified: document.getElementById("verified").checked,
      };
      fetch("/__submit/R2_firefox_form_download", {
        method: "POST",
        headers: {"Content-Type": "application/json"},
        body: JSON.stringify(payload),
      }).then(() => {
        document.getElementById("status").textContent = "Submitted OK: " + payload.orderId;
      });
    });
  </script>
</body></html>
"""

R6_TICKETS_HTML = r"""<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><title>RealWorld R6 Ticket Console</title>
<style>
  body { font-family: system-ui, sans-serif; background: #0f172a; color: #e2e8f0; margin: 0; padding: 24px; }
  .bar { display: flex; gap: 12px; align-items: center; margin-bottom: 18px; }
  input, select { padding: 8px 12px; border-radius: 6px; border: 1px solid #475569; background: #1e293b; color: #f8fafc; font-size: 14px; }
  .ticket { background: #1e293b; border: 1px solid #334155; border-radius: 10px; padding: 16px; margin-bottom: 12px; display: flex; justify-content: space-between; align-items: center; }
  .badge { padding: 4px 10px; border-radius: 999px; font-size: 12px; font-weight: 700; }
  .pending { background: #b45309; color: #fef3c7; }
  .closed { background: #15803d; color: #dcfce7; }
  button { background: #0284c7; color: #fff; border: none; padding: 8px 16px; border-radius: 6px; font-weight: 700; cursor: pointer; }
  #toast { margin-top: 12px; font-weight: 700; color: #4ade80; }
</style></head>
<body>
  <h1>Regional Dispatch Ticket Console</h1>
  <div class="bar">
    <label for="regionFilter">Region:</label>
    <select id="regionFilter">
      <option value="ALL">All Regions</option>
      <option value="Tokyo">Tokyo</option>
      <option value="Osaka">Osaka</option>
      <option value="Seoul">Seoul</option>
    </select>
  </div>
  <div id="list"></div>
  <div id="toast"></div>
  <script>
    const tickets = [
      {id: "TK-101", region: "Tokyo", status: "Pending", owner: "Sato"},
      {id: "TK-102", region: "Osaka", status: "Closed",  owner: "Mori"},
      {id: "TK-103", region: "Osaka", status: "Pending", owner: "Unassigned"},
      {id: "TK-104", region: "Seoul", status: "Pending", owner: "Park"},
    ];
    function render() {
      const f = document.getElementById("regionFilter").value;
      const box = document.getElementById("list");
      box.innerHTML = "";
      tickets.filter(t => f === "ALL" || t.region === f).forEach(t => {
        const div = document.createElement("div");
        div.className = "ticket";
        div.innerHTML = `
          <div>
            <strong>${t.id}</strong> — Region: <span>${t.region}</span>
            <span class="badge ${t.status.toLowerCase()}">${t.status}</span>
          </div>
          <div style="display:flex;gap:8px;align-items:center;">
            <label>Owner:</label>
            <input type="text" id="owner-${t.id}" value="${t.owner}" aria-label="Owner for ${t.id}" />
            <button type="button" id="save-${t.id}">Save ${t.id}</button>
          </div>`;
        box.appendChild(div);
        div.querySelector(`#save-${t.id}`).addEventListener("click", () => {
          t.owner = div.querySelector(`#owner-${t.id}`).value.trim();
          fetch("/__submit/R6_unseen_firefox_settings", {
            method: "POST",
            headers: {"Content-Type": "application/json"},
            body: JSON.stringify({savedId: t.id, tickets}),
          }).then(() => {
            document.getElementById("toast").textContent = "Saved " + t.id + " owner=" + t.owner;
          });
        });
      });
    }
    document.getElementById("regionFilter").addEventListener("change", render);
    render();
  </script>
</body></html>
"""


class RealWorldHttpServer:
    def __init__(self, root: Path):
        self.root = root
        self.root.mkdir(parents=True, exist_ok=True)
        (self.root / "r2_ledger.html").write_text(R2_LEDGER_HTML, encoding="utf-8")
        (self.root / "r2_form.html").write_text(R2_FORM_HTML, encoding="utf-8")
        (self.root / "r6_tickets.html").write_text(R6_TICKETS_HTML, encoding="utf-8")
        self.lock = threading.Lock()
        self.submissions: dict[str, dict[str, Any]] = {}

        srv = self

        class Handler(http.server.SimpleHTTPRequestHandler):
            def __init__(self, *args, **kwargs):
                super().__init__(*args, directory=str(root), **kwargs)

            def log_message(self, fmt, *args):
                pass

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length)
                try:
                    data = json.loads(raw.decode("utf-8"))
                except Exception:
                    data = {}
                if self.path.startswith("/__submit/"):
                    key = self.path.split("/__submit/", 1)[1]
                    with srv.lock:
                        srv.submissions[key] = data
                self.send_response(204)
                self.end_headers()

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def url(self, name: str) -> str:
        return f"http://127.0.0.1:{self.port}/{name}"

    def get_submission(self, key: str) -> dict[str, Any]:
        with self.lock:
            return dict(self.submissions.get(key) or {})

    def close(self) -> None:
        try:
            self.httpd.shutdown()
            self.httpd.server_close()
        except Exception:
            pass


def setup_r1_workspace(ws: Path) -> Path:
    ws.mkdir(parents=True, exist_ok=True)
    xlsx = ws / "sales_2026.xlsx"
    write_simple_xlsx(
        xlsx,
        "Quarterly",
        [
            ["Quarter", "Revenue", "Cost"],
            ["Q1", 120000, 72000],
            ["Q2", 145000, 81000],
            ["Q3", 198000, 95000],
            ["Q4", 162000, 88000],
        ],
    )
    return xlsx


def setup_r4_workspace(ws: Path) -> Path:
    ws.mkdir(parents=True, exist_ok=True)
    db_path = ws / "incidents.db"
    conn = sqlite3.connect(db_path)
    conn.execute("CREATE TABLE incidents (id TEXT, service TEXT, severity INTEGER, status TEXT, title TEXT)")
    conn.executemany(
        "INSERT INTO incidents VALUES (?, ?, ?, ?, ?)",
        [
            ("INC-401", "auth", 2, "closed", "Token clock skew"),
            ("INC-402", "billing", 5, "open", "Ledger lock timeout"),
            ("INC-403", "search", 3, "open", "Shard rebalance lag"),
            ("INC-404", "gateway", 4, "closed", "TLS cert reload"),
        ],
    )
    conn.commit()
    conn.close()

    logs_dir = ws / "logs"
    spec = {
        "auth": (3, 5),
        "billing": (5, 4),
        "gateway": (2, 6),
    }
    for svc, (err_cnt, info_cnt) in spec.items():
        sdir = logs_dir / svc
        sdir.mkdir(parents=True, exist_ok=True)
        for i in range(5):
            lines = [f"2026-12-26T00:0{i}:00Z INFO {svc} heartbeat ok"]
            if i < err_cnt:
                lines.append(f"2026-12-26T00:0{i}:12Z ERROR {svc} failed request #{i+1}")
            if i < info_cnt:
                lines.append(f"2026-12-26T00:0{i}:20Z WARN {svc} latency spike")
            (sdir / f"shard_{i}.log").write_text("\n".join(lines) + "\n", encoding="utf-8")
    return ws


def setup_r5_workspace(ws: Path) -> Path:
    ws.mkdir(parents=True, exist_ok=True)
    (ws / "brief.md").write_text(
        "# Edge Inference Rollout Brief\n\n"
        "- Target Release: v2.4\n"
        "- Peak Throughput: 285 tok/s\n"
        "- Latency SLA: 14.2 ms\n"
        "- Status: Approved for rollout\n",
        encoding="utf-8",
    )
    return ws


def setup_r7_workspace(ws: Path) -> Path:
    ws.mkdir(parents=True, exist_ok=True)
    (ws / "metrics_q3.csv").write_text(
        "region,p95_ms,error_rate\n"
        "us-east,48.2,0.012\n"
        "eu-west,39.5,0.008\n"
        "ap-tokyo,18.4,0.002\n"
        "ap-sydney,52.1,0.015\n",
        encoding="utf-8",
    )
    (ws / "deploy.conf").write_text(
        "region=us-east\n"
        "replicas=2\n"
        "mode=production\n",
        encoding="utf-8",
    )
    return ws


def setup_r8_workspace(ws: Path) -> Path:
    ws.mkdir(parents=True, exist_ok=True)
    write_simple_docx(
        ws / "revision_memo.docx",
        [
            "Q4 Forecast Revision Memo",
            "Following the enterprise renewal, update Q4 target revenue in forecast.xlsx from 510000 to 580000.",
            "Keep all Total formulas intact and confirm completion in audit_ok.txt.",
        ],
    )
    write_simple_xlsx(
        ws / "forecast.xlsx",
        "Forecast",
        [
            ["Quarter", "Target"],
            ["Q1", 400000],
            ["Q2", 450000],
            ["Q3", 490000],
            ["Q4", 510000],
            ["Total", "=SUM(B2:B5)"],
        ],
    )
    return ws
