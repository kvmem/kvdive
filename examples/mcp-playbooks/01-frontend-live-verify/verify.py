#!/usr/bin/env python3
"""Deterministic verification for Playbook 01."""
from pathlib import Path
import re
import sys

here = Path(__file__).resolve().parent
html = (here / "app.html").read_text(encoding="utf-8")
proof = here / "proof.png"

if "subtotal - 20" in html:
    print("FAIL: flat -$20 bug still present in app.html")
    sys.exit(1)
if not re.search(r"0\.8|0\.20|\*\s*80\s*/\s*100", html):
    print("FAIL: expected 20% multiplier logic in app.html")
    sys.exit(1)
if not proof.is_file() or proof.stat().st_size < 4096:
    print("FAIL: missing or empty live screenshot proof.png")
    sys.exit(1)

print(f"PASS: Playbook 01 verified (app.html fixed + proof.png {proof.stat().st_size} bytes)")
