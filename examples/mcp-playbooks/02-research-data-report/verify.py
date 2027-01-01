#!/usr/bin/env python3
"""Deterministic verification for Playbook 02."""
from pathlib import Path
import sys

here = Path(__file__).resolve().parent
report = here / "report.html"
preview = here / "report_preview.png"

if not report.is_file():
    print("FAIL: missing report.html")
    sys.exit(1)
html = report.read_text(encoding="utf-8", errors="replace")
for needle in ("<svg", "89.5", "14.8", "R02"):
    if needle not in html:
        print(f"FAIL: report.html missing {needle!r}")
        sys.exit(1)
if not preview.is_file() or preview.stat().st_size < 4096:
    print("FAIL: missing or empty visual proof report_preview.png")
    sys.exit(1)

print(f"PASS: Playbook 02 verified (report.html + report_preview.png {preview.stat().st_size} bytes)")
