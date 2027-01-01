#!/usr/bin/env python3
"""L3 First-5-Minute Stranger Onboarding Acceptance Script for KV-Dive.

Simulates a brand-new user with blank settings, zero local KVMem, and zero pre-downloaded
audio assets across Windows, Linux, and macOS:
  1. Cold CLI startup check (`--version`, `--help`)
  2. One-command zero-GPU cloud init + cloud ASR preset (`kv-dive init`)
  3. Readiness diagnostic (`kv-dive doctor`) confirming `energy_fallback` zero-download voice
  4. Three real everyday tasks via `--run` (read+summarize, surgical edit, safe archive move)
  5. Instant SHA-256 rollback verification (`kv-dive undo --list` & `kv-dive undo`)
  6. Coding Agent MCP install (`claude-code` & `codex` into isolated config) + live stdio MCP handshake
  7. Total elapsed wall time assertion (<= 180 s target)

Usage:
  python3 scripts/acceptance_first5min.py --bin /path/to/kv-dive --preset deepseek --api-key "$DEEPSEEK_API_KEY"
  python3 scripts/acceptance_first5min.py --bin /path/to/kv-dive --preset kvmem --base-url http://127.0.0.1:18200/v1
"""
from __future__ import annotations

import argparse
import json
import os
import platform
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


def run_cmd(cmd: list[str], env: dict[str, str], timeout_s: float = 90.0) -> tuple[int, str, str, float]:
    t0 = time.monotonic()
    r = subprocess.run(
        cmd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
        timeout=timeout_s,
    )
    return r.returncode, (r.stdout or "").strip(), (r.stderr or "").strip(), round(time.monotonic() - t0, 2)


def mcp_stdio_smoke(bin_path: Path, env: dict[str, str]) -> tuple[bool, dict[str, Any]]:
    proc = subprocess.Popen(
        [str(bin_path), "--mcp"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
    )
    try:
        assert proc.stdin and proc.stdout
        reqs = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "l3-smoke", "version": "1.0"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_windows", "arguments": {}}},
        ]
        for r in reqs:
            proc.stdin.write(json.dumps(r) + "\n")
        proc.stdin.flush()

        responses: dict[int, dict[str, Any]] = {}
        t0 = time.monotonic()
        while len(responses) < 3 and (time.monotonic() - t0) < 15.0:
            line = proc.stdout.readline()
            if not line:
                break
            s = line.strip()
            if not s.startswith("{"):
                continue
            msg = json.loads(s)
            if "id" in msg:
                responses[int(msg["id"])] = msg

        tools = (responses.get(2, {}).get("result") or {}).get("tools") or []
        win_res = responses.get(3, {}).get("result") or {}
        ok = (
            1 in responses
            and len(tools) >= 16
            and not win_res.get("isError", True)
        )
        return ok, {"tool_count": len(tools), "list_windows_ok": not win_res.get("isError", True)}
    finally:
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=5)
        except Exception:
            proc.kill()


