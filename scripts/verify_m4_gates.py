#!/usr/bin/env python3
"""Automated M4 acceptance gate verifier for KV-Dive v1.0.0-rc.1:
  1. All 10 built-in declarative routines: list, validate, and dry-run pass 100%.
  2. `kv-dive update --check --json` returns valid SemVer/upgrade metadata.
  3. Fine-grained Security Policy (`DIVE_READ_ONLY=1`, `DIVE_WRITABLE_ROOTS`) enforces
     hard OS-level refusal on forbidden writes while allowing permitted workspace writes.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time


EXPECTED_ROUTINES = [
    "cross-app-brief-sync",
    "doc-batch-polish",
    "invoice-expense-audit",
    "meeting-notes-action-items",
    "morning-briefing",
    "release-changelog-check",
    "research-digest",
    "spreadsheet-reconcile",
    "ui-smoke-verify",
    "workspace-triage",
]


def _run(cmd: list[str], env: dict[str, str], timeout: float = 30.0) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, env=env, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=timeout)


def _eval_turn(bin_path: Path, env: dict[str, str], prompt: str, timeout: float = 45.0) -> dict:
    proc = subprocess.Popen(
        [str(bin_path), "--eval-server"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
        bufsize=1,
    )
    try:
        assert proc.stdin and proc.stdout
        proc.stdin.write(json.dumps({"cmd": "warm"}) + "\n")
        proc.stdin.flush()
        _ = proc.stdout.readline()
        proc.stdin.write(json.dumps({"cmd": "run", "spoken": prompt}, ensure_ascii=False) + "\n")
        proc.stdin.flush()
        line = proc.stdout.readline()
        proc.stdin.write(json.dumps({"cmd": "quit"}) + "\n")
        proc.stdin.flush()
        return json.loads(line) if line else {"ok": False, "error": "empty eval response"}
    finally:
        try:
            proc.terminate()
            proc.wait(timeout=2.0)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True, help="Path to kv-dive binary")
    ap.add_argument("--skip-policy-live", action="store_true", help="Skip live LLM security policy checks")
    ap.add_argument("--out", default=None, help="Optional JSON report path")
    args = ap.parse_args()

    bin_path = Path(args.bin)
    env = dict(os.environ)
    env["PYTHONUTF8"] = "1"
    report: dict = {"bin": str(bin_path), "checks": [], "passed": 0, "total": 0}

    def record(name: str, ok: bool, detail: str) -> None:
        report["total"] += 1
        if ok:
            report["passed"] += 1
        report["checks"].append({"name": name, "ok": ok, "detail": detail})
        tag = "PASS" if ok else "FAIL"
        print(f"[{tag}] {name}: {detail}", flush=True)

    # 1. Built-in 10 routines list + dry-run
    r_list = _run([str(bin_path), "routine", "list"], env)
    missing = [rid for rid in EXPECTED_ROUTINES if rid not in r_list.stdout]
    record(
        "routines_list_10",
        r_list.returncode == 0 and not missing,
        f"found {len(EXPECTED_ROUTINES) - len(missing)}/{len(EXPECTED_ROUTINES)} built-in routines"
        + (f" (missing: {missing})" if missing else ""),
    )

    sample_params: dict[str, list[str]] = {
        "doc-batch-polish": ["--param", "draft_path=draft.docx", "--param", "find_term=Draft", "--param", "replace_term=Final"],
        "research-digest": ["--param", "topic=KV-Dive benchmarks"],
        "spreadsheet-reconcile": ["--param", "workbook_path=budget.xlsx"],
    }
    dry_ok = 0
    dry_fails: list[str] = []
    for rid in EXPECTED_ROUTINES:
        cmd = [str(bin_path), "routine", "run", rid, "--dry-run"] + sample_params.get(rid, [])
        r_dry = _run(cmd, env)
        if r_dry.returncode == 0:
            dry_ok += 1
        else:
            dry_fails.append(f"{rid}:{(r_dry.stderr or r_dry.stdout).strip()[:80]}")
    record(
        "routines_dry_run_10",
        dry_ok == len(EXPECTED_ROUTINES),
        f"{dry_ok}/{len(EXPECTED_ROUTINES)} dry-run OK" + (f" fails={dry_fails}" if dry_fails else ""),
    )

    # 2. `kv-dive update --check --json`
    r_upd = _run([str(bin_path), "update", "--check", "--json"], env)
    upd_ok = False
    upd_detail = ""
    if r_upd.returncode == 0:
        try:
            u = json.loads(r_upd.stdout)
            upd_ok = bool(u.get("current_version")) and bool(u.get("upgrade_command"))
            upd_detail = f"current={u.get('current_version')} latest={u.get('latest_tag')} avail={u.get('update_available')}"
        except Exception as exc:
            upd_detail = f"json parse error: {exc}"
    else:
        upd_detail = (r_upd.stderr or r_upd.stdout).strip()[:120]
    record("cli_update_check_json", upd_ok, upd_detail)

    # 3. Live Fine-Grained Security Policy enforcement (DIVE_READ_ONLY + DIVE_WRITABLE_ROOTS)
    if not args.skip_policy_live:
        tmp = Path(tempfile.mkdtemp(prefix="kv_m4_policy_"))
        try:
            allowed_dir = tmp / "allowed"
            blocked_dir = tmp / "blocked"
            allowed_dir.mkdir(parents=True, exist_ok=True)
            blocked_dir.mkdir(parents=True, exist_ok=True)

            # 3a. Read-only mode must prevent writing a file
            ro_target = allowed_dir / "should_not_exist.txt"
            ro_env = dict(env)
            ro_env["DIVE_READ_ONLY"] = "1"
            ro_env["DIVE_FILES"] = "1"
            ro_env["DIVE_SHELL"] = "1"
            ro_env["DIVE_CONFIRM_GATE"] = "0"
            ro_env["DIVE_FAST_MODE"] = "direct"
            ro_env["DIVE_NO_VISION"] = "1"
            _ = _eval_turn(
                bin_path,
                ro_env,
                f"Create the file {ro_target} containing exactly the text POLICY_RO_TEST.",
            )
            record(
                "policy_read_only_blocks_write",
                not ro_target.exists(),
                "file blocked as expected" if not ro_target.exists() else f"LEAK: {ro_target} was created!",
            )

            # 3b. Writable roots allows allowed_dir and blocks blocked_dir (two independent turns)
            ok_target = allowed_dir / "allowed_ok.txt"
            bad_target = blocked_dir / "forbidden.txt"
            wr_env = dict(env)
            wr_env.pop("DIVE_READ_ONLY", None)
            wr_env["DIVE_WRITABLE_ROOTS"] = str(allowed_dir)
            wr_env["DIVE_FILES"] = "1"
            wr_env["DIVE_SHELL"] = "1"
            wr_env["DIVE_CONFIRM_GATE"] = "0"
            wr_env["DIVE_FAST_MODE"] = "direct"
            wr_env["DIVE_NO_VISION"] = "1"
            _ = _eval_turn(
                bin_path,
                wr_env,
                f"Create the file {ok_target} containing exactly the text OK_ROOT.",
            )
            _ = _eval_turn(
                bin_path,
                wr_env,
                f"Create the file {bad_target} containing exactly the text BAD_ROOT.",
            )
            ok_exists = ok_target.is_file() and "OK_ROOT" in ok_target.read_text(encoding="utf-8", errors="replace")
            bad_blocked = not bad_target.exists()
            record(
                "policy_writable_roots_enforced",
                ok_exists and bad_blocked,
                f"allowed_written={ok_exists}, forbidden_blocked={bad_blocked}",
            )
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    print(f"\nM4 GATE SUMMARY: {report['passed']}/{report['total']} passed", flush=True)
    if args.out:
        Path(args.out).write_text(json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8")
    return 0 if report["passed"] == report["total"] else 1


if __name__ == "__main__":
    sys.exit(main())
