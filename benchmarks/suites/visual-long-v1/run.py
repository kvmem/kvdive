#!/usr/bin/env python3
"""Long-Horizon Pure-Visual Benchmark (`visual-long-v1`) for KV-Dive.

Runs 5 deterministic multi-turn pure-<canvas> long-horizon visual tasks on real Linux X11
Firefox against KV-Dive (`kv-dive --eval-server`) + local KVMem (`127.0.0.1:18200`),
covering:
  1. Architecture diagram creation / editing / alignment / export (`L1_arch_canvas_studio`)
  2. Real two-window cross-application visual reading + scrolling -> config (`L2_cross_window_visual_ops`)
  3. 2048 endurance pushing past 28-frame / 32K context compaction (`L3_2048_128_endurance`)
  4. 3-wave, 3-lane real-time Tower Defense with moving-sun servoing (`L4_sungarden_3wave_td`)
  5. 3-stage Sokoban spatial puzzle with Undo/Reset recovery (`L5_sokoban_3stage_puzzle`)
"""
from __future__ import annotations

import argparse
from collections import deque
from dataclasses import dataclass, field
import json
import math
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable
import urllib.request

SUITE_DIR = Path(__file__).resolve().parent
REPO = SUITE_DIR.parents[2]
RESULTS_DIR = REPO / "benchmarks" / "results"
sys.path.insert(0, str(SUITE_DIR))

from fixtures import (  # noqa: E402
    SOKOBAN_STAGES,
    VisualLongServer,
    close_windows_matching,
    kill_proc,
    launch_firefox,
)


def default_kvdive_bin() -> Path:
    env_bin = os.environ.get("KVDIVE_BIN")
    if env_bin and Path(env_bin).is_file():
        return Path(env_bin)
    rt = Path.home() / "kvdive-runtime" / "kv-dive"
    if rt.is_file():
        return rt
    rel = REPO / "target" / "release" / "kv-dive"
    if rel.is_file():
        return rel
    return Path("kv-dive")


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
    category: str
    pages: list[tuple[str, str]]  # [(page_id, title_token), ...]; last one stays foreground
    turns: list[str]
    per_turn_timeout_s: float
    verify: Callable[[dict[str, Any], dict[str, dict[str, Any]]], tuple[bool, str]]
    early_stop: Callable[[dict[str, Any], dict[str, dict[str, Any]]], bool] = field(
        default=lambda _st, _aux: False
    )


def verify_l1(st: dict[str, Any], _aux: dict[str, dict[str, Any]]) -> tuple[bool, str]:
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


def verify_l2(st: dict[str, Any], aux: dict[str, dict[str, Any]]) -> tuple[bool, str]:
    board = aux.get("L2_board") or {}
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


def verify_l3(st: dict[str, Any], _aux: dict[str, dict[str, Any]]) -> tuple[bool, str]:
    score = int(st.get("score") or 0)
    max_tile = int(st.get("maxTile") or 0)
    moves = int(st.get("moves") or 0)
    blocked = int(st.get("blockedMoves") or 0)
    over = bool(st.get("gameOver"))
    ok = (max_tile >= 128 or score >= 1000) and moves >= 20
    return ok, f"maxTile={max_tile} score={score} moves={moves} blocked={blocked} gameOver={over}"


def verify_l4(st: dict[str, Any], _aux: dict[str, dict[str, Any]]) -> tuple[bool, str]:
    won = bool(st.get("won"))
    breached = bool(st.get("breached"))
    killed = int(st.get("zombiesDefeated") or 0)
    total_z = int(st.get("totalZombies") or 5)
    suns = int(st.get("sunsCollected") or 0)
    plants = int(st.get("plantsPlaced") or 0)
    lanes = int(st.get("lanesDefended") or 0)
    ok = won and (not breached) and killed >= total_z and plants >= 3 and lanes >= 3
    return ok, f"won={won} killed={killed}/{total_z} breached={breached} suns={suns} plants={plants} lanes={lanes}/3"


def verify_l5(st: dict[str, Any], _aux: dict[str, dict[str, Any]]) -> tuple[bool, str]:
    cleared = int(st.get("stagesCleared") or 0)
    all_ok = bool(st.get("allCleared"))
    moves = int(st.get("totalMoves") or 0)
    resets = int(st.get("resets") or 0)
    undos = int(st.get("undos") or 0)
    ok = cleared >= 2
    return ok, f"stagesCleared={cleared}/3 allCleared={all_ok} moves={moves} undos={undos} resets={resets}"


