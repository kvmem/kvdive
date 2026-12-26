#!/usr/bin/env python3
"""High-Frequency Multi-Step Pure-Visual Benchmark (`visual-hf-v1`) for KV-Dive.

Runs 6 zero-AT-SPI2 pure-<canvas> multi-step visual tasks on real Linux X11 Firefox
against KV-Dive (`kv-dive --eval-server`) + local KVMem (`127.0.0.1:18200`), collecting
per-task pass/fail, wall latency, exact KVMem `/metrics` request deltas (LLM calls,
refine sub-calls, KV reuse rate, cache misses, expert hit rate), and final screenshots.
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
    VisualHfServer,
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


def verify_t1(st: dict[str, Any]) -> tuple[bool, str]:
    texts = st.get("addedTexts") or []
    ship_ok = any("ship" in (t.get("text") or "").lower() and t.get("inBox3") for t in texts)
    status_ok = st.get("status") == "Ready"
    return bool(ship_ok and status_ok), f"ship_in_box3={ship_ok} status={st.get('status')!r} texts={texts}"


def verify_t2(st: dict[str, Any]) -> tuple[bool, str]:
    ok = (
        bool(st.get("overlayHidden"))
        and st.get("tool") == "brush"
        and st.get("color") == "blue"
        and st.get("brushSize") == 24
        and bool(st.get("applied"))
    )
    return ok, (
        f"overlayHidden={st.get('overlayHidden')} tool={st.get('tool')!r} "
        f"color={st.get('color')!r} size={st.get('brushSize')} applied={st.get('applied')}"
    )


def verify_t3(st: dict[str, Any]) -> tuple[bool, str]:
    pl = st.get("placements") or {}
    ok = pl.get("API") == "Done" and pl.get("UI") == "In Progress" and pl.get("QA") == "Review"
    return ok, f"placements={pl}"


def verify_t4(st: dict[str, Any]) -> tuple[bool, str]:
    ok = st.get("approvedCard") == 9
    return ok, f"approvedCard={st.get('approvedCard')} scrollY={st.get('scrollY')}/{st.get('maxScroll')}"


def verify_t5(st: dict[str, Any]) -> tuple[bool, str]:
    b = st.get("brightness", -1)
    c = st.get("contrast", -1)
    ok = (
        bool(st.get("saved"))
        and 67 <= b <= 83
        and 22 <= c <= 38
        and st.get("autoFix") is True
        and st.get("hdr") is True
        and st.get("denoise") is False
    )
    return ok, (
        f"bright={b} contrast={c} autoFix={st.get('autoFix')} "
        f"hdr={st.get('hdr')} denoise={st.get('denoise')} saved={st.get('saved')}"
    )


def verify_t6(st: dict[str, Any]) -> tuple[bool, str]:
    ok = (
        bool(st.get("exported"))
        and st.get("format") == "PNG"
        and st.get("scale") == "2x"
        and st.get("includeBg") is True
    )
    return ok, (
        f"step={st.get('step')} format={st.get('format')!r} scale={st.get('scale')!r} "
        f"includeBg={st.get('includeBg')} exported={st.get('exported')}"
    )


TASKS: list[TaskSpec] = [
    TaskSpec(
        id="T1_canvas_flowchart",
        title_token="VisualHF T1 Flowchart",
        prompt=(
            "In the VisualHF T1 Flowchart window on screen, select the 'A Text' tool in the top toolbar, "
            "click inside the lower half of the third orange box (below the paper plane icon), type Ship and press Enter. "
            "Then click the bottom-right 'Status: Draft' badge twice until it displays 'Status: Ready'."
        ),
        timeout_s=90.0,
        verify=verify_t1,
    ),
    TaskSpec(
        id="T2_dynamic_studio_palette",
        title_token="VisualHF T2 Studio Palette",
        prompt=(
            "In the VisualHF T2 Studio Palette window, complete these steps in order: "
            "(1) open the Layers tab in the right inspector panel and click the eye icon next to the Overlay layer to hide it; "
            "(2) select the Brush tool from the left vertical toolbar; "
            "(3) in the Brush options that appear on the right, pick the Blue color swatch, select the 24px brush size, "
            "and click the Apply Brush button."
        ),
        timeout_s=110.0,
        verify=verify_t2,
    ),
    TaskSpec(
        id="T3_kanban_multi_drag",
        title_token="VisualHF T3 Kanban Drag",
        prompt=(
            "In the VisualHF T3 Kanban Drag window, drag the three colored cards from Backlog into their target columns: "
            "drag the blue API card into the Done column, drag the green UI card into the In Progress column, "
            "and drag the purple QA card into the Review column."
        ),
        timeout_s=100.0,
        verify=verify_t3,
    ),
    TaskSpec(
        id="T4_scroll_feed_hunt",
        title_token="VisualHF T4 Scroll Feed",
        prompt=(
            "In the VisualHF T4 Scroll Feed window, scroll down through the audit report cards until you find "
            "the gold-star card 'Card #09' ('Audit Report Q4'), then click its 'Approve #09' button."
        ),
        timeout_s=95.0,
        verify=verify_t4,
    ),
    TaskSpec(
        id="T5_mixer_sliders_toggles",
        title_token="VisualHF T5 Photo Mixer",
        prompt=(
            "In the VisualHF T5 Photo Mixer window, adjust the Photo Calibration Panel: "
            "set Brightness to around 75 (between 67 and 83), set Contrast to around 30 (between 22 and 38), "
            "turn HDR ON and turn Denoise OFF (keep Auto-Fix ON), and finally click Save Preset."
        ),
        timeout_s=110.0,
        verify=verify_t5,
    ),
    TaskSpec(
        id="T6_wizard_chain_4step",
        title_token="VisualHF T6 Export Wizard",
        prompt=(
            "In the VisualHF T6 Export Wizard window, complete all 4 wizard steps: "
            "Step 1 choose PNG and click Next; "
            "Step 2 choose 2x (Retina) and click Next; "
            "Step 3 check 'Include Background' and click Next; "
            "Step 4 click Export Now."
        ),
        timeout_s=110.0,
        verify=verify_t6,
    ),
]


def fetch_kvmem_requests(kvmem_url: str) -> list[dict[str, Any]]:
    try:
        with urllib.request.urlopen(f"{kvmem_url.rstrip('/')}/metrics?requests=all", timeout=5.0) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        # /metrics returns newest-first; normalize to chronological order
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
    # 1:1 refine sub-calls use max_tokens=120
    refines = sum(1 for r in delta if int(r.get("kvmem_monitor_limit") or 0) == 120)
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
        }
        for r in delta
    ]
    return {
        "llm_calls": len(delta),
        "refine_calls": refines,
        "cache_miss_calls": misses,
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
    def __init__(self, bin_path: Path, env: dict[str, str]):
        self.proc = subprocess.Popen(
            [str(bin_path), "--eval-server"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            env=env,
            bufsize=1,
        )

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


def build_pure_gui_env(kvmem_url: str) -> dict[str, str]:
    env = os.environ.copy()
    env.setdefault("DISPLAY", ":1")
    env.setdefault("XAUTHORITY", "/run/user/1000/gdm/Xauthority")
    env.setdefault("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus")
    env["DIVE_KVMEM_URL"] = kvmem_url
    env["DIVE_SHELL"] = "0"
    env["DIVE_FILES"] = "0"
    env["DIVE_CONFIRM_GATE"] = "0"
    return env


def run_fixture_smoke(tasks: list[TaskSpec], env: dict[str, str]) -> int:
    tmpdir = Path(tempfile.mkdtemp(prefix="vhf-smoke-"))
    srv = VisualHfServer(tmpdir / "web")
    all_ok = True
    try:
        for t in tasks:
            srv.reset_state(t.id)
            ff, prof = launch_firefox(srv.url(t.id), t.title_token, f"smoke-{t.id}", env)
            try:
                time.sleep(0.8)
                st = srv.get_state(t.id)
                passed, detail = t.verify(st)
                has_state = bool(st)
                ok = has_state and (not passed)
                all_ok = all_ok and ok
                print(f"  [{'OK' if ok else 'FAIL'}] {t.id:28s} state_posted={has_state} initial_pass={passed} ({detail})", flush=True)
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
    shot_dir = Path(tempfile.gettempdir()) / f"visual-hf-v1-shots-{args.label}"
    shutil.rmtree(shot_dir, ignore_errors=True)
    shot_dir.mkdir(parents=True, exist_ok=True)

    tmpdir = Path(tempfile.mkdtemp(prefix="vhf-run-"))
    srv = VisualHfServer(tmpdir / "web")
    ev = EvalClient(bin_path, env)

    print(f"=== visual-hf-v1 ({args.label}) | bin={bin_path} | tasks={len(tasks)} ===", flush=True)
    warm = ev.send({"cmd": "warm"}, timeout=45.0)
    print(f"[WARM] warmup_ms={warm.get('warmup_ms')} duplex={warm.get('duplex')}", flush=True)

    task_results: list[dict[str, Any]] = []
    try:
        for t in tasks:
            srv.reset_state(t.id)
            ev.send({"cmd": "reset"}, timeout=10.0)
            ff, prof = launch_firefox(srv.url(t.id), t.title_token, t.id, env)
            try:
                # Wait briefly for initial canvas state beacon
                for _ in range(15):
                    if srv.get_state(t.id):
                        break
                    time.sleep(0.1)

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

                st = srv.get_state(t.id)
                passed, detail = t.verify(st)
                if timed_out:
                    passed = False
                    detail = f"TIMEOUT({t.timeout_s}s) | {detail}"

                shot_path = shot_dir / f"{t.id}.png"
                subprocess.run(["import", "-window", "root", str(shot_path)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

                oc = resp.get("outcome") or {}
                steps = oc.get("steps") or []
                rec = {
                    "id": t.id,
                    "pass": bool(passed),
                    "timed_out": timed_out,
                    "wall_ms": wall_ms,
                    "route": oc.get("route"),
                    "steps": steps,
                    "n_steps": len(steps),
                    "ms_per_step": round(wall_ms / max(1, len(steps)), 1),
                    "detail": detail,
                    "state": st,
                    "reply": oc.get("reply"),
                    "kvmem": kv_prof,
                    "screenshot": str(shot_path),
                }
                task_results.append(rec)
                print(
                    f"  [{'PASS' if passed else 'FAIL'}] {t.id:26s} wall={wall_ms/1000:5.2f}s "
                    f"steps={len(steps):2d} llm={kv_prof['llm_calls']:2d} ref={kv_prof['refine_calls']} "
                    f"miss={kv_prof['cache_miss_calls']} reuse={kv_prof['kv_reuse_rate']:5.1f}% "
                    f"llm_ms={kv_prof['llm_ms']/1000:4.2f}s non_llm={kv_prof['non_llm_ms']/1000:4.2f}s | {detail}",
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
    total_n = len(task_results)
    total_wall = round(sum(r["wall_ms"] for r in task_results), 1)
    total_llm = sum(r["kvmem"]["llm_calls"] for r in task_results)
    total_ref = sum(r["kvmem"]["refine_calls"] for r in task_results)
    total_miss = sum(r["kvmem"]["cache_miss_calls"] for r in task_results)
    total_ptok = sum(r["kvmem"]["prompt_tokens_total"] for r in task_results)
    total_reused = sum(r["kvmem"]["reused_tokens_total"] for r in task_results)
    total_llm_ms = round(sum(r["kvmem"]["llm_ms"] for r in task_results), 1)
    total_non_llm_ms = round(sum(r["kvmem"]["non_llm_ms"] for r in task_results), 1)
    total_steps = sum(r["n_steps"] for r in task_results)
    exp_hits = [r["kvmem"]["mean_expert_hit_rate"] for r in task_results if r["kvmem"]["llm_calls"] > 0]

    summary = {
        "suite": "visual-hf-v1",
        "label": args.label,
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S"),
        "binary": str(bin_path),
        "kvmem_url": args.kvmem_url,
        "passed": passed_n,
        "total": total_n,
        "pass_rate_pct": round(passed_n / max(1, total_n) * 100.0, 1),
        "wilson_95_ci": wilson_ci95(passed_n, total_n),
        "total_wall_ms": total_wall,
        "mean_wall_ms": round(total_wall / max(1, total_n), 1),
        "median_wall_ms": round(statistics.median([r["wall_ms"] for r in task_results]), 1) if task_results else 0.0,
        "total_steps": total_steps,
        "ms_per_step": round(total_wall / max(1, total_steps), 1),
        "total_llm_calls": total_llm,
        "total_refine_calls": total_ref,
        "total_cache_miss_calls": total_miss,
        "total_prompt_tokens": total_ptok,
        "total_reused_tokens": total_reused,
        "overall_kv_reuse_pct": round(total_reused / max(1, total_ptok) * 100.0, 2),
        "total_llm_ms": total_llm_ms,
        "total_non_llm_ms": total_non_llm_ms,
        "mean_expert_hit_pct": round(sum(exp_hits) / len(exp_hits), 2) if exp_hits else 0.0,
        "tasks": task_results,
    }

    out_path = Path(args.out) if args.out else (RESULTS_DIR / f"visual-hf-v1-{args.label}.json")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")

    print(
        f"\n=== SUMMARY ({args.label}): {passed_n}/{total_n} ({summary['pass_rate_pct']}%) | "
        f"wall={total_wall/1000:.2f}s (llm={total_llm_ms/1000:.2f}s, non_llm={total_non_llm_ms/1000:.2f}s) | "
        f"steps={total_steps} ({summary['ms_per_step']:.0f}ms/step) | "
        f"llm_calls={total_llm} refine={total_ref} miss={total_miss} "
        f"kv_reuse={summary['overall_kv_reuse_pct']:.1f}% expert_hit={summary['mean_expert_hit_pct']:.1f}% ===",
        flush=True,
    )
    print(f"Saved: {out_path}", flush=True)
    return 0


def run_compare(path_a: str, path_b: str) -> int:
    a = json.loads(Path(path_a).read_text(encoding="utf-8"))
    b = json.loads(Path(path_b).read_text(encoding="utf-8"))
    print(f"=== PAIRED COMPARISON: {a['label']} -> {b['label']} ===")
    for k, unit in [
        ("passed", "tasks"),
        ("total_wall_ms", "ms"),
        ("total_llm_ms", "ms"),
        ("total_non_llm_ms", "ms"),
        ("ms_per_step", "ms"),
        ("total_llm_calls", "calls"),
        ("total_refine_calls", "calls"),
        ("total_cache_miss_calls", "calls"),
        ("overall_kv_reuse_pct", "%"),
        ("mean_expert_hit_pct", "%"),
    ]:
        va, vb = a.get(k, 0), b.get(k, 0)
        delta = vb - va
        pct = (delta / va * 100.0) if va else 0.0
        print(f"  {k:24s}: {va:9.2f} -> {vb:9.2f} {unit:6s} (delta={delta:+8.2f}, {pct:+6.1f}%)")

    map_a = {t["id"]: t for t in a.get("tasks", [])}
    map_b = {t["id"]: t for t in b.get("tasks", [])}
    print("\nPer-task breakdown:")
    for tid in map_a:
        ta = map_a[tid]
        tb = map_b.get(tid)
        if not tb:
            continue
        spd = ta["wall_ms"] / max(1.0, tb["wall_ms"])
        print(
            f"  {tid:26s}: {'PASS' if ta['pass'] else 'FAIL'}->{('PASS' if tb['pass'] else 'FAIL')} | "
            f"wall {ta['wall_ms']/1000:5.2f}s->{tb['wall_ms']/1000:5.2f}s ({spd:.2f}x) | "
            f"llm {ta['kvmem']['llm_calls']:2d}->{tb['kvmem']['llm_calls']:2d} | "
            f"reuse {ta['kvmem']['kv_reuse_rate']:5.1f}%->{tb['kvmem']['kv_reuse_rate']:5.1f}%"
        )
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="visual-hf-v1 pure-canvas high-frequency visual benchmark")
    ap.add_argument("--fixture-smoke", action="store_true", help="Verify all fixtures launch cleanly and fail unmodified")
    ap.add_argument("--label", default="run", help="Run label for output JSON")
    ap.add_argument("--tasks", default="", help="Comma-separated subset of task IDs or prefixes (e.g. T1,T2)")
    ap.add_argument("--bin", default="", help="Path to kv-dive binary")
    ap.add_argument("--kvmem-url", default="http://127.0.0.1:18200", help="KVMem HTTP endpoint")
    ap.add_argument("--out", default="", help="Explicit output JSON path")
    ap.add_argument("--compare", nargs=2, metavar=("BASELINE_JSON", "UPGRADED_JSON"), help="Compare two result JSONs")
    args = ap.parse_args()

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
        return run_fixture_smoke(selected, env)

    return run_suite(args, selected)


if __name__ == "__main__":
    raise SystemExit(main())
