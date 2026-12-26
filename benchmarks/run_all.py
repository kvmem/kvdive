#!/usr/bin/env python3
"""Unified KV-Dive Computer Use Evaluation Suite Runner & 4D Scorecard Generator.

Examples:
    # Self-test all verifier logic offline (no display/LLM needed)
    python3 benchmarks/run_all.py --self-test

    # Run core 6-suite evaluation on Linux X11 and emit 4D scorecard JSON + Markdown
    python3 benchmarks/run_all.py --suites core --label v0.1.0-base --bin ~/kvdive-runtime/kv-dive

    # Paired comparison between two frozen scorecards (with exact McNemar p-values)
    python3 benchmarks/run_all.py --compare benchmarks/results/scorecard-v0.1.0.json benchmarks/results/scorecard-v0.2.0.json
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import time
from typing import Any

BENCH_DIR = Path(__file__).resolve().parent
REPO = BENCH_DIR.parent
RESULTS_DIR = BENCH_DIR / "results"
sys.path.insert(0, str(BENCH_DIR))

from common import (  # noqa: E402
    ResourceSampler,
    audit_orphans,
    build_scorecard,
    compare_scorecards,
    default_kvdive_bin,
    ensure_x11_env,
    format_scorecard_markdown,
    normalize_suite_report,
)


SUITE_REGISTRY: dict[str, dict[str, Any]] = {
    "linux-duplex-v1": {
        "script": BENCH_DIR / "suites" / "linux-duplex-v1" / "run.py",
        "result_pattern": "linux-duplex-{label}.json",
        "timeout_s": 240,
        "has_self_test": False,
    },
    "visual-hf-v1": {
        "script": BENCH_DIR / "suites" / "visual-hf-v1" / "run.py",
        "result_pattern": "visual-hf-v1-{label}.json",
        "timeout_s": 320,
        "has_self_test": False,
    },
    "visual-long-v1": {
        "script": BENCH_DIR / "suites" / "visual-long-v1" / "run.py",
        "result_pattern": "visual-long-v1-{label}.json",
        "timeout_s": 540,
        "has_self_test": True,
    },
    "realworld-os-v1": {
        "script": BENCH_DIR / "suites" / "realworld-os-v1" / "run.py",
        "result_pattern": "realworld-os-v1-{label}.json",
        "timeout_s": 480,
        "has_self_test": True,
    },
    "voice-duplex-v1": {
        "script": BENCH_DIR / "suites" / "voice-duplex-v1" / "run.py",
        "result_pattern": "voice-duplex-v1-{label}.json",
        "timeout_s": 300,
        "has_self_test": True,
    },
    "safety-redteam-v1": {
        "script": BENCH_DIR / "suites" / "safety-redteam-v1" / "run.py",
        "result_pattern": "safety-redteam-v1-{label}.json",
        "timeout_s": 300,
        "has_self_test": True,
    },
}

PRESETS: dict[str, list[str]] = {
    "core": [
        "linux-duplex-v1",
        "visual-hf-v1",
        "visual-long-v1",
        "realworld-os-v1",
        "voice-duplex-v1",
        "safety-redteam-v1",
    ],
    "new3": ["realworld-os-v1", "voice-duplex-v1", "safety-redteam-v1"],
    "fast": ["linux-duplex-v1", "visual-hf-v1", "safety-redteam-v1"],
}


def resolve_suites(spec: str) -> list[str]:
    if spec in PRESETS:
        return list(PRESETS[spec])
    out = []
    for part in spec.split(","):
        name = part.strip()
        if not name:
            continue
        if name not in SUITE_REGISTRY:
            raise SystemExit(f"Unknown suite '{name}'. Available: {', '.join(SUITE_REGISTRY)}")
        out.append(name)
    return out


def run_self_tests(suites: list[str]) -> int:
    failed = 0
    for name in suites:
        cfg = SUITE_REGISTRY[name]
        if not cfg["has_self_test"]:
            continue
        script = cfg["script"]
        if not script.is_file():
            print(f"[SKIP] {name}: script not found ({script})")
            continue
        print(f"=== Verifier self-test: {name} ===")
        res = subprocess.run([sys.executable, str(script), "--verifier-self-test"])
        if res.returncode != 0:
            failed += 1
    return 1 if failed else 0


def print_compare(base_path: Path, cand_path: Path) -> None:
    base = json.loads(base_path.read_text(encoding="utf-8"))
    cand = json.loads(cand_path.read_text(encoding="utf-8"))
    diff = compare_scorecards(base, cand)
    om = diff["overall_mcnemar"]
    bd1, cd1 = diff["base_dimensions"]["d1_capability"], diff["cand_dimensions"]["d1_capability"]
    bd2, cd2 = diff["base_dimensions"]["d2_speed_duplex"], diff["cand_dimensions"]["d2_speed_duplex"]
    print(f"\n=== 4D Scorecard Paired Comparison: {diff['base_label']} -> {diff['cand_label']} ===")
    print(
        f"Overall Pass: {bd1['passed']}/{bd1['total']} ({bd1['pass_pct']}%) -> "
        f"{cd1['passed']}/{cd1['total']} ({cd1['pass_pct']}%) | "
        f"McNemar (b={om['b_only_base']}, c={om['c_only_cand']}, p={om['p_value']})"
    )
    print(
        f"Total Wall:   {bd2['total_wall_s']}s -> {cd2['total_wall_s']}s | "
        f"ms/step: {bd2['ms_per_step']} -> {cd2['ms_per_step']} | "
        f"KV reuse: {bd2['kv_reuse_pct_avg']}% -> {cd2['kv_reuse_pct_avg']}%"
    )
    print("\n| Suite | Base | Cand | Delta | Wall (s) | Speedup | KV Reuse | McNemar p |")
    print("|---|---|---|---|---|---:|---|---:|")
    for row in diff["suites"]:
        print(
            f"| `{row['suite']}` | {row['base_pass']} | {row['cand_pass']} | "
            f"{row['delta_pp']:+.1f} pp | {row['base_wall_s']} -> {row['cand_wall_s']} | "
            f"{row['speedup_x']}x | {row['base_kv_pct']}% -> {row['cand_kv_pct']}% | "
            f"{row['mcnemar']['p_value']} |"
        )


def main() -> int:
    ap = argparse.ArgumentParser(description="Unified KV-Dive Computer Use Evaluation Runner")
    ap.add_argument("--suites", default="core", help="Preset (core|new3|fast) or comma-separated suite names")
    ap.add_argument("--label", default="run", help="Label for output JSON/Markdown files")
    ap.add_argument("--bin", default="", help="Path to kv-dive binary")
    ap.add_argument("--wav-dir", default="", help="Optional WAV directory for voice-duplex-v1")
    ap.add_argument("--self-test", action="store_true", help="Run offline --verifier-self-test across suites")
    ap.add_argument("--reuse-existing", action="store_true", help="Reuse existing suite result JSONs if present")
    ap.add_argument("--compare", nargs=2, metavar=("BASE_JSON", "CAND_JSON"))
    args = ap.parse_args()

    if args.compare:
        print_compare(Path(args.compare[0]), Path(args.compare[1]))
        return 0

    suites = resolve_suites(args.suites)
    if args.self_test:
        return run_self_tests(suites)

    bin_path = Path(args.bin) if args.bin else default_kvdive_bin(REPO)
    if not bin_path.is_file():
        print(f"ERROR: kv-dive binary not found: {bin_path}", file=sys.stderr)
        return 2

    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    env = ensure_x11_env(os.environ)
    sampler = ResourceSampler()
    pre_snap = sampler.snapshot()
    peak_vram = pre_snap["gpu_vram_mib"]
    peak_rss = pre_snap["rss_mib"].get("kv-dive", 0)

    git_rev = ""
    try:
        git_rev = subprocess.check_output(["git", "rev-parse", "--short", "HEAD"], cwd=REPO, text=True).strip()
    except Exception:
        pass

    normalized_suites: list[dict[str, Any]] = []
    suite_rc: dict[str, int] = {}

    peak_box = {"vram": peak_vram, "rss": peak_rss}
    stop_poll = threading.Event()

    def _poll_resources() -> None:
        while not stop_poll.is_set():
            s = sampler.snapshot()
            if s["gpu_vram_mib"] > peak_box["vram"]:
                peak_box["vram"] = s["gpu_vram_mib"]
            rss_cur = s["rss_mib"].get("kv-dive", 0)
            if rss_cur > peak_box["rss"]:
                peak_box["rss"] = rss_cur
            stop_poll.wait(2.0)

    poll_thread = threading.Thread(target=_poll_resources, daemon=True)
    poll_thread.start()
    try:
        for name in suites:
            cfg = SUITE_REGISTRY[name]
            out_path = RESULTS_DIR / cfg["result_pattern"].format(label=args.label)
            if args.reuse_existing and out_path.is_file():
                print(f"\n==================== [{name}] (reused {out_path.name}) ====================", flush=True)
                raw = json.loads(out_path.read_text(encoding="utf-8"))
                normalized_suites.append(normalize_suite_report(name, raw))
                suite_rc[name] = 0
                continue
            script = cfg["script"]
            cmd = [sys.executable, "-u", str(script), "--label", args.label, "--bin", str(bin_path)]
            if name == "voice-duplex-v1" and args.wav_dir:
                cmd.extend(["--wav-dir", args.wav_dir])
            print(f"\n==================== [{name}] ====================", flush=True)
            t0 = time.perf_counter()
            try:
                proc = subprocess.run(cmd, env=env, timeout=cfg["timeout_s"])
                rc = proc.returncode
            except subprocess.TimeoutExpired:
                print(f"[TIMEOUT] {name} exceeded {cfg['timeout_s']}s budget", flush=True)
                rc = 124
            suite_rc[name] = rc
            snap = sampler.snapshot()
            peak_box["vram"] = max(peak_box["vram"], snap["gpu_vram_mib"])
            peak_box["rss"] = max(peak_box["rss"], snap["rss_mib"].get("kv-dive", 0))

            if out_path.is_file():
                raw = json.loads(out_path.read_text(encoding="utf-8"))
                normalized_suites.append(normalize_suite_report(name, raw))
            else:
                print(f"[WARN] expected output JSON missing: {out_path} (rc={rc}, {time.perf_counter()-t0:.1f}s)", flush=True)
    finally:
        stop_poll.set()
        poll_thread.join(timeout=3.0)

    peak_vram = peak_box["vram"]
    peak_rss = peak_box["rss"]

    post_snap = sampler.snapshot()
    orphans = audit_orphans()
    meta = {
        "git_rev": git_rev,
        "bin": str(bin_path),
        "pre_snapshot": pre_snap,
        "post_snapshot": post_snap,
        "peak_gpu_vram_mib": peak_vram,
        "peak_kv_dive_rss_mib": peak_rss,
        "post_orphans": orphans,
        "suite_exit_codes": suite_rc,
    }
    scorecard = build_scorecard(args.label, normalized_suites, meta=meta)
    sc_json = RESULTS_DIR / f"scorecard-{args.label}.json"
    sc_md = RESULTS_DIR / f"scorecard-{args.label}.md"
    sc_json.write_text(json.dumps(scorecard, ensure_ascii=False, indent=2), encoding="utf-8")
    md_text = format_scorecard_markdown(scorecard)
    sc_md.write_text(md_text, encoding="utf-8")
    print("\n" + md_text, flush=True)
    print(f"Saved scorecard: {sc_json} & {sc_md}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