TASKS: list[TaskSpec] = [
    TaskSpec(
        id="L1_arch_canvas_studio",
        category="canvas-creation",
        pages=[("L1_arch_canvas_studio", "VisualLong L1 ArchStudio")],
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
        per_turn_timeout_s=110.0,
        verify=verify_l1,
        early_stop=lambda st, aux: verify_l1(st, aux)[0],
    ),
    TaskSpec(
        id="L2_cross_window_visual_ops",
        category="cross-window",
        pages=[
            ("L2_cross_window_visual_ops", "VisualLong L2 Ops Console"),
            ("L2_board", "VisualLong L2 Metrics Board"),
        ],
        turns=[
            (
                "Read the entire 'VisualLong L2 Metrics Board' window thoroughly. "
                "First read Section 1 at the top (Peak Region, Target QPS, Auto Scale), then scroll down to read Section 2 "
                "(Retry Limit, Alert Mode, Canary Rollout, Debug Dump). Report all 7 exact values clearly."
            ),
            (
                "Now switch to the other open Firefox window titled 'VisualLong L2 Ops Console'. "
                "Configure all 7 parameters to match the exact values you just read from the Metrics Board "
                "(select the Peak Region button, set both sliders Target QPS and Retry Limit, choose Alert Mode, set all three checkboxes properly), "
                "then click 'Apply Config' and verify 'Configuration Applied & Saved' appears."
            ),
        ],
        per_turn_timeout_s=120.0,
        verify=verify_l2,
        early_stop=lambda st, aux: verify_l2(st, aux)[0],
    ),
    TaskSpec(
        id="L3_2048_128_endurance",
        category="endurance-game",
        pages=[("L3_2048_128_endurance", "VisualLong L3 2048-128")],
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
        per_turn_timeout_s=110.0,
        verify=verify_l3,
        early_stop=lambda st, _aux: bool(st.get("gameOver")) or int(st.get("maxTile") or 0) >= 128 or int(st.get("score") or 0) >= 1000,
    ),
    TaskSpec(
        id="L4_sungarden_3wave_td",
        category="realtime-td",
        pages=[("L4_sungarden_3wave_td", "VisualLong L4 SunGarden 3-Wave")],
        turns=[
            (
                "Play SunGarden 3-Wave Tower Defense in the focused window. There are 3 rows (Row 1, Row 2, Row 3) and 5 zombies total. "
                "Collect falling golden '+50' suns by clicking them, select Peashooter (50 Sun) or Repeater (100 Sun) in the top bar, "
                "and plant defenders on the left columns of ALL 3 rows (prioritize whichever row has an approaching red zombie first!)."
            ),
            (
                "Continue defending SunGarden 3-Wave! Collect any falling suns, ensure all 3 rows have defenders (upgrade with a second plant or Repeater on busy rows), "
                "and once all 3 rows are well-defended you may click 'Fast Forward 2x' in the top-right to clear remaining zombies quickly until VICTORY appears."
            ),
        ],
        per_turn_timeout_s=110.0,
        verify=verify_l4,
        early_stop=lambda st, _aux: bool(st.get("won")) or bool(st.get("breached")),
    ),
    TaskSpec(
        id="L5_sokoban_3stage_puzzle",
        category="spatial-puzzle",
        pages=[("L5_sokoban_3stage_puzzle", "VisualLong L5 Sokoban")],
        turns=[
            (
                "Solve the Sokoban puzzle in the focused window using keyboard arrow keys (Up, Down, Left, Right). "
                "The blue 'P' circle is you; push every brown 'BOX' onto a green star goal so it turns golden 'OK'. "
                "Stage 1 advances automatically to Stage 2 and Stage 3 when cleared. If you push a box into a stuck corner, click 'Undo (Z)' or 'Reset (R)'. "
                "Solve Stage 1 and continue into Stage 2."
            ),
            (
                "Continue solving the current Sokoban stage! Carefully plan your path around boxes so you push from the right side onto the green star goals "
                "(use Undo or Reset if a box gets trapped against a wall), and clear as many stages as possible up to Stage 3."
            ),
        ],
        per_turn_timeout_s=110.0,
        verify=verify_l5,
        early_stop=lambda st, _aux: bool(st.get("allCleared")),
    ),
]