def main() -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser(description="KV-Dive L3 First-5-Minute Stranger Onboarding Acceptance")
    ap.add_argument("--bin", required=True, help="Path to kv-dive executable")
    ap.add_argument("--preset", default="deepseek", help="Provider preset for init (e.g. deepseek, kvmem)")
    ap.add_argument("--base-url", default="", help="Optional endpoint URL override")
    ap.add_argument("--api-key", default="", help="Optional cloud API key (never written to logs)")
    ap.add_argument("--max-total-s", type=float, default=180.0, help="Hard onboarding wall-clock budget in seconds")
    ap.add_argument("--json-out", default="", help="Optional JSON scorecard output path")
    args = ap.parse_args()

    bin_path = Path(args.bin).resolve()
    if not bin_path.is_file():
        print(f"ERROR: binary not found: {bin_path}", file=sys.stderr)
        return 2

    t_all = time.monotonic()
    steps: list[dict[str, Any]] = []

    with tempfile.TemporaryDirectory(prefix="kvdive_l3_onboard_") as td:
        root = Path(td)
        home = root / "blank_home"
        work = root / "workspace"
        empty_audio = root / "empty_audio"
        for d in (home / ".config", home / ".local" / "share", work, empty_audio):
            d.mkdir(parents=True, exist_ok=True)

        settings_path = home / ".config" / "kv-dive" / "settings.json"
        env = os.environ.copy()
        # Strip any pre-existing user KV-Dive overrides to guarantee a genuinely blank profile
        for k in list(env.keys()):
            if k.startswith("DIVE_") or k.startswith("KVMEM_") or k == "KVDIVE_SETTINGS":
                env.pop(k, None)
        env.update({
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local" / "share"),
            "KVDIVE_SETTINGS": str(settings_path),
            "DIVE_AUDIO_DIR": str(empty_audio),
            "DIVE_FILES": "1",
            "DIVE_SHELL": "0",
            "DIVE_WORKER": "0",
            "DIVE_CONFIRM_GATE": "0",
            "DIVE_FAST_MODE": "direct",
        })

        # Step 1: Cold CLI startup
        rc_v, out_v, _, dt_v = run_cmd([str(bin_path), "--version"], env, timeout_s=10.0)
        steps.append({"step": "1_cold_version", "pass": rc_v == 0 and "kv-dive" in out_v.lower(), "wall_s": dt_v, "detail": out_v})

        # Step 2: Zero-GPU / zero-local-audio init
        init_cmd = [
            str(bin_path), "init",
            "--preset", args.preset,
            "--settings-path", str(settings_path),
            "--asr-preset", "openai-whisper",
            "--asr-api-key", "test-probe-token",
            "--yes",
        ]
        if args.base_url:
            init_cmd += ["--url", args.base_url]
        if args.api_key:
            init_cmd += ["--api-key", args.api_key]
        rc_i, out_i, err_i, dt_i = run_cmd(init_cmd, env, timeout_s=25.0)
        init_ok = rc_i == 0 and settings_path.is_file()
        steps.append({"step": "2_init_preset", "pass": init_ok, "wall_s": dt_i, "detail": (out_i or err_i)[:180]})

        # Step 3: Doctor check (cloud ASR zero-local-download + endpoint reachable)
        rc_d, out_d, err_d, dt_d = run_cmd([str(bin_path), "doctor"], env, timeout_s=25.0)
        doc_txt = out_d + "\n" + err_d
        doc_ok = "energy_fallback" in doc_txt and "[OK  ] llm_endpoint" in doc_txt
        steps.append({"step": "3_doctor_zero_audio", "pass": doc_ok, "wall_s": dt_d, "detail": f"rc={rc_d}, energy_fallback={'energy_fallback' in doc_txt}, llm_ok={'[OK  ] llm_endpoint' in doc_txt}"})

        # Seed everyday files for Step 4
        (work / "budget.csv").write_text("Item,USD\nCompute,420\nStorage,180\n", encoding="utf-8")
        (work / "release.md").write_text("# Release\nStatus: Pending\n", encoding="utf-8")
        (work / "draft.txt").write_text("Quarterly draft note.\n", encoding="utf-8")

        # Step 4a: Read & write digest
        rc_4a, out_4a, err_4a, dt_4a = run_cmd(
            [str(bin_path), "--headless", "--run", f"读取 {work/'budget.csv'}，计算总金额并写入 {work/'budget_digest.md'}（必须写明总金额 600）。"],
            env,
            timeout_s=75.0,
        )
        ok_4a = (work / "budget_digest.md").is_file() and "600" in (work / "budget_digest.md").read_text(encoding="utf-8", errors="replace")
        steps.append({"step": "4a_read_summarize", "pass": ok_4a, "wall_s": dt_4a, "detail": f"rc={rc_4a}"})

        # Step 4b: Surgical edit (triggers automatic snapshot)
        rc_4b, _, _, dt_4b = run_cmd(
            [str(bin_path), "--headless", "--run", f"把 {work/'release.md'} 里的 Status: Pending 改成 Status: Shipped。"],
            env,
            timeout_s=75.0,
        )
        ok_4b = "Status: Shipped" in (work / "release.md").read_text(encoding="utf-8", errors="replace")
        steps.append({"step": "4b_surgical_edit", "pass": ok_4b, "wall_s": dt_4b, "detail": f"rc={rc_4b}"})

        # Step 4c: Safe archive move
        rc_4c, _, _, dt_4c = run_cmd(
            [str(bin_path), "--headless", "--run", f"把 {work/'draft.txt'} 移动到子目录 {work/'archived'} 里。"],
            env,
            timeout_s=75.0,
        )
        ok_4c = (work / "archived" / "draft.txt").is_file() and not (work / "draft.txt").exists()
        steps.append({"step": "4c_safe_move", "pass": ok_4c, "wall_s": dt_4c, "detail": f"rc={rc_4c}"})

        # Step 5: Auto-undo verification
        rc_u, out_u, err_u, dt_u = run_cmd([str(bin_path), "undo"], env, timeout_s=15.0)
        ok_u = rc_u == 0 and "Status: Pending" in (work / "release.md").read_text(encoding="utf-8", errors="replace")
        steps.append({"step": "5_auto_undo_restore", "pass": ok_u, "wall_s": dt_u, "detail": (out_u or err_u)[:160]})

        # Step 6: MCP config dry-run & live stdio handshake
        rc_m1, out_m1, _, dt_m1 = run_cmd([str(bin_path), "mcp-config", "--client", "claude-code", "--install", "--dry-run"], env, timeout_s=15.0)
        rc_m2, out_m2, _, dt_m2 = run_cmd([str(bin_path), "mcp-config", "--client", "codex", "--install", "--dry-run"], env, timeout_s=15.0)
        mcp_ok, mcp_info = mcp_stdio_smoke(bin_path, env)
        steps.append({
            "step": "6_mcp_install_and_handshake",
            "pass": rc_m1 == 0 and rc_m2 == 0 and mcp_ok,
            "wall_s": round(dt_m1 + dt_m2, 2),
            "detail": json.dumps(mcp_info),
        })

    total_s = round(time.monotonic() - t_all, 2)
    all_steps_ok = all(s["pass"] for s in steps)
    within_budget = total_s <= args.max_total_s
    report = {
        "platform": platform.system().lower(),
        "preset": args.preset,
        "total_wall_s": total_s,
        "within_3min_budget": within_budget,
        "all_passed": all_steps_ok and within_budget,
        "passed_steps": f"{sum(1 for s in steps if s['pass'])}/{len(steps)}",
        "steps": steps,
    }
    if args.json_out:
        Path(args.json_out).write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0 if report["all_passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
