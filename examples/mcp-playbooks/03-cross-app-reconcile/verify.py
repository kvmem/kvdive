#!/usr/bin/env python3
"""Deterministic verification for Playbook 03."""
from pathlib import Path
import sys

here = Path(__file__).resolve().parent
rep = here / "reconciliation_report.md"
proof = here / "portal_proof.png"

if not rep.is_file():
    print("FAIL: missing reconciliation_report.md")
    sys.exit(1)
body = rep.read_text(encoding="utf-8", errors="replace")
for needle in ("INV-102", "680", "740", "60"):
    if needle not in body:
        print(f"FAIL: reconciliation_report.md missing {needle!r}")
        sys.exit(1)
if not proof.is_file() or proof.stat().st_size < 4096:
    print("FAIL: missing or empty portal_proof.png")
    sys.exit(1)

print(f"PASS: Playbook 03 verified (INV-102 delta=60 + portal_proof.png {proof.stat().st_size} bytes)")
