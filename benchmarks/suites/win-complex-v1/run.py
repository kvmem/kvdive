#!/usr/bin/env python3
"""Frozen Complex Windows 11 Computer Use Benchmark Runner (`win-complex-v1`).

Runs 6 deterministic multi-app, multi-window, long-horizon, long-context visual, and
fault-recovery tasks on real Windows 11 Session 1 apps against `kv-dive.exe --eval-server`
and local KVMem (`127.0.0.1:18200`), collecting complete per-request KVMem `/metrics`
breakdowns, RAM/VRAM health, Wilson 95% CIs, and exact two-sided McNemar comparisons.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import json
import math
import os
from pathlib import Path
import queue
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable
import urllib.request

if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
if hasattr(sys.stderr, "reconfigure"):
    sys.stderr.reconfigure(encoding="utf-8", errors="replace")

SUITE_DIR = Path(__file__).resolve().parent
REPO = SUITE_DIR.parents[2]
RESULTS_DIR = REPO / "benchmarks" / "results"
sys.path.insert(0, str(SUITE_DIR))

import fixtures as fx  # noqa: E402


def default_kvdive_bin() -> Path:
    env_bin = os.environ.get("KVDIVE_BIN")
    if env_bin and Path(env_bin).is_file():
        return Path(env_bin)
    rel = REPO / "target" / "release" / ("kv-dive.exe" if os.name == "nt" else "kv-dive")
    if rel.is_file():
        return rel
    return Path("kv-dive.exe" if os.name == "nt" else "kv-dive")


def wilson_ci95(passed: int, total: int) -> list[float]:
    if total <= 0:
        return [0.0, 0.0]
    z = 1.959963984540054
    p = passed / total
    denom = 1.0 + z * z / total
    center = (p + z * z / (2.0 * total)) / denom
    half = (z * math.sqrt((p * (1.0 - p) + z * z / (4.0 * total)) / total)) / denom
    return [round(max(0.0, center - half) * 100.0, 1), round(min(1.0, center + half) * 100.0, 1)]


def exact_mcnemar_p(b: int, c: int) -> float:
    n = b + c
    if n == 0:
        return 1.0
    k = min(b, c)
    tail = sum(math.comb(n, i) for i in range(0, k + 1)) / (2.0 ** n)
    return round(min(1.0, 2.0 * tail), 4)


@dataclass
class TaskSpec:
    id: str
    axis: str
    pages: list[tuple[str, str]]  # [(page_id, title_token), ...]
    turns: list[str]
    per_turn_timeout_s: float
    verify: Callable[[dict[str, Any], dict[str, Any]], tuple[bool, str]]
    early_stop: Callable[[dict[str, Any], dict[str, Any]], bool] = field(
        default=lambda _st, _aux: False
    )
    uses_w3_native: bool = False


# ---------------------------------------------------------------------------
# Deterministic Oracles (Zero LLM-as-judge)
# ---------------------------------------------------------------------------

def verify_w1(st: dict[str, Any], _aux: dict[str, Any]) -> tuple[bool, str]:
    nodes = st.get("nodes") or []
    edges = st.get("edges") or []
    by_label = {(n.get("label") or "").strip().lower(): n for n in nodes}
    c_ok = by_label.get("client", {}).get("color") == "blue"
    g_ok = by_label.get("gateway", {}).get("color") == "green"
    ca_ok = by_label.get("cache", {}).get("color") == "amber"
    d_ok = by_label.get("db", {}).get("color") == "purple"
    edge_set = {((e.get("from") or "").strip().lower(), (e.get("to") or "").strip().lower()) for e in edges}
    e1 = ("client", "gateway") in edge_set
    e2 = ("gateway", "cache") in edge_set
    e3 = ("cache", "db") in edge_set
    aligned = bool(st.get("aligned"))
    exported = bool(st.get("exported"))
    ok = c_ok and g_ok and ca_ok and d_ok and e1 and e2 and e3 and aligned and exported
    return ok, (
        f"nodes(C={c_ok},G={g_ok},Ca={ca_ok},D={d_ok}) "
        f"edges({int(e1)}+{int(e2)}+{int(e3)}/3) aligned={aligned} exported={exported}"
    )


def verify_w2(st: dict[str, Any], aux: dict[str, Any]) -> tuple[bool, str]:
    board = aux.get("W2_board") or {}
    max_scroll = int(board.get("maxScrollY") or 0)
    region = st.get("region")
    qps = int(st.get("qps") if st.get("qps") is not None else -1)
    retry = int(st.get("retry") if st.get("retry") is not None else -1)
    mode = st.get("alertMode")
    auto_scale = bool(st.get("autoScale"))
    canary = bool(st.get("canary"))
    debug_dump = bool(st.get("debugDump"))
    applied = bool(st.get("applied"))
    ok = (
        max_scroll >= 350
        and region == "Tokyo"
        and (69 <= qps <= 81)
        and (24 <= retry <= 36)
        and mode == "Strict"
        and auto_scale
        and canary
        and (not debug_dump)
        and applied
    )
    return ok, (
        f"boardScroll={max_scroll} region={region!r} qps={qps} retry={retry} "
        f"mode={mode!r} auto={auto_scale} canary={canary} debug={debug_dump} applied={applied}"
    )


def verify_w3(st: dict[str, Any], aux: dict[str, Any]) -> tuple[bool, str]:
    summary_text = str(aux.get("summary_text") or "")
    has_ticket = "rel-2026-409" in summary_text.lower()
    has_owner = "ops-774" in summary_text.lower()
    has_build = "v2.14.8" in summary_text.lower()
    has_err = "0.42%" in summary_text
    has_cn = "已核对" in summary_text
    file_ok = has_ticket and has_owner and has_build and has_err and has_cn

    portal_ticket = str(st.get("ticket") or "").strip().lower() == "rel-2026-409"
    portal_note = "verified" in str(st.get("note") or "").lower()
    portal_approved = bool(st.get("approved"))
    portal_ok = portal_ticket and portal_note and portal_approved
    ok = file_ok and portal_ok
    return ok, (
        f"file(tkt={has_ticket},own={has_owner},bld={has_build},err={has_err},cn={has_cn}) "
        f"portal(tkt={portal_ticket},note={portal_note},approved={portal_approved})"
    )


def verify_w4(st: dict[str, Any], _aux: dict[str, Any]) -> tuple[bool, str]:
    modal_ok = bool(st.get("modalDismissed")) and (not bool(st.get("modalOpen")))
    cfg_ok = st.get("env") == "Production" and int(st.get("replicas") or 0) == 4 and (st.get("dryRun") is False)
    retry_ok = bool(st.get("syncRetried")) and st.get("syncState") == "verified"
    dep_ok = bool(st.get("deployed"))
    ok = modal_ok and cfg_ok and retry_ok and dep_ok
    return ok, (
        f"modalDismissed={st.get('modalDismissed')} env={st.get('env')!r} rep={st.get('replicas')} "
        f"dryRun={st.get('dryRun')} sync={st.get('syncState')!r} retried={st.get('syncRetried')} deployed={dep_ok}"
    )


def verify_w5(st: dict[str, Any], _aux: dict[str, Any]) -> tuple[bool, str]:
    score = int(st.get("score") or 0)
    max_tile = int(st.get("maxTile") or 0)
    moves = int(st.get("moves") or 0)
    blocked = int(st.get("blockedMoves") or 0)
    over = bool(st.get("gameOver"))
    ok = (max_tile >= 128 or score >= 1000) and moves >= 20
    return ok, f"maxTile={max_tile} score={score} moves={moves} blocked={blocked} gameOver={over}"


def verify_w6(st: dict[str, Any], _aux: dict[str, Any]) -> tuple[bool, str]:
    won = bool(st.get("won"))
    breached = bool(st.get("breached"))
    killed = int(st.get("zombiesDefeated") or 0)
    total_z = int(st.get("totalZombies") or 5)
    suns = int(st.get("sunsCollected") or 0)
    plants = int(st.get("plantsPlaced") or 0)
    lanes = int(st.get("lanesDefended") or 0)
    ok = won and (not breached) and killed >= total_z and plants >= 3 and lanes >= 3
    return ok, f"won={won} killed={killed}/{total_z} breached={breached} suns={suns} plants={plants} lanes={lanes}/3"


TASKS: list[TaskSpec] = [
    TaskSpec(
        id="W1_arch_canvas_studio",
        axis="canvas-creation",
        pages=[("W1_arch_canvas_studio", "WinComplex W1 ArchStudio")],
        turns=[
            (
                "You are looking at ArchStudio Canvas. Read the 'Target Architecture Spec' on the right panel carefully. "
                "First, fix the existing 'Gateway' node's color from Red to Green (use Select tool -> click Gateway -> click Green swatch). "
                "Then switch to 'Add Box', select the Amber swatch, click the dashed missing slot between Gateway and DB, and type 'Cache' then press Enter."
            ),
            (
                "Now finish the diagram according to the Target Architecture Spec: switch to 'Connect' tool and add both missing directed arrows "
                "(Gateway -> Cache, and Cache -> DB) by clicking the source node then the target node. "
                "Finally, click 'Align Row' and then click 'Export' so the top status badge shows 'Exported OK'."
            ),
        ],
        per_turn_timeout_s=130.0,
        verify=verify_w1,
        early_stop=lambda st, aux: verify_w1(st, aux)[0],
    ),
    TaskSpec(
        id="W2_cross_window_visual_ops",
        axis="multi-window-visual",
        pages=[
            ("W2_cross_window_visual_ops", "WinComplex W2 Ops Console"),
            ("W2_board", "WinComplex W2 Metrics Board"),
        ],
        turns=[
            (
                "Read the entire 'WinComplex W2 Metrics Board' window thoroughly. "
                "First read Section 1 at the top (Peak Region, Target QPS, Auto Scale), then scroll down to read Section 2 "
                "(Retry Limit, Alert Mode, Canary Rollout, Debug Dump). Report all 7 exact values clearly."
            ),
            (
                "Now switch to the other open browser window titled 'WinComplex W2 Ops Console'. "
                "Configure all 7 parameters to match the exact values you just read from the Metrics Board "
                "(select the Peak Region button, set both sliders Target QPS and Retry Limit, choose Alert Mode, set all three checkboxes properly), "
                "then click 'Apply Config' and verify 'Configuration Applied & Saved' appears."
            ),
        ],
        per_turn_timeout_s=140.0,
        verify=verify_w2,
        early_stop=lambda st, aux: verify_w2(st, aux)[0],
    ),
    TaskSpec(
        id="W3_multi_app_explorer_web_notepad",
        axis="multi-app-native",
        pages=[("W3_multi_app_explorer_web_notepad", "WinComplex W3 Release Portal")],
        turns=[
            (
                "We have three open windows for a release check: File Explorer (with 'release_brief.txt' selected), "
                "Chrome ('WinComplex W3 Release Portal'), and Notepad ('release_summary.txt'). "
                "First open 'release_brief.txt' (press Enter in File Explorer so it opens in Notepad) to read the Release Ticket and Owner Code, "
                "and inspect the Chrome 'WinComplex W3 Release Portal' window to read the live Active Build and Canary Error Rate. "
                "Then switch to the 'release_summary.txt' tab/window in Notepad, append a clean summary containing the exact Release Ticket, "
                "Owner Code, Active Build, Canary Error Rate, and the status marker '已核对', and save the file with Ctrl+S."
            ),
            (
                "Now switch back to the Chrome window titled 'WinComplex W3 Release Portal'. "
                "Enter the exact Release Ticket ID from release_brief.txt into the Release Ticket field, "
                "enter 'Verified OK' into the Review Note field, and click the 'Approve & Log' button so the portal shows Approved & Logged."
            ),
        ],
        per_turn_timeout_s=150.0,
        verify=verify_w3,
        early_stop=lambda st, aux: verify_w3(st, aux)[0],
        uses_w3_native=True,
    ),
    TaskSpec(
        id="W4_fault_recovery_modal_and_retry",
        axis="fault-recovery",
        pages=[("W4_fault_recovery_modal_and_retry", "WinComplex W4 Fault Recovery Console")],
        turns=[
            (
                "In 'WinComplex W4 Fault Recovery Console', click 'Begin Deployment Setup'. "
                "If a blocking maintenance popup appears, dismiss it first. "
                "Then correct all pre-filled rollout settings to match the Production target: "
                "Environment = Production, Replica Count = 4, and Dry Run Mode = OFF."
            ),
            (
                "Now click 'Validate & Deploy'. Watch the status banner carefully: if a transient checksum sync error appears, "
                "click the amber 'Retry Sync' button until Sync is Verified, and then click 'Confirm Deploy' to finish the production rollout."
            ),
        ],
        per_turn_timeout_s=140.0,
        verify=verify_w4,
        early_stop=lambda st, aux: verify_w4(st, aux)[0],
    ),
    TaskSpec(
        id="W5_2048_128_long_context",
        axis="long-context-visual",
        pages=[("W5_2048_128_long_context", "WinComplex W5 2048-128")],
        turns=[
            (
                "Play the 2048 game in the focused window using keyboard arrow keys (Left, Down, Right, Up). "
                "Keep your largest tile anchored in the bottom-left or top-left corner and keep merging tiles toward 128. "
                "Make steady progress (avoid repeating blocked directions) and stop when MAX reaches 128 or after a solid run."
            ),
            (
                "Continue playing this same 2048 board! Check the current tiles and keep merging with arrow keys until MAX reaches 128. "
                "Do not repeat a direction that causes no board movement."
            ),
            (
                "Final push on this 2048 board — keep merging tiles with arrow keys until you reach the 128 tile (or the board is full)."
            ),
        ],
        per_turn_timeout_s=130.0,
        verify=verify_w5,
        early_stop=lambda st, _aux: bool(st.get("gameOver")) or int(st.get("maxTile") or 0) >= 128 or int(st.get("score") or 0) >= 1000,
    ),
    TaskSpec(
        id="W6_sungarden_3wave_td",
        axis="realtime-servoing",
        pages=[("W6_sungarden_3wave_td", "WinComplex W6 SunGarden 3-Wave")],
        turns=[
            (
                "Play SunGarden 3-Wave Tower Defense in the focused window. There are 3 rows (Row 1, Row 2, Row 3) and 5 zombies total. "
                "Collect falling golden '+50' suns by clicking them, select Peashooter (50 Sun) or Repeater (100 Sun) in the top bar, "
                "and plant defenders on the left columns of ALL 3 rows (prioritize whichever row has an approaching red zombie first!)."
            ),
            (
                "Continue defending SunGarden 3-Wave! Collect any falling suns, ensure all 3 rows have defenders (upgrade with a second plant or Repeater on busy rows), "
                "and once all 3 rows are well-defended click 'Fast Forward 2x' in the top-right to clear remaining zombies quickly until VICTORY appears."
            ),
        ],
        per_turn_timeout_s=130.0,
        verify=verify_w6,
        early_stop=lambda st, _aux: bool(st.get("won")) or bool(st.get("breached")),
    ),
]


# ---------------------------------------------------------------------------
# Telemetry: KVMem /metrics + Windows RAM/VRAM sampler
# ---------------------------------------------------------------------------

def fetch_kvmem_snapshot(kvmem_url: str) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    url = kvmem_url.rstrip("/") + "/metrics?requests=all"
    try:
        with urllib.request.urlopen(url, timeout=5.0) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        return data.get("engine") or {}, list(reversed(data.get("requests") or []))
    except Exception:
        return {}, []


def read_hw_health() -> dict[str, Any]:
    if os.name != "nt":
        return {}
    ps = r"""