def solve_sokoban_bfs(grid: list[str]) -> int | None:
    """Exact BFS shortest-path solver to prove each Sokoban stage is solvable."""
    walls = set()
    goals = set()
    crates = []
    player = (0, 0)
    for r, row in enumerate(grid):
        for c, ch in enumerate(row):
            if ch == "#":
                walls.add((r, c))
            if ch in (".", "*"):
                goals.add((r, c))
            if ch in ("$", "*"):
                crates.append((r, c))
            if ch == "@":
                player = (r, c)
    start = (player, tuple(sorted(crates)))
    q: deque[tuple[tuple[tuple[int, int], tuple[tuple[int, int], ...]], int]] = deque([(start, 0)])
    seen = {start}
    while q:
        (pr, pc), crs = q[0][0]
        dist = q[0][1]
        q.popleft()
        if all(cr in goals for cr in crs):
            return dist
        cset = set(crs)
        for dr, dc in ((-1, 0), (1, 0), (0, -1), (0, 1)):
            nr, nc = pr + dr, pc + dc
            if (nr, nc) in walls:
                continue
            if (nr, nc) in cset:
                br, bc = nr + dr, nc + dc
                if (br, bc) in walls or (br, bc) in cset:
                    continue
                ncrs = tuple(sorted((br, bc) if x == (nr, nc) else x for x in crs))
            else:
                ncrs = crs
            nxt = ((nr, nc), ncrs)
            if nxt not in seen:
                seen.add(nxt)
                q.append((nxt, dist + 1))
    return None


def run_verifier_self_test() -> int:
    print("=== visual-long-v1 verifier & Sokoban solvability self-test ===")
    cases: list[tuple[str, bool, tuple[bool, str]]] = [
        ("L1_init_fail", False, verify_l1({
            "nodes": [{"label": "Client", "color": "blue"}, {"label": "Gateway", "color": "red"}, {"label": "DB", "color": "purple"}],
            "edges": [{"from": "Client", "to": "Gateway"}], "aligned": False, "exported": False,
        }, {})),
        ("L1_oracle_pass", True, verify_l1({
            "nodes": [
                {"label": "Client", "color": "blue"}, {"label": "Gateway", "color": "green"},
                {"label": "Cache", "color": "amber"}, {"label": "DB", "color": "purple"},
            ],
            "edges": [
                {"from": "Client", "to": "Gateway"}, {"from": "Gateway", "to": "Cache"}, {"from": "Cache", "to": "DB"},
            ],
            "aligned": True, "exported": True,
        }, {})),
        ("L2_init_fail", False, verify_l2(
            {"region": "US-East", "qps": 20, "retry": 80, "alertMode": "Relaxed", "autoScale": False, "canary": False, "debugDump": True, "applied": False},
            {"L2_board": {"maxScrollY": 0}},
        )),
        ("L2_no_scroll_fail", False, verify_l2(
            {"region": "Tokyo", "qps": 75, "retry": 30, "alertMode": "Strict", "autoScale": True, "canary": True, "debugDump": False, "applied": True},
            {"L2_board": {"maxScrollY": 0}},
        )),
        ("L2_oracle_pass", True, verify_l2(
            {"region": "Tokyo", "qps": 74, "retry": 31, "alertMode": "Strict", "autoScale": True, "canary": True, "debugDump": False, "applied": True},
            {"L2_board": {"maxScrollY": 520}},
        )),
        ("L3_init_fail", False, verify_l3({"score": 0, "maxTile": 4, "moves": 0}, {})),
        ("L3_64_fail", False, verify_l3({"score": 520, "maxTile": 64, "moves": 35}, {})),
        ("L3_oracle_pass", True, verify_l3({"score": 1180, "maxTile": 128, "moves": 58}, {})),
        ("L4_init_fail", False, verify_l4({"won": False, "breached": False, "zombiesDefeated": 0, "totalZombies": 5, "plantsPlaced": 0, "lanesDefended": 0}, {})),
        ("L4_oracle_pass", True, verify_l4({"won": True, "breached": False, "zombiesDefeated": 5, "totalZombies": 5, "sunsCollected": 4, "plantsPlaced": 4, "lanesDefended": 3}, {})),
        ("L5_init_fail", False, verify_l5({"stagesCleared": 0, "allCleared": False, "totalMoves": 0}, {})),
        ("L5_stage1_only_fail", False, verify_l5({"stagesCleared": 1, "allCleared": False, "totalMoves": 4}, {})),
        ("L5_oracle_pass", True, verify_l5({"stagesCleared": 2, "allCleared": False, "totalMoves": 16}, {})),
    ]
    failed = 0
    for name, expected, (actual, detail) in cases:
        ok = actual == expected
        if not ok:
            failed += 1
        print(f"  [{'PASS' if ok else 'FAIL'}] {name:24s} expected={expected} got={actual} ({detail})")

    for idx, grid in enumerate(SOKOBAN_STAGES, start=1):
        dist = solve_sokoban_bfs(grid)
        ok = dist is not None and dist >= 3
        if not ok:
            failed += 1
        print(f"  [{'PASS' if ok else 'FAIL'}] L5_stage_{idx}_bfs_solvable shortest_moves={dist}")

    print(f"Verifier self-test: {len(cases) + len(SOKOBAN_STAGES) - failed}/{len(cases) + len(SOKOBAN_STAGES)} passed")
    return 0 if failed == 0 else 1


