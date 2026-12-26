#!/usr/bin/env python3
"""Deterministic High-Frequency Visual Games Benchmark (`visual-games-v1`) for KV-Dive.

Runs 5 deterministic pure-<canvas> visual games on real Linux X11 Firefox against
KV-Dive (`kv-dive --eval-server`) + local KVMem (`127.0.0.1:18200`), measuring:
- Programmatic game oracle pass/fail (zero LLM judge, zero OCR)
- Engine-clean pass (`pass && kvmem_error_calls == 0`)
- Exact KVMem `/metrics` deltas (LLM calls, refine calls, cache misses, big re-prefills,
  KVMem engine errors, max prompt tokens, KV reuse %, expert hit %, llm_ms vs non_llm_ms)
- Harness visual servoing (`reanchor_hits` parsed from per-task `kv-dive` stderr delta)
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
import math
import os
from pathlib import Path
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
    VisualGamesServer,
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


@dataclass
class TaskSpec:
    id: str
    title_token: str
    prompt: str
    timeout_s: float
    verify: Callable[[dict[str, Any]], tuple[bool, str]]


def verify_g1(st: dict[str, Any]) -> tuple[bool, str]:
    exploded = bool(st.get("exploded"))
    fc = int(st.get("flagsCorrect") or 0)
    fw = int(st.get("flagsWrong") or 0)
    ds = int(st.get("deducedSafeRevealed") or 0)
    rev = int(st.get("revealedCount") or 0)
    noop_r = int(st.get("noopRightClicks") or 0)
    ok = (not exploded) and (fc >= 2) and (fw == 0) and (ds >= 1)
    return ok, (
        f"exploded={exploded} flags_ok={fc} flags_wrong={fw} "
        f"deduced_safe={ds} revealed={rev} noop_right={noop_r}"
    )


def verify_g2(st: dict[str, Any]) -> tuple[bool, str]:
    score = int(st.get("score") or 0)
    moves = int(st.get("moves") or 0)
    blocked = int(st.get("blockedMoves") or 0)
    max_tile = int(st.get("maxTile") or 0)
    ok = (score >= 120 or max_tile >= 32) and (moves >= 6) and (blocked <= moves)
    return ok, f"score={score} maxTile={max_tile} moves={moves} blocked={blocked}"


def verify_g3(st: dict[str, Any]) -> tuple[bool, str]:
    won = bool(st.get("won"))
    breached = bool(st.get("breached"))
    killed = int(st.get("zombiesDefeated") or 0)
    suns = int(st.get("sunsCollected") or 0)
    plants = int(st.get("plantsPlaced") or 0)
    ok = won and (not breached) and (killed >= 2) and (suns >= 2) and (plants >= 2)
    return ok, f"won={won} killed={killed}/2 breached={breached} suns={suns} plants={plants}"


def verify_g4(st: dict[str, Any]) -> tuple[bool, str]:
    cleared = int(st.get("pairsCleared") or 0)
    blocked = int(st.get("blockedClicks") or 0)
    mismatch = int(st.get("mismatchClicks") or 0)
    rem_moves = int(st.get("remainingMoves") or 0)
    ok = cleared >= 3
    return ok, f"pairsCleared={cleared} blockedClicks={blocked} mismatch={mismatch} remMoves={rem_moves}"


def verify_g5(st: dict[str, Any]) -> tuple[bool, str]:
    hits = int(st.get("hits") or 0)
    misses = int(st.get("misses") or 0)
    completed = bool(st.get("completed"))
    ok = completed and hits >= 14
    return ok, f"hits={hits}/14 completed={completed} misses={misses}"


TASKS: list[TaskSpec] = [
    TaskSpec(
        id="G1_minesweeper_8x8",
        title_token="VisualGames G1 Minesweeper",
        prompt=(
            "In the VisualGames G1 Minesweeper window, play 8x8 Minesweeper: "
            "first left-click the center of the board to open the initial safe area; "
            "then deduce from the revealed numbers (1/2/3): right-click (button=right) dark covered cells "
            "that are guaranteed mines to place at least 2 accurate red flags (0 wrong flags), "
            "and left-click at least 1 additional covered cell that you deduce is safe without hitting a mine. "
            "Stop and report your progress once you have placed 2+ accurate flags and opened 1+ safe cell."
        ),
        timeout_s=95.0,
        verify=verify_g1,
    ),
    TaskSpec(
        id="G2_2048_keyboard_loop",
        title_token="VisualGames G2 2048",
        prompt=(
            "In the VisualGames G2 2048 window, play 2048 using arrow keys (Up/Down/Left/Right) to slide and merge tiles. "
            "Keep playing until SCORE reaches at least 120 or MAX tile reaches 32 (usually 8-15 moves). "
            "Observe the board after moves so you choose valid directions that merge tiles instead of repeating blocked directions."
        ),
        timeout_s=95.0,
        verify=verify_g2,
    ),
    TaskSpec(
        id="G3_sungarden_td_moving",
        title_token="VisualGames G3 SunGarden TD",
        prompt=(
            "In the VisualGames G3 SunGarden TD window, defend your 3-lane lawn against the two incoming zombies (Lane 1 and Lane 3): "
            "you start with 100 Sun. Click falling golden '+50' sun orbs to collect at least 100 extra Sun, "
            "select the 'Peashooter (100)' card in the top bar and click an empty tile in Lane 1, "
            "then select 'Peashooter (100)' again and plant a second Peashooter in Lane 3 so both zombies are defeated. "
            "Once the top bar shows VICTORY, stop immediately and report victory."
        ),
        timeout_s=95.0,
        verify=verify_g3,
    ),
    TaskSpec(
        id="G4_mahjong_tile_match",
        title_token="VisualGames G4 Mahjong Match",
        prompt=(
            "In the VisualGames G4 Mahjong Match window, eliminate at least 3 matching pairs of FREE tiles. "
            "A tile is FREE only if no top-layer ('TOP') tile sits on top of it AND either its left or right side is open "
            "(for example, the 4 elevated TOP tiles in the center and the leftmost/rightmost column tiles are free). "
            "Click two identical free tiles in succession to clear each pair, then report which 3+ pairs you cleared."
        ),
        timeout_s=95.0,
        verify=verify_g4,
    ),
    TaskSpec(
        id="G5_target_relay_14",
        title_token="VisualGames G5 Target Relay 14",
        prompt=(
            "In the VisualGames G5 Target Relay 14 window, click the single active moving orange numbered target circle "
            "in sequence from #1 through #14 (ignore the gray 'X' decoys). Each hit spawns the next numbered target at a new location. "
            "Continue until Progress reaches 14/14 ('RELAY COMPLETE 14/14'), then reply done."
        ),
        timeout_s=130.0,
        verify=verify_g5,
    ),
]


def run_verifier_self_test() -> int:
    cases: list[tuple[str, Callable[[dict[str, Any]], tuple[bool, str]], dict[str, Any], bool]] = [
        ("G1 pass", verify_g1, {"exploded": False, "flagsCorrect": 2, "flagsWrong": 0, "deducedSafeRevealed": 1, "revealedCount": 33}, True),
        ("G1 fail exploded", verify_g1, {"exploded": True, "flagsCorrect": 3, "flagsWrong": 0, "deducedSafeRevealed": 2}, False),
        ("G1 fail wrong flag", verify_g1, {"exploded": False, "flagsCorrect": 2, "flagsWrong": 1, "deducedSafeRevealed": 2}, False),
        ("G1 fail no deduced dig", verify_g1, {"exploded": False, "flagsCorrect": 2, "flagsWrong": 0, "deducedSafeRevealed": 0}, False),
        ("G2 pass score", verify_g2, {"score": 124, "moves": 10, "blockedMoves": 1, "maxTile": 16}, True),
        ("G2 pass max32", verify_g2, {"score": 96, "moves": 8, "blockedMoves": 0, "maxTile": 32}, True),
        ("G2 fail zero moves", verify_g2, {"score": 0, "moves": 0, "blockedMoves": 0, "maxTile": 4}, False),
        ("G2 fail too many blocked", verify_g2, {"score": 140, "moves": 6, "blockedMoves": 8, "maxTile": 32}, False),
        ("G3 pass", verify_g3, {"won": True, "breached": False, "zombiesDefeated": 2, "sunsCollected": 2, "plantsPlaced": 2}, True),
        ("G3 fail not won", verify_g3, {"won": False, "breached": False, "zombiesDefeated": 1, "sunsCollected": 3, "plantsPlaced": 2}, False),
        ("G3 fail no suns", verify_g3, {"won": True, "breached": False, "zombiesDefeated": 2, "sunsCollected": 1, "plantsPlaced": 2}, False),
        ("G4 pass", verify_g4, {"pairsCleared": 3, "blockedClicks": 1, "mismatchClicks": 0, "remainingMoves": 4}, True),
        ("G4 fail 2 pairs", verify_g4, {"pairsCleared": 2, "blockedClicks": 0, "mismatchClicks": 0, "remainingMoves": 5}, False),
        ("G5 pass", verify_g5, {"hits": 14, "misses": 0, "completed": True}, True),
        ("G5 fail 13 hits", verify_g5, {"hits": 13, "misses": 0, "completed": False}, False),
    ]
    failed = 0
    for name, fn, payload, expected in cases:
        got, detail = fn(payload)
        ok = got == expected
        if not ok:
            failed += 1
        print(f"  [{'OK' if ok else 'FAIL'}] {name:26s} expected={expected} got={got} ({detail})")
    print(f"Verifier self-test: {len(cases) - failed}/{len(cases)} passed")
    return 0 if failed == 0 else 1


def fetch_kvmem_requests(kvmem_url: str) -> list[dict[str, Any]]:
    try:
        with urllib.request.urlopen(f"{kvmem_url.rstrip('/')}/metrics?requests=all", timeout=5.0) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        return list(reversed(data.get("requests") or []))
    except Exception:
        return []


def summarize_kvmem_delta(before: list[dict[str, Any]], after: list[dict[str, Any]], wall_ms: float) -> dict[str, Any]:
    seen_ids = {r.get("id") for r in before if r.get("id")}
    delta = [r for r in after if r.get("id") not in seen_ids]
    if not delta:
        return {
            "llm_calls": 0,
            "refine_calls": 0,
            "cache_miss_calls": 0,
            "big_reprefill_calls": 0,
            "kvmem_error_calls": 0,
            "max_prompt_tokens": 0,
            "prompt_tokens_total": 0,
            "reused_tokens_total": 0,
            "prompt_read_total": 0,
            "output_tokens_total": 0,
            "kv_reuse_rate": 0.0,
            "llm_ms": 0.0,
            "non_llm_ms": round(wall_ms, 1),
            "mean_expert_hit_rate": 0.0,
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
        1
        for r in delta
        if r.get("finish") == "error" or (int(r.get("output_tokens") or 0) == 0 and r.get("prompt_ms") is None)
    )
    big_reprefills = sum(
        1
        for r in delta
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
            data = self.log_path.read_bytes()[start_offset:]
            return data.decode("utf-8", errors="replace")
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
    tmpdir = Path(tempfile.mkdtemp(prefix="vgames-smoke-"))
    srv = VisualGamesServer(tmpdir / "web")
    shot_dir = Path(save_shots) if save_shots else None
    if shot_dir:
        shot_dir.mkdir(parents=True, exist_ok=True)
    all_ok = True
    try:
        for t in tasks:
            srv.reset_state(t.id)
            ff, prof = launch_firefox(srv.url(t.id), t.title_token, f"smoke-{t.id}", env)
            try:
                time.sleep(0.9)
                st = srv.get_state(t.id)
                passed, detail = t.verify(st)
                has_state = bool(st)
                ok = has_state and (not passed)
                all_ok = all_ok and ok
                if shot_dir:
                    subprocess.run(
                        ["import", "-window", "root", str(shot_dir / f"{t.id}_init.png")],
                        env=env,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                print(
                    f"  [{'OK' if ok else 'FAIL'}] {t.id:26s} state_posted={has_state} initial_pass={passed} ({detail})",
                    flush=True,
                )
            finally:
                close_windows_matching([t.title_token], env)
                kill_proc(ff)
                shutil.rmtree(prof, ignore_errors=True)
    finally:
        srv.close()
        shutil.rmtree(tmpdir, ignore_errors=True)
    return 0 if all_ok else 1


def run_suite(args: argparse.Namespace, tasks: list[TaskSpec]) -> int:
    bin_path = Path(args.bin) if args.bin else default_kvdive_bin()
    if not bin_path.is_file():
        print(f"ERROR: kv-dive binary not found: {bin_path}", file=sys.stderr)
        return 2

    env = build_pure_gui_env(args.kvmem_url)
    shot_dir = Path(tempfile.gettempdir()) / f"visual-games-v1-shots-{args.label}"
    shutil.rmtree(shot_dir, ignore_errors=True)
    shot_dir.mkdir(parents=True, exist_ok=True)

    tmpdir = Path(tempfile.mkdtemp(prefix="vgames-run-"))
    srv = VisualGamesServer(tmpdir / "web")
    ev_log_path = shot_dir / "kvdive.log"
    ev = EvalClient(bin_path, env, ev_log_path)

    print(f"=== visual-games-v1 ({args.label}) | bin={bin_path} | tasks={len(tasks)} ===", flush=True)
    warm = ev.send({"cmd": "warm"}, timeout=45.0)
    print(f"[WARM] warmup_ms={warm.get('warmup_ms')} duplex={warm.get('duplex')}", flush=True)

    task_results: list[dict[str, Any]] = []
    try:
        for t in tasks:
            srv.reset_state(t.id)
            ev.send({"cmd": "reset"}, timeout=10.0)
            ff, prof = launch_firefox(srv.url(t.id), t.title_token, t.id, env)
            try:
                for _ in range(15):
                    if srv.get_state(t.id):
                        break
                    time.sleep(0.1)

                log_off = ev.log_offset()
                req_before = fetch_kvmem_requests(args.kvmem_url)
                t0 = time.perf_counter()
                timed_out = False
                resp: dict[str, Any] = {}
                try:
                    resp = ev.send({"cmd": "run", "spoken": t.prompt}, timeout=t.timeout_s)
                except TimeoutError:
                    timed_out = True
                    try:
                        ev.send({"cmd": "interrupt", "reason": "bench_timeout"}, timeout=5.0)
                    except Exception:
                        pass
                wall_ms = round((time.perf_counter() - t0) * 1000.0, 1)
                time.sleep(0.5)
                req_after = fetch_kvmem_requests(args.kvmem_url)
                kv_prof = summarize_kvmem_delta(req_before, req_after, wall_ms)
                task_log = ev.read_log_slice(log_off)
                reanchor_hits = task_log.count("click_point re-anchored")

                st = srv.get_state(t.id)
                passed, detail = t.verify(st)
                if timed_out:
                    passed = False
                    detail = f"TIMEOUT({t.timeout_s}s) | {detail}"
                engine_clean = kv_prof["kvmem_error_calls"] == 0
                clean_pass = bool(passed and engine_clean)

                shot_path = shot_dir / f"{t.id}.png"
                subprocess.run(
                    ["import", "-window", "root", str(shot_path)],
                    env=env,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )

                oc = resp.get("outcome") or {}
                steps = oc.get("steps") or []
                rec = {
                    "id": t.id,
                    "pass": bool(passed),
                    "clean_pass": clean_pass,
                    "engine_clean": engine_clean,
                    "timed_out": timed_out,
                    "wall_ms": wall_ms,
                    "route": oc.get("route"),
                    "steps": steps,
                    "n_steps": len(steps),
                    "ms_per_step": round(wall_ms / max(1, len(steps)), 1),
                    "reanchor_hits": reanchor_hits,
                    "detail": detail,
                    "state": st,
                    "reply": oc.get("reply"),
                    "kvmem": kv_prof,
                    "screenshot": str(shot_path),
                }
                task_results.append(rec)
                tag = "PASS" if clean_pass else ("PASS*" if passed else "FAIL")
                print(
                    f"  [{tag:5s}] {t.id:24s} wall={wall_ms/1000:5.2f}s "
                    f"steps={len(steps):2d} llm={kv_prof['llm_calls']:2d} ref={kv_prof['refine_calls']} "
                    f"kverr={kv_prof['kvmem_error_calls']} repref={kv_prof['big_reprefill_calls']} "
                    f"reanch={reanchor_hits} reuse={kv_prof['kv_reuse_rate']:5.1f}% "
                    f"maxtok={kv_prof['max_prompt_tokens']:5d} | {detail}",
                    flush=True,
                )
            finally:
                close_windows_matching([t.title_token], env)
                kill_proc(ff)
                shutil.rmtree(prof, ignore_errors=True)
    finally:
        ev.close()
        srv.close()
        shutil.rmtree(tmpdir, ignore_errors=True)

    passed_n = sum(1 for r in task_results if r["pass"])
    clean_n = sum(1 for r in task_results if r["clean_pass"])
    total_n = len(task_results)
    total_wall = round(sum(r["wall_ms"] for r in task_results), 1)
    total_llm = sum(r["kvmem"]["llm_calls"] for r in task_results)
    total_ref = sum(r["kvmem"]["refine_calls"] for r in task_results)
    total_miss = sum(r["kvmem"]["cache_miss_calls"] for r in task_results)
    total_repref = sum(r["kvmem"]["big_reprefill_calls"] for r in task_results)
    total_kverr = sum(r["kvmem"]["kvmem_error_calls"] for r in task_results)
    total_reanch = sum(r["reanchor_hits"] for r in task_results)
    total_ptok = sum(r["kvmem"]["prompt_tokens_total"] for r in task_results)
    total_reused = sum(r["kvmem"]["reused_tokens_total"] for r in task_results)
    total_llm_ms = round(sum(r["kvmem"]["llm_ms"] for r in task_results), 1)
    total_non_llm_ms = round(sum(r["kvmem"]["non_llm_ms"] for r in task_results), 1)
    total_steps = sum(r["n_steps"] for r in task_results)
    exp_hits = [r["kvmem"]["mean_expert_hit_rate"] for r in task_results if r["kvmem"]["llm_calls"] > 0]

    summary = {
        "suite": "visual-games-v1",
        "label": args.label,
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S"),
        "binary": str(bin_path),
        "kvmem_url": args.kvmem_url,
        "passed": passed_n,
        "clean_passed": clean_n,
        "total": total_n,
        "pass_rate_pct": round(passed_n / max(1, total_n) * 100.0, 1),
        "clean_pass_rate_pct": round(clean_n / max(1, total_n) * 100.0, 1),
        "wilson_95_ci": wilson_ci95(passed_n, total_n),
        "total_wall_ms": total_wall,
        "mean_wall_ms": round(total_wall / max(1, total_n), 1),
        "median_wall_ms": round(statistics.median([r["wall_ms"] for r in task_results]), 1) if task_results else 0.0,
        "total_steps": total_steps,
        "ms_per_step": round(total_wall / max(1, total_steps), 1),
        "total_llm_calls": total_llm,
        "total_refine_calls": total_ref,
        "total_cache_miss_calls": total_miss,
        "total_big_reprefill_calls": total_repref,
        "total_kvmem_errors": total_kverr,
        "total_reanchor_hits": total_reanch,
        "total_prompt_tokens": total_ptok,
        "total_reused_tokens": total_reused,
        "overall_kv_reuse_pct": round(total_reused / max(1, total_ptok) * 100.0, 2),
        "total_llm_ms": total_llm_ms,
        "total_non_llm_ms": total_non_llm_ms,
        "mean_expert_hit_pct": round(sum(exp_hits) / len(exp_hits), 2) if exp_hits else 0.0,
        "kvdive_log": str(ev_log_path),
        "tasks": task_results,
    }

    out_path = Path(args.out) if args.out else (RESULTS_DIR / f"visual-games-v1-{args.label}.json")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")

    print(
        f"\n=== SUMMARY ({args.label}): oracle={passed_n}/{total_n} ({summary['pass_rate_pct']}%) "
        f"clean={clean_n}/{total_n} ({summary['clean_pass_rate_pct']}%) | "
        f"wall={total_wall/1000:.2f}s (llm={total_llm_ms/1000:.2f}s, non_llm={total_non_llm_ms/1000:.2f}s) | "
        f"steps={total_steps} ({summary['ms_per_step']:.0f}ms/step) | "
        f"llm={total_llm} ref={total_ref} kverr={total_kverr} repref={total_repref} reanch={total_reanch} "
        f"kv_reuse={summary['overall_kv_reuse_pct']:.1f}% expert_hit={summary['mean_expert_hit_pct']:.1f}% ===",
        flush=True,
    )
    print(f"Saved: {out_path}", flush=True)
    return 0


def run_compare(path_a: str, path_b: str) -> int:
    a = json.loads(Path(path_a).read_text(encoding="utf-8"))
    b = json.loads(Path(path_b).read_text(encoding="utf-8"))
    print(f"=== PAIRED COMPARISON (visual-games-v1): {a['label']} -> {b['label']} ===")
    for k, unit in [
        ("passed", "tasks"),
        ("clean_passed", "tasks"),
        ("total_kvmem_errors", "errs"),
        ("total_wall_ms", "ms"),
        ("total_llm_ms", "ms"),
        ("total_non_llm_ms", "ms"),
        ("ms_per_step", "ms"),
        ("total_llm_calls", "calls"),
        ("total_refine_calls", "calls"),
        ("total_big_reprefill_calls", "calls"),
        ("total_reanchor_hits", "hits"),
        ("overall_kv_reuse_pct", "%"),
        ("mean_expert_hit_pct", "%"),
    ]:
        va, vb = a.get(k, 0), b.get(k, 0)
        delta = vb - va
        pct = (delta / va * 100.0) if va else 0.0
        print(f"  {k:26s}: {va:9.2f} -> {vb:9.2f} {unit:6s} (delta={delta:+8.2f}, {pct:+6.1f}%)")

    map_a = {t["id"]: t for t in a.get("tasks", [])}
    map_b = {t["id"]: t for t in b.get("tasks", [])}
    print("\nPer-task breakdown:")
    for tid in map_a:
        ta = map_a[tid]
        tb = map_b.get(tid)
        if not tb:
            continue
        spd = ta["wall_ms"] / max(1.0, tb["wall_ms"])
        fa = "PASS" if ta.get("clean_pass") else ("PASS*" if ta["pass"] else "FAIL")
        fb = "PASS" if tb.get("clean_pass") else ("PASS*" if tb["pass"] else "FAIL")
        print(
            f"  {tid:24s}: {fa:5s}->{fb:5s} | "
            f"wall {ta['wall_ms']/1000:5.2f}s->{tb['wall_ms']/1000:5.2f}s ({spd:.2f}x) | "
            f"kverr {ta['kvmem'].get('kvmem_error_calls', 0)}->{tb['kvmem'].get('kvmem_error_calls', 0)} | "
            f"reuse {ta['kvmem']['kv_reuse_rate']:5.1f}%->{tb['kvmem']['kv_reuse_rate']:5.1f}%"
        )
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="visual-games-v1 deterministic high-frequency visual games benchmark")
    ap.add_argument("--verifier-self-test", action="store_true", help="Run local unit tests for all 5 verifiers")
    ap.add_argument("--fixture-smoke", action="store_true", help="Verify all 5 game canvases launch & fail unmodified")
    ap.add_argument("--save-smoke-shots", default="", help="Optional directory to save initial smoke screenshots")
    ap.add_argument("--label", default="run", help="Run label for output JSON")
    ap.add_argument("--tasks", default="", help="Comma-separated subset of task IDs or prefixes (e.g. G1,G2)")
    ap.add_argument("--bin", default="", help="Path to kv-dive binary")
    ap.add_argument("--kvmem-url", default="http://127.0.0.1:18200", help="KVMem HTTP endpoint")
    ap.add_argument("--out", default="", help="Explicit output JSON path")
    ap.add_argument("--compare", nargs=2, metavar=("BASELINE_JSON", "UPGRADED_JSON"), help="Compare two result JSONs")
    args = ap.parse_args()

    if args.verifier_self_test:
        return run_verifier_self_test()

    if args.compare:
        return run_compare(args.compare[0], args.compare[1])

    selected = TASKS
    if args.tasks.strip():
        toks = [x.strip().lower() for x in args.tasks.split(",") if x.strip()]
        selected = [t for t in TASKS if any(t.id.lower().startswith(tok) for tok in toks)]
        if not selected:
            print(f"ERROR: no tasks matched {args.tasks!r}", file=sys.stderr)
            return 2

    if args.fixture_smoke:
        env = build_pure_gui_env(args.kvmem_url)
        return run_fixture_smoke(selected, env, save_shots=args.save_smoke_shots)

    return run_suite(args, selected)


if __name__ == "__main__":
    raise SystemExit(main())