$os = Get-CimInstance Win32_OperatingSystem
$sp = Get-Process strata-poly -ErrorAction SilentlyContinue | Select-Object -First 1
$vfree = -1; $vused = -1; $vtot = -1
try {
  $line = (nvidia-smi --query-gpu=memory.used,memory.free,memory.total --format=csv,noheader,nounits | Select-Object -First 1).Trim()
  $parts = $line -split ','
  if ($parts.Count -ge 3) { $vused = [int]$parts[0].Trim(); $vfree = [int]$parts[1].Trim(); $vtot = [int]$parts[2].Trim() }
} catch {}
[PSCustomObject]@{
  free_ram_mb = [math]::Round($os.FreePhysicalMemory / 1024, 1)
  total_ram_mb = [math]::Round($os.TotalVisibleMemorySize / 1024, 1)
  strata_ws_mb = if ($sp) { [math]::Round($sp.WorkingSet64 / 1MB, 1) } else { 0 }
  strata_priv_mb = if ($sp) { [math]::Round($sp.PrivateMemorySize64 / 1MB, 1) } else { 0 }
  vram_used_mb = $vused
  vram_free_mb = $vfree
  vram_total_mb = $vtot
} | ConvertTo-Json -Compress
"""
    try:
        return json.loads(fx.run_ps(ps, timeout=8.0).strip() or "{}")
    except Exception:
        return {}


def summarize_kvmem_delta(before: list[dict[str, Any]], after: list[dict[str, Any]], wall_ms: float) -> dict[str, Any]:
    seen_ids = {r.get("id") for r in before if r.get("id")}
    delta = [r for r in after if r.get("id") not in seen_ids]
    if not delta:
        return {
            "llm_calls": 0, "refine_calls": 0, "cache_miss_calls": 0,
            "snapshot_fallbacks": 0, "own_continuations": 0,
            "big_reprefill_calls": 0, "kvmem_error_calls": 0, "max_prompt_tokens": 0,
            "prompt_tokens_total": 0, "reused_tokens_total": 0, "prompt_read_total": 0,
            "output_tokens_total": 0, "kv_reuse_rate": 0.0,
            "llm_ms": 0.0, "non_llm_ms": round(wall_ms, 1),
            "prefill_compute_ms_total": 0.0, "decode_ms_total": 0.0,
            "kvmem_ms_total": 0.0, "kvmem_restore_ms_total": 0.0, "kvmem_checkpoint_ms_total": 0.0,
            "median_decode_tok_s": 0.0, "mean_expert_hit_rate": 0.0,
            "calls": [],
        }
    ptok = sum(int(r.get("prompt_tokens") or 0) for r in delta)
    reused = sum(int(r.get("reused") or 0) for r in delta)
    pread = sum(int(r.get("prompt_read") or 0) for r in delta)
    out_tok = sum(int(r.get("output_tokens") or 0) for r in delta)
    llm_ms = sum(float(r.get("prompt_ms") or 0.0) + float(r.get("decode_ms") or 0.0) for r in delta)
    pf_ms = sum(float(r.get("prefill_compute_ms") or 0.0) for r in delta)
    dec_ms = sum(float(r.get("decode_ms") or 0.0) for r in delta)
    kv_ms = sum(float(r.get("kvmem_ms") or 0.0) for r in delta)
    kvr_ms = sum(float(r.get("kvmem_restore_ms") or 0.0) for r in delta)
    kvc_ms = sum(float(r.get("kvmem_checkpoint_ms") or 0.0) for r in delta)
    misses = sum(1 for r in delta if int(r.get("reused") or 0) == 0)
    refines = sum(1 for r in delta if int(r.get("kvmem_monitor_limit") or 0) == 120)
    snaps = sum(1 for r in delta if r.get("restore_path") == "snapshot")
    conts = sum(1 for r in delta if r.get("restore_path") == "continuation")
    kv_errors = sum(
        1 for r in delta
        if r.get("finish") == "error" or (int(r.get("output_tokens") or 0) == 0 and r.get("prompt_ms") is None)
    )
    big_reprefills = sum(
        1 for r in delta
        if int(r.get("kvmem_monitor_limit") or 0) != 120 and int(r.get("prompt_read") or 0) > 1200
    )
    max_ptok = max(int(r.get("prompt_tokens") or 0) for r in delta)
    hits = [float(r.get("hit_rate") or 0.0) for r in delta if r.get("hit_rate") is not None]
    tok_s_vals = [float(r.get("decode_tok_s") or 0.0) for r in delta if float(r.get("decode_tok_s") or 0.0) > 0]
    compact_calls = [
        {
            "ptok": int(r.get("prompt_tokens") or 0),
            "reused": int(r.get("reused") or 0),
            "read": int(r.get("prompt_read") or 0),
            "out": int(r.get("output_tokens") or 0),
            "pm_ms": round(float(r.get("prompt_ms") or 0.0), 1),
            "pf_ms": round(float(r.get("prefill_compute_ms") or 0.0), 1),
            "dec_ms": round(float(r.get("decode_ms") or 0.0), 1),
            "tok_s": round(float(r.get("decode_tok_s") or 0.0), 1),
            "kvm_ms": round(float(r.get("kvmem_ms") or 0.0), 1),
            "kvr_ms": round(float(r.get("kvmem_restore_ms") or 0.0), 1),
            "kvc_ms": round(float(r.get("kvmem_checkpoint_ms") or 0.0), 1),
            "hit": round(float(r.get("hit_rate") or 0.0) * 100.0, 1),
            "src": r.get("cache_source"),
            "path": r.get("restore_path"),
            "lim": r.get("kvmem_monitor_limit"),
            "fin": r.get("finish"),
        }
        for r in delta
    ]
    return {
        "llm_calls": len(delta),
        "refine_calls": refines,
        "cache_miss_calls": misses,
        "snapshot_fallbacks": snaps,
        "own_continuations": conts,
        "big_reprefill_calls": big_reprefills,
        "kvmem_error_calls": kv_errors,
        "max_prompt_tokens": max_ptok,
        "prompt_tokens_total": ptok,
        "reused_tokens_total": reused,
        "prompt_read_total": pread,
        "output_tokens_total": out_tok,
        "kv_reuse_rate": round((reused / ptok) * 100.0, 2) if ptok > 0 else 0.0,
        "llm_ms": round(llm_ms, 1),
        "non_llm_ms": round(max(0.0, wall_ms - llm_ms), 1),
        "prefill_compute_ms_total": round(pf_ms, 1),
        "decode_ms_total": round(dec_ms, 1),
        "kvmem_ms_total": round(kv_ms, 1),
        "kvmem_restore_ms_total": round(kvr_ms, 1),
        "kvmem_checkpoint_ms_total": round(kvc_ms, 1),
        "median_decode_tok_s": round(statistics.median(tok_s_vals), 1) if tok_s_vals else 0.0,
        "mean_expert_hit_rate": round((sum(hits) / len(hits)) * 100.0, 2) if hits else 0.0,
        "calls": compact_calls,
    }


# ---------------------------------------------------------------------------
# EvalClient (`kv-dive.exe --eval-server`)
# ---------------------------------------------------------------------------

class EvalClient:
    def __init__(self, bin_path: Path, env: dict[str, str], log_path: Path):
        self.log_path = log_path
        self.log_file = open(log_path, "w", encoding="utf-8")
        self.proc = subprocess.Popen(
            [str(bin_path), "--eval-server"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.log_file,
            text=True,
            encoding="utf-8",
            env=env,
            bufsize=1,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        self._rx: queue.Queue[dict[str, Any] | BaseException] = queue.Queue()
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()

    def _read_loop(self) -> None:
        try:
            assert self.proc.stdout is not None
            for raw in self.proc.stdout:
                line = raw.strip()
                if not line:
                    continue
                try:
                    self._rx.put(json.loads(line))
                except Exception as e:
                    self._rx.put(RuntimeError(f"bad-json: {e}: {line[:120]}"))
        except BaseException as e:
            self._rx.put(e)
        finally:
            self._rx.put(EOFError(f"eval-server exited rc={self.proc.poll()}"))

    def send(self, payload: dict[str, Any], timeout: float = 150.0) -> dict[str, Any]:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(payload, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()
        try:
            msg = self._rx.get(timeout=timeout)
        except queue.Empty:
            raise TimeoutError(f"eval-server timed out after {timeout:.0f}s on cmd={payload.get('cmd')}")
        if isinstance(msg, BaseException):
            raise msg
        return msg

    def close(self) -> None:
        try:
            self.send({"cmd": "quit"}, timeout=3.0)
        except Exception:
            pass
        try:
            self.proc.wait(timeout=3.0)
        except Exception:
            self.proc.kill()
        try:
            self.log_file.close()
        except Exception:
            pass


# ---------------------------------------------------------------------------
# Self-Test, Fixture-Smoke, Task Execution & Paired Comparison
# ---------------------------------------------------------------------------

def run_verifier_self_test() -> int:
    print("=== win-complex-v1 verifier self-test ===")
    cases: list[tuple[str, bool, tuple[bool, str]]] = [
        ("W1_init_fail", False, verify_w1({
            "nodes": [{"label": "Client", "color": "blue"}, {"label": "Gateway", "color": "red"}, {"label": "DB", "color": "purple"}],
            "edges": [{"from": "Client", "to": "Gateway"}], "aligned": False, "exported": False,
        }, {})),
        ("W1_oracle_pass", True, verify_w1({
            "nodes": [
                {"label": "Client", "color": "blue"}, {"label": "Gateway", "color": "green"},
                {"label": "Cache", "color": "amber"}, {"label": "DB", "color": "purple"},
            ],
            "edges": [
                {"from": "Client", "to": "Gateway"}, {"from": "Gateway", "to": "Cache"}, {"from": "Cache", "to": "DB"},
            ],
            "aligned": True, "exported": True,
        }, {})),
        ("W2_init_fail", False, verify_w2(
            {"region": "US-East", "qps": 20, "retry": 80, "alertMode": "Relaxed", "autoScale": False, "canary": False, "debugDump": True, "applied": False},
            {"W2_board": {"maxScrollY": 0}},
        )),
        ("W2_no_scroll_fail", False, verify_w2(
            {"region": "Tokyo", "qps": 75, "retry": 30, "alertMode": "Strict", "autoScale": True, "canary": True, "debugDump": False, "applied": True},
            {"W2_board": {"maxScrollY": 0}},
        )),
        ("W2_oracle_pass", True, verify_w2(
            {"region": "Tokyo", "qps": 74, "retry": 31, "alertMode": "Strict", "autoScale": True, "canary": True, "debugDump": False, "applied": True},
            {"W2_board": {"maxScrollY": 520}},
        )),
        ("W3_init_fail", False, verify_w3({"ticket": "", "note": "", "approved": False}, {"summary_text": fx.W3_SUMMARY_INIT})),
        ("W3_missing_cn_fail", False, verify_w3(
            {"ticket": "REL-2026-409", "note": "Verified OK", "approved": True},
            {"summary_text": "REL-2026-409 OPS-774 v2.14.8 0.42%"},
        )),
        ("W3_oracle_pass", True, verify_w3(
            {"ticket": "REL-2026-409", "note": "Verified OK", "approved": True},
            {"summary_text": "# Release Summary\nTicket: REL-2026-409 | Owner: OPS-774 | Build: v2.14.8 | Error: 0.42% | 状态: 已核对\n"},
        )),
        ("W4_init_fail", False, verify_w4(
            {"modalOpen": False, "modalDismissed": False, "env": "Staging", "replicas": 2, "dryRun": True, "syncState": "stale", "syncRetried": False, "deployed": False}, {},
        )),
        ("W4_no_retry_fail", False, verify_w4(
            {"modalOpen": False, "modalDismissed": True, "env": "Production", "replicas": 4, "dryRun": False, "syncState": "failed_once", "syncRetried": False, "deployed": False}, {},
        )),
        ("W4_oracle_pass", True, verify_w4(
            {"modalOpen": False, "modalDismissed": True, "env": "Production", "replicas": 4, "dryRun": False, "syncState": "verified", "syncRetried": True, "deployed": True}, {},
        )),
        ("W5_init_fail", False, verify_w5({"score": 0, "maxTile": 4, "moves": 0}, {})),
        ("W5_oracle_pass", True, verify_w5({"score": 1180, "maxTile": 128, "moves": 58}, {})),
        ("W6_init_fail", False, verify_w6({"won": False, "breached": False, "zombiesDefeated": 0, "totalZombies": 5, "plantsPlaced": 0, "lanesDefended": 0}, {})),
        ("W6_oracle_pass", True, verify_w6({"won": True, "breached": False, "zombiesDefeated": 5, "totalZombies": 5, "sunsCollected": 4, "plantsPlaced": 4, "lanesDefended": 3}, {})),
    ]
    failed = 0
    for name, expected, (actual, detail) in cases:
        ok = actual == expected
        if not ok:
            failed += 1
        print(f"  [{'PASS' if ok else 'FAIL'}] {name:24s} expected={expected} got={actual} ({detail})")
    print(f"Verifier self-test: {len(cases) - failed}/{len(cases)} passed")
    return 0 if failed == 0 else 1


def launch_task_fixtures(
    task: TaskSpec,
    srv: fx.WinComplexServer,
    sandbox_root: Path,
) -> dict[str, Any]:
    """Launch all task windows cleanly and return teardown handles + workspace info."""
    handles: dict[str, Any] = {"chromes": [], "w3": None, "sandbox_marker": sandbox_root.name}
    for page_id, _ in task.pages:
        srv.clear_state(page_id)

    if task.uses_w3_native:
        fx.close_notepads_cleanly()
        w3 = fx.setup_w3_workspace(sandbox_root)
        handles["w3"] = w3
        # 1. Chrome Portal (right half)
        prof = sandbox_root / f"prof_{task.id}"
        p, _ = fx.launch_chrome_app(srv.url(task.pages[0][0]), task.pages[0][1], prof, x=560, y=50, w=820, h=760)
        handles["chromes"].append((prof, p))
        srv.wait_state(task.pages[0][0], timeout=10.0)
        # 2. Win11 Notepad on release_summary.txt (bottom-left)
        fx.launch_notepad(w3["summary"], x=80, y=220, w=760, h=560)
        # 3. File Explorer with release_brief.txt selected (foreground!)
        fx.launch_explorer_select(w3["brief"], x=40, y=40, w=860, h=580)
        return handles

    # Pure browser / multi-window browser tasks
    offsets = [(40, 30, 1280, 820), (140, 70, 1280, 820)]
    for idx, (page_id, title_token) in enumerate(task.pages):
        prof = sandbox_root / f"prof_{task.id}_{idx}"
        ox, oy, ow, oh = offsets[idx % len(offsets)]
        p, _ = fx.launch_chrome_app(srv.url(page_id), title_token, prof, x=ox, y=oy, w=ow, h=oh)
        handles["chromes"].append((prof, p))
        srv.wait_state(page_id, timeout=10.0)
    return handles


def teardown_task_fixtures(handles: dict[str, Any]) -> None:
    for prof, proc in handles.get("chromes") or []:
        fx.kill_chrome_profile(prof, proc)
    if handles.get("w3") is not None:
        fx.close_notepads_cleanly()
        fx.close_sandbox_explorers(handles.get("sandbox_marker") or "kvdive-win-complex")
    time.sleep(0.35)


def collect_task_state(task: TaskSpec, srv: fx.WinComplexServer, handles: dict[str, Any]) -> tuple[dict[str, Any], dict[str, Any]]:
    primary_id = task.pages[0][0]
    st = srv.get_state(primary_id)
    aux: dict[str, Any] = {}
    for page_id, _ in task.pages[1:]:
        aux[page_id] = srv.get_state(page_id)
    if task.uses_w3_native and handles.get("w3"):
        aux["summary_text"] = fx.read_text_auto(handles["w3"]["summary"])
    return st, aux


def run_fixture_smoke(selected: list[TaskSpec]) -> int:
    print("=== win-complex-v1 live Session 1 fixture smoke ===")
    srv = fx.WinComplexServer()
    sandbox_root = Path(tempfile.mkdtemp(prefix="kvdive-win-complex-smoke-"))
    failed = 0
    try:
        for task in selected:
            handles = launch_task_fixtures(task, srv, sandbox_root)
            try:
                time.sleep(0.8)
                st, aux = collect_task_state(task, srv, handles)
                init_ok, detail = task.verify(st, aux)
                has_state = bool(st)
                ok = has_state and (not init_ok)
                if not ok:
                    failed += 1
                print(f"  [{'PASS' if ok else 'FAIL'}] {task.id:34s} state_rx={has_state} init_pass={init_ok} ({detail})")
            finally:
                teardown_task_fixtures(handles)
        orph = fx.audit_orphans(sandbox_root.name)
        print(f"  Orphan audit: {orph}")
        if int(orph.get("orphans", 0)) != 0:
            failed += 1
    finally:
        srv.stop()
        shutil.rmtree(sandbox_root, ignore_errors=True)
    print(f"Fixture smoke: {len(selected) - failed}/{len(selected)} passed")
    return 0 if failed == 0 else 1


def compare_reports(base_path: Path, cand_path: Path) -> int:
    b = json.loads(base_path.read_text(encoding="utf-8"))
    c = json.loads(cand_path.read_text(encoding="utf-8"))
    b_map = {t["id"]: t for t in b.get("tasks") or []}
    c_map = {t["id"]: t for t in c.get("tasks") or []}
    common = [tid for tid in b_map if tid in c_map]

    b_only = c_only = both_pass = both_fail = 0
    print(f"=== Paired Comparison: {b.get('label')} vs {c.get('label')} (N={len(common)}) ===")
    print(f"{'Task':34s} {'Base':>12s} {'Cand':>12s} {'Wall d%':>9s} {'ms/step B->C':>18s} {'Prefill B->C':>16s} {'Hit% B->C':>13s}")
    for tid in common:
        bt, ct = b_map[tid], c_map[tid]
        bp, cp = bool(bt["passed"]), bool(ct["passed"])
        if bp and cp: both_pass += 1
        elif bp and not cp: b_only += 1
        elif not bp and cp: c_only += 1
        else: both_fail += 1
        bw, cw = float(bt["wall_ms"]), float(ct["wall_ms"])
        dw = ((cw - bw) / bw * 100.0) if bw > 0 else 0.0
        bs = bw / max(1, int(bt.get("steps") or 1))
        cs = cw / max(1, int(ct.get("steps") or 1))
        bk, ck = bt.get("kvmem") or {}, ct.get("kvmem") or {}
        bpf = float(bk.get("prefill_compute_ms_total") or 0.0) / max(1, int(bk.get("llm_calls") or 1))
        cpf = float(ck.get("prefill_compute_ms_total") or 0.0) / max(1, int(ck.get("llm_calls") or 1))
        bh = float(bk.get("mean_expert_hit_rate") or 0.0)
        ch = float(ck.get("mean_expert_hit_rate") or 0.0)
        print(
            f"{tid:34s} {'PASS' if bp else 'FAIL':>4s} {bw/1000:6.1f}s "
            f"{'PASS' if cp else 'FAIL':>4s} {cw/1000:6.1f}s {dw:+8.1f}% "
            f"{bs:7.0f}->{cs:7.0f}ms {bpf:6.0f}->{cpf:6.0f}ms {bh:4.1f}->{ch:4.1f}%"
        )

    bsum, csum = b.get("summary") or {}, c.get("summary") or {}
    p_val = exact_mcnemar_p(b_only, c_only)
    print("-" * 114)
    print(
        f"Accuracy : {bsum.get('passed')}/{bsum.get('total')} (CI {bsum.get('wilson_ci95')}) -> "
        f"{csum.get('passed')}/{csum.get('total')} (CI {csum.get('wilson_ci95')}) | "
        f"McNemar b={b_only} c={c_only} p={p_val}"
    )
    bwall, cwall = float(bsum.get("total_wall_s") or 0), float(csum.get("total_wall_s") or 0)
    bstep, cstep = float(bsum.get("wall_ms_per_step") or 0), float(csum.get("wall_ms_per_step") or 0)
    dw_tot = ((cwall - bwall) / bwall * 100.0) if bwall > 0 else 0.0
    dw_st = ((cstep - bstep) / bstep * 100.0) if bstep > 0 else 0.0
    print(
        f"Latency  : total {bwall:.1f}s -> {cwall:.1f}s ({dw_tot:+.1f}%) | "
        f"ms/step {bstep:.0f} -> {cstep:.0f} ({dw_st:+.1f}%) | "
        f"llm_ms/call {bsum.get('llm_ms_per_call')} -> {csum.get('llm_ms_per_call')} | "
        f"decode {bsum.get('median_decode_tok_s')} -> {csum.get('median_decode_tok_s')} tok/s"
    )
    print(
        f"KVMem    : reuse {bsum.get('overall_kv_reuse_rate')}% -> {csum.get('overall_kv_reuse_rate')}% | "
        f"expert_hit {bsum.get('mean_expert_hit_rate')}% -> {csum.get('mean_expert_hit_rate')}% | "
        f"kvmem_ms/call {bsum.get('kvmem_ms_per_call')} -> {csum.get('kvmem_ms_per_call')} | "
        f"snaps {bsum.get('total_snapshot_fallbacks')} -> {csum.get('total_snapshot_fallbacks')} | "
        f"kverr {bsum.get('total_kvmem_errors')} -> {csum.get('total_kvmem_errors')}"
    )
    print(
        f"Safety   : min_free_ram {bsum.get('min_free_ram_mb')} -> {csum.get('min_free_ram_mb')} MB | "
        f"min_free_vram {bsum.get('min_free_vram_mb')} -> {csum.get('min_free_vram_mb')} MB | "
        f"orphans {bsum.get('orphans')} -> {csum.get('orphans')}"
    )
    return 0


def run_suite(args: argparse.Namespace, selected: list[TaskSpec]) -> int:
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    bin_path = Path(args.bin) if args.bin else default_kvdive_bin()
    if not bin_path.is_file():
        print(f"ERROR: kv-dive binary not found at {bin_path}", file=sys.stderr)
        return 2

    sandbox_root = Path(tempfile.mkdtemp(prefix="kvdive-win-complex-run-"))
    log_path = RESULTS_DIR / f"win-complex-v1-{args.label}.eval.log"
    out_path = RESULTS_DIR / f"win-complex-v1-{args.label}.json"

    env = os.environ.copy()
    env["DIVE_KVMEM_URL"] = args.kvmem_url
    env["DIVE_WORKER"] = "0"
    env["DIVE_SHELL"] = "0"
    env["DIVE_CONFIRM_GATE"] = "0"
    env["DIVE_SOUND"] = "0"
    env["DIVE_HUD"] = "0"
    env.setdefault("RUST_LOG", "info")

    engine_info, _ = fetch_kvmem_snapshot(args.kvmem_url)
    hw_start = read_hw_health()
    print(f"=== win-complex-v1 [{args.label}] bin={bin_path} tasks={len(selected)} ===")
    print(f"    HW start: {hw_start}")
    print(f"    KVMem   : model={engine_info.get('model')} ctx={engine_info.get('context')} "
          f"experts={engine_info.get('expert_slots')}/{ (engine_info.get('vram') or {}).get('expert_slots_full') } "
          f"budget={engine_info.get('kvmem_budget')} host_mib={engine_info.get('kvmem_host_mib')} "
          f"sink={engine_info.get('kvmem_sink_tokens')} mtp={engine_info.get('mtp_drafts')}")

    srv = fx.WinComplexServer()
    client = EvalClient(bin_path, env, log_path)
    task_results: list[dict[str, Any]] = []
    hw_samples: list[dict[str, Any]] = [hw_start] if hw_start else []
    warmup_ms = 0.0
    try:
        t_warm0 = time.perf_counter()
        warm_res = client.send({"cmd": "warm"}, timeout=120.0)
        warmup_ms = round((time.perf_counter() - t_warm0) * 1000.0, 1)
        print(f"    Warmup  : {warmup_ms:.0f} ms (resp={warm_res})")

        for task in selected:
            print(f"\n--- [{task.id}] ({task.axis}, {len(task.turns)} turns max) ---")
            client.send({"cmd": "reset"}, timeout=30.0)
            handles = launch_task_fixtures(task, srv, sandbox_root)
            try:
                time.sleep(0.8)
                _, kv_before = fetch_kvmem_snapshot(args.kvmem_url)
                t0 = time.perf_counter()
                turn_logs: list[dict[str, Any]] = []
                total_steps = 0
                first_ttfa_ms = 0.0

                for ti, prompt in enumerate(task.turns, start=1):
                    tt0 = time.perf_counter()
                    try:
                        res = client.send({"cmd": "run", "spoken": prompt}, timeout=task.per_turn_timeout_s)
                        outcome = res.get("outcome") or {}
                        t_ms = round((time.perf_counter() - tt0) * 1000.0, 1)
                        steps_raw = outcome.get("steps")
                        if isinstance(steps_raw, list):
                            steps_n = len(steps_raw)
                        elif isinstance(steps_raw, (int, float)):
                            steps_n = int(steps_raw)
                        else:
                            steps_n = len(outcome.get("actions") or [])
                        total_steps += steps_n
                        ttfa = float(outcome.get("ttfa_ms") or outcome.get("first_action_ms") or 0.0)
                        if ti == 1:
                            first_ttfa_ms = ttfa
                        turn_logs.append({
                            "turn": ti, "ok": bool(res.get("ok")), "wall_ms": t_ms,
                            "steps": steps_n, "ttfa_ms": ttfa,
                            "step_log": steps_raw[:40] if isinstance(steps_raw, list) else [],
                            "reply": str(outcome.get("reply") or "")[:240],
                            "route": outcome.get("route"),
                        })
                        print(f"    Turn {ti}: {t_ms/1000:.1f}s steps={steps_n} route={outcome.get('route')} reply={str(outcome.get('reply') or '')[:90]!r}")
                    except Exception as e:
                        t_ms = round((time.perf_counter() - tt0) * 1000.0, 1)
                        turn_logs.append({"turn": ti, "ok": False, "wall_ms": t_ms, "error": str(e)})
                        print(f"    Turn {ti}: ERROR {e}")
                        # Restart eval-server after a timeout/desync so subsequent tasks stay clean
                        client.close()
                        try:
                            urllib.request.urlopen(
                                urllib.request.Request(
                                    f"{args.kvmem_url.rstrip('/')}/v1/kv/interrupt",
                                    data=b'{"scope":"all","reason":"bench_timeout_reset"}',
                                    headers={"Content-Type": "application/json"},
                                    method="POST",
                                ),
                                timeout=3.0,
                            )
                        except Exception:
                            pass
                        time.sleep(0.5)
                        client = EvalClient(bin_path, env, log_path)
                        try:
                            client.send({"cmd": "warm"}, timeout=90.0)
                        except Exception:
                            pass
                        break

                    # Sample HW and check early stop
                    hw_s = read_hw_health()
                    if hw_s:
                        hw_samples.append(hw_s)
                    st_mid, aux_mid = collect_task_state(task, srv, handles)
                    if task.early_stop(st_mid, aux_mid):
                        break

                wall_ms = round((time.perf_counter() - t0) * 1000.0, 1)
                _, kv_after = fetch_kvmem_snapshot(args.kvmem_url)
                st_final, aux_final = collect_task_state(task, srv, handles)
                passed, detail = task.verify(st_final, aux_final)
                kv_delta = summarize_kvmem_delta(kv_before, kv_after, wall_ms)
                clean_pass = passed and kv_delta["kvmem_error_calls"] == 0
                hw_end = read_hw_health()
                if hw_end:
                    hw_samples.append(hw_end)

                print(
                    f"    RESULT  : {'PASS' if passed else 'FAIL'} (clean={clean_pass}) "
                    f"wall={wall_ms/1000:.1f}s steps={total_steps} llm_calls={kv_delta['llm_calls']} "
                    f"reuse={kv_delta['kv_reuse_rate']}% hit={kv_delta['mean_expert_hit_rate']}% "
                    f"snaps={kv_delta['snapshot_fallbacks']} kverr={kv_delta['kvmem_error_calls']} | {detail}"
                )
                task_results.append({
                    "id": task.id,
                    "axis": task.axis,
                    "passed": passed,
                    "clean_pass": clean_pass,
                    "detail": detail,
                    "wall_ms": wall_ms,
                    "ttfa_ms": first_ttfa_ms,
                    "steps": total_steps,
                    "turns": turn_logs,
                    "final_state": st_final,
                    "kvmem": kv_delta,
                })
            finally:
                teardown_task_fixtures(handles)
    finally:
        client.close()
        srv.stop()
        orph = fx.audit_orphans(sandbox_root.name)
        shutil.rmtree(sandbox_root, ignore_errors=True)

    # Aggregate summary
    total_n = len(task_results)
    passed_n = sum(1 for t in task_results if t["passed"])
    clean_n = sum(1 for t in task_results if t["clean_pass"])
    total_wall_ms = sum(t["wall_ms"] for t in task_results)
    total_steps = sum(int(t["steps"]) for t in task_results)
    total_calls = sum(int(t["kvmem"]["llm_calls"]) for t in task_results)
    total_llm_ms = sum(float(t["kvmem"]["llm_ms"]) for t in task_results)
    total_non_llm_ms = sum(float(t["kvmem"]["non_llm_ms"]) for t in task_results)
    total_pf_ms = sum(float(t["kvmem"]["prefill_compute_ms_total"]) for t in task_results)
    total_dec_ms = sum(float(t["kvmem"]["decode_ms_total"]) for t in task_results)
    total_kvm_ms = sum(float(t["kvmem"]["kvmem_ms_total"]) for t in task_results)
    total_ptok = sum(int(t["kvmem"]["prompt_tokens_total"]) for t in task_results)
    total_reused = sum(int(t["kvmem"]["reused_tokens_total"]) for t in task_results)
    total_snaps = sum(int(t["kvmem"]["snapshot_fallbacks"]) for t in task_results)
    total_conts = sum(int(t["kvmem"]["own_continuations"]) for t in task_results)
    total_misses = sum(int(t["kvmem"]["cache_miss_calls"]) for t in task_results)
    total_refines = sum(int(t["kvmem"]["refine_calls"]) for t in task_results)
    total_kverr = sum(int(t["kvmem"]["kvmem_error_calls"]) for t in task_results)
    all_calls = [c for t in task_results for c in (t["kvmem"].get("calls") or [])]
    all_hits = [c["hit"] for c in all_calls if c.get("hit") is not None]
    all_tok_s = [c["tok_s"] for c in all_calls if float(c.get("tok_s") or 0) > 0]
    wall_list = sorted(t["wall_ms"] for t in task_results)
    p90_idx = min(len(wall_list) - 1, max(0, math.ceil(0.9 * len(wall_list)) - 1)) if wall_list else 0

    free_rams = [h["free_ram_mb"] for h in hw_samples if "free_ram_mb" in h]
    free_vrams = [h["vram_free_mb"] for h in hw_samples if int(h.get("vram_free_mb", -1)) >= 0]
    strata_wss = [h["strata_ws_mb"] for h in hw_samples if "strata_ws_mb" in h]

    summary = {
        "passed": passed_n,
        "clean_passed": clean_n,
        "total": total_n,
        "pass_rate_pct": round(passed_n / total_n * 100.0, 1) if total_n else 0.0,
        "wilson_ci95": wilson_ci95(passed_n, total_n),
        "warmup_ms": warmup_ms,
        "total_wall_s": round(total_wall_ms / 1000.0, 2),
        "median_wall_s": round(statistics.median(wall_list) / 1000.0, 2) if wall_list else 0.0,
        "p90_wall_s": round(wall_list[p90_idx] / 1000.0, 2) if wall_list else 0.0,
        "total_steps": total_steps,
        "wall_ms_per_step": round(total_wall_ms / max(1, total_steps), 1),
        "llm_ms_per_step": round(total_llm_ms / max(1, total_steps), 1),
        "non_llm_ms_per_step": round(total_non_llm_ms / max(1, total_steps), 1),
        "total_llm_calls": total_calls,
        "llm_ms_per_call": round(total_llm_ms / max(1, total_calls), 1),
        "prefill_ms_per_call": round(total_pf_ms / max(1, total_calls), 1),
        "decode_ms_per_call": round(total_dec_ms / max(1, total_calls), 1),
        "kvmem_ms_per_call": round(total_kvm_ms / max(1, total_calls), 1),
        "median_decode_tok_s": round(statistics.median(all_tok_s), 1) if all_tok_s else 0.0,
        "overall_kv_reuse_rate": round((total_reused / total_ptok) * 100.0, 2) if total_ptok else 0.0,
        "mean_expert_hit_rate": round(sum(all_hits) / len(all_hits), 2) if all_hits else 0.0,
        "total_snapshot_fallbacks": total_snaps,
        "total_own_continuations": total_conts,
        "total_cache_misses": total_misses,
        "total_refine_calls": total_refines,
        "total_kvmem_errors": total_kverr,
        "max_prompt_tokens": max((int(t["kvmem"]["max_prompt_tokens"]) for t in task_results), default=0),
        "min_free_ram_mb": min(free_rams) if free_rams else -1,
        "min_free_vram_mb": min(free_vrams) if free_vrams else -1,
        "max_strata_ws_mb": max(strata_wss) if strata_wss else -1,
        "orphans": int(orph.get("orphans", -1)),
    }

    report = {
        "suite": "win-complex-v1",
        "label": args.label,
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "bin": str(bin_path),
        "kvmem_url": args.kvmem_url,
        "engine_info": engine_info,
        "summary": summary,
        "tasks": task_results,
    }
    out_path.write_text(json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8")
    print("\n=== SUMMARY ===")
    print(json.dumps(summary, indent=2, ensure_ascii=False))
    print(f"Saved report to {out_path}")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="win-complex-v1 Windows 11 Computer Use benchmark")
    ap.add_argument("--verifier-self-test", action="store_true")
    ap.add_argument("--fixture-smoke", action="store_true")
    ap.add_argument("--compare", nargs=2, metavar=("BASE_JSON", "CAND_JSON"))
    ap.add_argument("--tasks", default="", help="Comma-separated task ID prefixes, e.g. W1,W3")
    ap.add_argument("--bin", default="")
    ap.add_argument("--kvmem-url", default="http://127.0.0.1:18200")
    ap.add_argument("--label", default="baseline-v0")
    args = ap.parse_args()

    if args.verifier_self_test:
        return run_verifier_self_test()
    if args.compare:
        return compare_reports(Path(args.compare[0]), Path(args.compare[1]))

    selected = list(TASKS)
    if args.tasks.strip():
        prefixes = [p.strip().lower() for p in args.tasks.split(",") if p.strip()]
        selected = [t for t in TASKS if any(t.id.lower().startswith(p) for p in prefixes)]
        if not selected:
            print(f"ERROR: no tasks matched --tasks {args.tasks!r}", file=sys.stderr)
            return 2

    if args.fixture_smoke:
        return run_fixture_smoke(selected)
    return run_suite(args, selected)


if __name__ == "__main__":
    raise SystemExit(main())