def fetch_kvmem_requests(kvmem_url: str) -> list[dict[str, Any]]:
    url = kvmem_url.rstrip("/") + "/metrics?requests=all"
    try:
        with urllib.request.urlopen(url, timeout=5.0) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        return list(reversed(data.get("requests") or []))
    except Exception:
        return []


def summarize_kvmem_delta(before: list[dict[str, Any]], after: list[dict[str, Any]], wall_ms: float) -> dict[str, Any]:
    seen_ids = {r.get("id") for r in before if r.get("id")}
    delta = [r for r in after if r.get("id") not in seen_ids]
    if not delta:
        return {
            "llm_calls": 0, "refine_calls": 0, "cache_miss_calls": 0,
            "big_reprefill_calls": 0, "kvmem_error_calls": 0, "max_prompt_tokens": 0,
            "prompt_tokens_total": 0, "reused_tokens_total": 0, "prompt_read_total": 0,
            "output_tokens_total": 0, "kv_reuse_rate": 0.0,
            "llm_ms": 0.0, "non_llm_ms": round(wall_ms, 1), "mean_expert_hit_rate": 0.0,
            "calls": [],
        }
    ptok = sum(int(r.get("prompt_tokens") or 0) for r in delta)
    reused = sum(int(r.get("reused") or 0) for r in delta)
    pread = sum(int(r.get("prompt_read") or 0) for r in delta)
    out_tok = sum(int(r.get("output_tokens") or 0) for r in delta)
    llm_ms = sum(float(r.get("prompt_ms") or 0.0) + float(r.get("decode_ms") or 0.0) for r in delta)
    misses = sum(1 for r in delta if int(r.get("reused") or 0) == 0)
    refines = sum(1 for r in delta if int(r.get("kvmem_monitor_limit") or 0) == 120)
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
    compact_calls = [
        {
            "ptok": int(r.get("prompt_tokens") or 0),
            "reused": int(r.get("reused") or 0),
            "read": int(r.get("prompt_read") or 0),
            "out": int(r.get("output_tokens") or 0),
            "pm_ms": round(float(r.get("prompt_ms") or 0.0), 1),
            "dec_ms": round(float(r.get("decode_ms") or 0.0), 1),
            "kvm_ms": round(float(r.get("kvmem_ms") or 0.0), 1),
            "hit": round(float(r.get("hit_rate") or 0.0) * 100.0, 1),
            "src": r.get("cache_source"),
            "lim": r.get("kvmem_monitor_limit"),
            "fin": r.get("finish"),
        }
        for r in delta
    ]
    return {
        "llm_calls": len(delta),
        "refine_calls": refines,
        "cache_miss_calls": misses,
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
        "mean_expert_hit_rate": round((sum(hits) / len(hits)) * 100.0, 2) if hits else 0.0,
        "calls": compact_calls,
    }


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
            env=env,
            bufsize=1,
        )

    def log_offset(self) -> int:
        try:
            self.log_file.flush()
            return self.log_path.stat().st_size
        except Exception:
            return 0

    def read_log_slice(self, start_offset: int) -> str:
        try:
            self.log_file.flush()
            return self.log_path.read_bytes()[start_offset:].decode("utf-8", errors="replace")
        except Exception:
            return ""

    def send(self, payload: dict[str, Any], timeout: float = 120.0) -> dict[str, Any]:
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps(payload, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()
        out_box: list[str] = []

        def reader():
            line = self.proc.stdout.readline()
            if line:
                out_box.append(line)

        t = threading.Thread(target=reader, daemon=True)
        t.start()
        t.join(timeout)
        if not out_box:
            raise TimeoutError(f"eval-server timed out after {timeout:.1f}s on {payload.get('cmd')}")
        return json.loads(out_box[0])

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


def build_pure_gui_env(kvmem_url: str) -> dict[str, str]:
    env = os.environ.copy()
    env.setdefault("DISPLAY", ":1")
    env.setdefault("XAUTHORITY", "/run/user/1000/gdm/Xauthority")
    env.setdefault("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus")
    env["DIVE_KVMEM_URL"] = kvmem_url
    env["DIVE_SHELL"] = "0"
    env["DIVE_FILES"] = "0"
    env["DIVE_CONFIRM_GATE"] = "0"
    env["RUST_LOG"] = "kv_core=info,kv_client=warn"
    return env


def run_fixture_smoke(tasks: list[TaskSpec], env: dict[str, str], save_shots: str = "") -> int:
    tmpdir = Path(tempfile.mkdtemp(prefix="vlong-smoke-"))
    srv = VisualLongServer(tmpdir / "web")
    shot_dir = Path(save_shots) if save_shots else None
    if shot_dir:
        shot_dir.mkdir(parents=True, exist_ok=True)
    all_ok = True
    try:
        for t in tasks:
            for pid, _ in t.pages:
                srv.reset_state(pid)
            procs: list[tuple[subprocess.Popen, Path, str]] = []
            try:
                for idx, (pid, tok) in enumerate(t.pages):
                    ff, prof = launch_firefox(srv.url(pid), tok, f"smoke-{t.id}-{idx}", env)
                    procs.append((ff, prof, tok))
                time.sleep(0.9)
                main_st = srv.get_state(t.id)
                aux_st = {pid: srv.get_state(pid) for pid, _ in t.pages if pid != t.id}
                passed, detail = t.verify(main_st, aux_st)
                has_all = bool(main_st) and all(bool(v) for v in aux_st.values())
                ok = has_all and (not passed)
                all_ok = all_ok and ok
                if shot_dir:
                    subprocess.run(
                        ["import", "-window", "root", str(shot_dir / f"{t.id}_init.png")],
                        env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                    )
                print(
                    f"  [{'OK' if ok else 'FAIL'}] {t.id:28s} pages={len(t.pages)} states_ok={has_all} init_pass={passed} ({detail})",
                    flush=True,
                )
            finally:
                close_windows_matching([tok for _, _, tok in procs], env)
                for ff, prof, _ in procs:
                    kill_proc(ff)
                    shutil.rmtree(prof, ignore_errors=True)
    finally:
        srv.close()
        shutil.rmtree(tmpdir, ignore_errors=True)
    return 0 if all_ok else 1


def run_suite(args: argparse.Namespace, tasks: list[TaskSpec]) -> int:
    bin_path = Path(args.bin) if args.bin else default_kvdive_bin()
    if not bin_path.is_file():
        print(f"ERROR: kv-dive binary not found at {bin_path}", file=sys.stderr)
        return 2

    env = build_pure_gui_env(args.kvmem_url)
    tmpdir = Path(tempfile.mkdtemp(prefix="vlong-run-"))
    srv = VisualLongServer(tmpdir / "web")
    shot_dir = Path(f"/tmp/visual-long-v1-shots-{args.label}")
    shutil.rmtree(shot_dir, ignore_errors=True)
    shot_dir.mkdir(parents=True, exist_ok=True)
    log_path = shot_dir / "kvdive.log"

    print(f"=== visual-long-v1 ({args.label}) | bin={bin_path} | tasks={len(tasks)} ===", flush=True)
    client = EvalClient(bin_path, env, log_path)
    results: list[dict[str, Any]] = []
    try:
        warm = client.send({"cmd": "warm"}, timeout=90.0)
        print(f"[WARM] warmup_ms={warm.get('warmup_ms')} duplex={warm.get('duplex')}", flush=True)

        for t in tasks:
            for pid, _ in t.pages:
                srv.reset_state(pid)
            procs: list[tuple[subprocess.Popen, Path, str]] = []
            try:
                for idx, (pid, tok) in enumerate(t.pages):
                    ff, prof = launch_firefox(srv.url(pid), tok, f"run-{t.id}-{idx}", env)
                    procs.append((ff, prof, tok))
                time.sleep(0.9)

                # Sanity gate: initial state must FAIL
                init_st = srv.get_state(t.id)
                init_aux = {pid: srv.get_state(pid) for pid, _ in t.pages if pid != t.id}
                init_pass, _ = t.verify(init_st, init_aux)
                if init_pass:
                    raise RuntimeError(f"Sanity violation: {t.id} passed BEFORE agent ran")

                client.send({"cmd": "reset"}, timeout=15.0)
                before_reqs = fetch_kvmem_requests(args.kvmem_url)
                log_start = client.log_offset()
                t0 = time.perf_counter()

                turn_logs: list[dict[str, Any]] = []
                all_steps: list[str] = []
                timed_out = False
                for ti, prompt in enumerate(t.turns, start=1):
                    cur_st = srv.get_state(t.id)
                    cur_aux = {pid: srv.get_state(pid) for pid, _ in t.pages if pid != t.id}
                    if ti > 1 and t.early_stop(cur_st, cur_aux):
                        break
                    tt0 = time.perf_counter()
                    try:
                        resp = client.send({"cmd": "run", "spoken": prompt}, timeout=t.per_turn_timeout_s)
                    except TimeoutError as e:
                        timed_out = True
                        resp = {"ok": False, "outcome": {"route": "timeout", "steps": [], "reply": str(e)}}
                        client.close()
                        client = EvalClient(bin_path, env, log_path)
                        client.send({"cmd": "warm"}, timeout=90.0)
                    tt_ms = (time.perf_counter() - tt0) * 1000.0
                    oc = resp.get("outcome") or {}
                    t_steps = oc.get("steps") or []
                    all_steps.extend(t_steps)
                    time.sleep(0.55)
                    mid_st = srv.get_state(t.id)
                    mid_aux = {pid: srv.get_state(pid) for pid, _ in t.pages if pid != t.id}
                    _, mid_det = t.verify(mid_st, mid_aux)
                    turn_logs.append({
                        "turn": ti,
                        "wall_ms": round(tt_ms, 1),
                        "route": oc.get("route", ""),
                        "n_steps": len(t_steps),
                        "steps": t_steps,
                        "reply": (oc.get("reply") or "")[:400],
                        "state_summary": mid_det,
                    })
                    if timed_out or t.early_stop(mid_st, mid_aux):
                        break

                wall_ms = (time.perf_counter() - t0) * 1000.0
                time.sleep(0.6)
                after_reqs = fetch_kvmem_requests(args.kvmem_url)
                task_log = client.read_log_slice(log_start)
                reanchor_ms_list = [int(m) for m in re.findall(r"click_point re-anchored .*?\((\d+)ms\)", task_log)]
                reanchor_hits = len(reanchor_ms_list)

                final_st = srv.get_state(t.id)
                final_aux = {pid: srv.get_state(pid) for pid, _ in t.pages if pid != t.id}
                passed, detail = t.verify(final_st, final_aux)
                kv = summarize_kvmem_delta(before_reqs, after_reqs, wall_ms)
                clean_pass = passed and (kv["kvmem_error_calls"] == 0)

                shot_path = shot_dir / f"{t.id}.png"
                subprocess.run(
                    ["import", "-window", "root", str(shot_path)],
                    env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                )

                rec = {
                    "id": t.id,
                    "category": t.category,
                    "pass": passed,
                    "clean_pass": clean_pass,
                    "timed_out": timed_out,
                    "turns_run": len(turn_logs),
                    "turns_max": len(t.turns),
                    "wall_ms": round(wall_ms, 1),
                    "n_steps": len(all_steps),
                    "ms_per_step": round(wall_ms / max(1, len(all_steps)), 1),
                    "reanchor_hits": reanchor_hits,
                    "reanchor_ms_median": round(statistics.median(reanchor_ms_list), 1) if reanchor_ms_list else None,
                    "detail": detail,
                    "state": final_st,
                    "aux_states": final_aux,
                    "turns": turn_logs,
                    "kvmem": kv,
                    "screenshot": str(shot_path),
                }
                results.append(rec)
                tag = "PASS " if clean_pass else ("PASS*" if passed else "FAIL ")
                print(
                    f"  [{tag}] {t.id:28s} turns={len(turn_logs)}/{len(t.turns)} wall={wall_ms/1000:5.2f}s "
                    f"steps={len(all_steps):2d} llm={kv['llm_calls']:2d} ref={kv['refine_calls']} "
                    f"kverr={kv['kvmem_error_calls']} repref={kv['big_reprefill_calls']} "
                    f"reanch={reanchor_hits:2d} reuse={kv['kv_reuse_rate']:5.1f}% "
                    f"maxtok={kv['max_prompt_tokens']:5d} | {detail}",
                    flush=True,
                )
            finally:
                close_windows_matching([tok for _, _, tok in procs], env)
                for ff, prof, _ in procs:
                    kill_proc(ff)
                    shutil.rmtree(prof, ignore_errors=True)
                time.sleep(0.5)
    finally:
        client.close()
        srv.close()
        shutil.rmtree(tmpdir, ignore_errors=True)

    passed_n = sum(1 for r in results if r["pass"])
    clean_n = sum(1 for r in results if r["clean_pass"])
    total_n = len(results)
    total_wall = sum(r["wall_ms"] for r in results)
    total_steps = sum(r["n_steps"] for r in results)
    total_llm_calls = sum(r["kvmem"]["llm_calls"] for r in results)
    total_refine = sum(r["kvmem"]["refine_calls"] for r in results)
    total_miss = sum(r["kvmem"]["cache_miss_calls"] for r in results)
    total_big_repref = sum(r["kvmem"]["big_reprefill_calls"] for r in results)
    total_kv_err = sum(r["kvmem"]["kvmem_error_calls"] for r in results)
    total_reanch = sum(r["reanchor_hits"] for r in results)
    total_ptok = sum(r["kvmem"]["prompt_tokens_total"] for r in results)
    total_reused = sum(r["kvmem"]["reused_tokens_total"] for r in results)
    total_llm_ms = sum(r["kvmem"]["llm_ms"] for r in results)
    total_non_llm_ms = sum(r["kvmem"]["non_llm_ms"] for r in results)
    overall_reuse = round((total_reused / total_ptok) * 100.0, 2) if total_ptok > 0 else 0.0
    exp_rates = [r["kvmem"]["mean_expert_hit_rate"] for r in results if r["kvmem"]["llm_calls"] > 0]
    mean_exp = round(sum(exp_rates) / len(exp_rates), 2) if exp_rates else 0.0
    max_ptok_overall = max((r["kvmem"]["max_prompt_tokens"] for r in results), default=0)

    summary = {
        "suite": "visual-long-v1",
        "label": args.label,
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S"),
        "binary": str(bin_path),
        "kvmem_url": args.kvmem_url,
        "passed": passed_n,
        "clean_passed": clean_n,
        "total": total_n,
        "pass_rate_pct": round(100.0 * passed_n / max(1, total_n), 1),
        "clean_pass_rate_pct": round(100.0 * clean_n / max(1, total_n), 1),
        "wilson_ci95_pct": wilson_ci95(passed_n, total_n),
        "clean_wilson_ci95_pct": wilson_ci95(clean_n, total_n),
        "total_wall_ms": round(total_wall, 1),
        "mean_wall_ms": round(total_wall / max(1, total_n), 1),
        "median_wall_ms": round(statistics.median([r["wall_ms"] for r in results]), 1) if results else 0.0,
        "total_steps": total_steps,
        "ms_per_step": round(total_wall / max(1, total_steps), 1),
        "total_llm_calls": total_llm_calls,
        "total_refine_calls": total_refine,
        "total_cache_miss_calls": total_miss,
        "total_big_reprefill_calls": total_big_repref,
        "total_kvmem_errors": total_kv_err,
        "total_reanchor_hits": total_reanch,
        "max_prompt_tokens": max_ptok_overall,
        "total_prompt_tokens": total_ptok,
        "total_reused_tokens": total_reused,
        "overall_kv_reuse_pct": overall_reuse,
        "total_llm_ms": round(total_llm_ms, 1),
        "total_non_llm_ms": round(total_non_llm_ms, 1),
        "mean_expert_hit_rate_pct": mean_exp,
        "kvdive_log": str(log_path),
        "tasks": results,
    }

    out_path = Path(args.out) if args.out else (RESULTS_DIR / f"visual-long-v1-{args.label}.json")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8")

    print(
        f"\n=== SUMMARY ({args.label}): oracle={passed_n}/{total_n} ({summary['pass_rate_pct']}%) "
        f"clean={clean_n}/{total_n} ({summary['clean_pass_rate_pct']}%) | "
        f"wall={total_wall/1000:.2f}s (llm={total_llm_ms/1000:.2f}s, non_llm={total_non_llm_ms/1000:.2f}s) | "
        f"steps={total_steps} ({summary['ms_per_step']:.0f}ms/step) | "
        f"llm={total_llm_calls} ref={total_refine} kverr={total_kv_err} repref={total_big_repref} "
        f"reanch={total_reanch} maxtok={max_ptok_overall} kv_reuse={overall_reuse:.1f}% ===",
        flush=True,
    )
    print(f"Saved: {out_path}", flush=True)
    return 0


def compare_runs(base_path: str, upg_path: str) -> int:
    a = json.loads(Path(base_path).read_text(encoding="utf-8"))
    b = json.loads(Path(upg_path).read_text(encoding="utf-8"))
    am = {t["id"]: t for t in a["tasks"]}
    bm = {t["id"]: t for t in b["tasks"]}
    common = [tid for tid in am if tid in bm]
    b_only = sum(1 for tid in common if (not am[tid]["clean_pass"]) and bm[tid]["clean_pass"])
    a_only = sum(1 for tid in common if am[tid]["clean_pass"] and (not bm[tid]["clean_pass"]))
    print(f"=== Compare visual-long-v1: {a['label']} vs {b['label']} (n={len(common)}) ===")
    print(f"  clean_pass : {a['clean_passed']}/{a['total']} -> {b['clean_passed']}/{b['total']} (McNemar p={exact_mcnemar_p(a_only, b_only)})")
    print(f"  total_wall : {a['total_wall_ms']/1000:.2f}s -> {b['total_wall_ms']/1000:.2f}s")
    print(f"  ms/step    : {a['ms_per_step']:.1f} -> {b['ms_per_step']:.1f}")
    print(f"  kv_reuse   : {a['overall_kv_reuse_pct']:.1f}% -> {b['overall_kv_reuse_pct']:.1f}%")
    print(f"  kverr/repr : {a['total_kvmem_errors']}/{a['total_big_reprefill_calls']} -> {b['total_kvmem_errors']}/{b['total_big_reprefill_calls']}")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="visual-long-v1 long-horizon pure-visual benchmark")
    ap.add_argument("--verifier-self-test", action="store_true", help="Run unit tests & Sokoban BFS solvability proofs")
    ap.add_argument("--fixture-smoke", action="store_true", help="Verify all fixtures launch cleanly and fail unmodified")
    ap.add_argument("--save-smoke-shots", default="", help="Optional dir for initial smoke screenshots")
    ap.add_argument("--label", default="baseline", help="Run label")
    ap.add_argument("--tasks", default="", help="Comma-separated task IDs or prefixes (e.g. L1,L2)")
    ap.add_argument("--bin", default="", help="Path to kv-dive binary")
    ap.add_argument("--kvmem-url", default="http://127.0.0.1:18200", help="KVMem HTTP endpoint")
    ap.add_argument("--out", default="", help="Explicit output JSON path")
    ap.add_argument("--compare", nargs=2, metavar=("BASE", "UPG"), help="Compare two result JSONs")
    args = ap.parse_args()

    if args.compare:
        return compare_runs(args.compare[0], args.compare[1])
    if args.verifier_self_test:
        return run_verifier_self_test()

    selected = TASKS
    if args.tasks:
        prefs = [p.strip().lower() for p in args.tasks.split(",") if p.strip()]
        selected = [t for t in TASKS if any(t.id.lower().startswith(p) for p in prefs)]
        if not selected:
            print(f"No tasks matched {args.tasks!r}", file=sys.stderr)
            return 2

    if args.fixture_smoke:
        return run_fixture_smoke(selected, build_pure_gui_env(args.kvmem_url), args.save_smoke_shots)
    return run_suite(args, selected)


if __name__ == "__main__":
    raise SystemExit(main())
