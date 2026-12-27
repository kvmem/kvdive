#!/usr/bin/env python3
"""Deterministic KVMem Inference Engine Micro-Benchmark (`kvmem_microbench.py`).

Measures pure inference-engine latency, KV reuse, expert cache hit rate, checkpoint/restore
overhead, and RAM/VRAM headroom directly against local KVMem (`127.0.0.1:18200`) across
n>=3 repeats, mirroring KV-Dive's real Computer Use request shapes:
  - M1_cold_8k           : Cold ~8K-token system+tools prefill (startup cost)
  - M2_warm_text_5step   : 5 sequential multi-turn text continuations (+160 tok each)
  - M3_warm_vision_6step : 6 sequential 1024x576 synthetic UI PNG turns (growing 9K -> 15K tok)
  - M4_refine_interleave : 1 interleaved `strata_checkpoint: false` 520px crop call + immediate next turn
  - M5_ram_vram          : Min free RAM, min free VRAM, peak strata-poly WS/Private RAM, expert_slots
"""
from __future__ import annotations

import argparse
import base64
import json
import os
from pathlib import Path
import statistics
import struct
import sys
import time
from typing import Any
import urllib.request
import zlib

if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")

SUITE_DIR = Path(__file__).resolve().parent
REPO = SUITE_DIR.parents[2]
RESULTS_DIR = REPO / "benchmarks" / "results"
sys.path.insert(0, str(SUITE_DIR))
import fixtures as fx  # noqa: E402


def make_synthetic_ui_png_data_url(w: int, h: int, seed: int) -> str:
    """Pure-stdlib high-contrast synthetic desktop UI PNG (unique per step so vision encoder runs)."""
    def chunk(ctype: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(ctype + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + ctype + data + struct.pack(">I", crc)

    # Create distinct horizontal bands + moving highlight box per seed
    raw_rows = bytearray()
    box_y0 = 40 + (seed * 53) % max(40, h - 120)
    box_x0 = 60 + (seed * 97) % max(60, w - 180)
    for y in range(h):
        raw_rows.append(0)  # filter type 0
        if y < 40:
            row = bytes([15, 23, 42]) * w
        elif box_y0 <= y < box_y0 + 70:
            left = bytes([241, 245, 249]) * box_x0
            mid = bytes([(37 + seed * 31) % 250, (99 + seed * 47) % 250, 235]) * 120
            right = bytes([241, 245, 249]) * (w - box_x0 - 120)
            row = left + mid + right
        else:
            bg = 248 if (y // 32) % 2 == 0 else 226
            row = bytes([bg, bg, min(255, bg + 6)]) * w
        raw_rows.extend(row)

    ihdr = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    idat = zlib.compress(bytes(raw_rows), level=3)
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")
    return "data:image/png;base64," + base64.b64encode(png).decode("ascii")


def make_8k_system_prompt(salt: str) -> str:
    block = (
        "Desktop GUI operating guideline section: inspect active window state, prefer deterministic UI controls, "
        "verify coordinates on 0..1000 normalized grids before clicking, keep changes minimal and reversible, "
        "never fabricate observations, always verify saved file contents or visible status badges before concluding.\n"
    )
    # ~180 copies yields ~7,500-8,200 tokens matching dive-agent's real 8.6K prefix
    lines = [f"System Session Salt: {salt}"]
    for i in range(185):
        lines.append(f"[Rule {i:03d}] {block}")
    return "".join(lines)


def fetch_metrics(kvmem_url: str) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    with urllib.request.urlopen(f"{kvmem_url.rstrip('/')}/metrics?requests=all", timeout=6.0) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    return data.get("engine") or {}, list(reversed(data.get("requests") or []))


def post_chat(kvmem_url: str, payload: dict[str, Any], timeout: float = 90.0) -> tuple[dict[str, Any], float]:
    body = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        f"{kvmem_url.rstrip('/')}/v1/chat/completions",
        data=body,
        headers={"Content-Type": "application/json", "Authorization": "Bearer local"},
        method="POST",
    )
    t0 = time.perf_counter()
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        res = json.loads(resp.read().decode("utf-8"))
    return res, round((time.perf_counter() - t0) * 1000.0, 1)


def read_hw() -> dict[str, Any]:
    if os.name != "nt":
        return {}
    ps = r"""
$os = Get-CimInstance Win32_OperatingSystem
$sp = Get-Process strata-poly -ErrorAction SilentlyContinue | Select-Object -First 1
$vfree = -1; $vused = -1
try {
  $p = ((nvidia-smi --query-gpu=memory.used,memory.free --format=csv,noheader,nounits | Select-Object -First 1).Trim()) -split ','
  if ($p.Count -ge 2) { $vused = [int]$p[0].Trim(); $vfree = [int]$p[1].Trim() }
} catch {}
[PSCustomObject]@{
  free_ram_mb = [math]::Round($os.FreePhysicalMemory / 1024, 1)
  strata_ws_mb = if ($sp) { [math]::Round($sp.WorkingSet64 / 1MB, 1) } else { 0 }
  strata_priv_mb = if ($sp) { [math]::Round($sp.PrivateMemorySize64 / 1MB, 1) } else { 0 }
  vram_used_mb = $vused
  vram_free_mb = $vfree
} | ConvertTo-Json -Compress
"""
    try:
        return json.loads(fx.run_ps(ps, timeout=8.0).strip() or "{}")
    except Exception:
        return {}


def run_once(kvmem_url: str, model: str, run_idx: int, salt_base: str) -> dict[str, Any]:
    owner = f"mb-agent-{salt_base}-{run_idx}"
    sys_prompt = make_8k_system_prompt(f"{salt_base}-{run_idx}")
    hw_samples = [read_hw()]

    def step_call(payload: dict[str, Any]) -> dict[str, Any]:
        _, before = fetch_metrics(kvmem_url)
        seen = {r.get("id") for r in before if r.get("id")}
        res, wall_ms = post_chat(kvmem_url, payload)
        _, after = fetch_metrics(kvmem_url)
        delta = [r for r in after if r.get("id") not in seen]
        rec = delta[-1] if delta else {}
        msg = ((res.get("choices") or [{}])[0].get("message") or {}).get("content") or "OK"
        return {
            "wall_ms": wall_ms,
            "reply": msg,
            "ptok": int(rec.get("prompt_tokens") or 0),
            "reused": int(rec.get("reused") or 0),
            "read": int(rec.get("prompt_read") or 0),
            "out": int(rec.get("output_tokens") or 0),
            "pm_ms": round(float(rec.get("prompt_ms") or 0.0), 1),
            "pf_ms": round(float(rec.get("prefill_compute_ms") or 0.0), 1),
            "dec_ms": round(float(rec.get("decode_ms") or 0.0), 1),
            "tok_s": round(float(rec.get("decode_tok_s") or 0.0), 1),
            "kvm_ms": round(float(rec.get("kvmem_ms") or 0.0), 1),
            "kvr_ms": round(float(rec.get("kvmem_restore_ms") or 0.0), 1),
            "kvc_ms": round(float(rec.get("kvmem_checkpoint_ms") or 0.0), 1),
            "hit": round(float(rec.get("hit_rate") or 0.0) * 100.0, 1),
            "src": rec.get("cache_source"),
            "path": rec.get("restore_path"),
            "err": rec.get("finish") == "error",
        }

    # M1: Cold 8K prefill
    msgs: list[dict[str, Any]] = [
        {"role": "system", "content": sys_prompt},
        {"role": "user", "content": "Initialize desktop assistant session and confirm ready in one short sentence."},
    ]
    m1 = step_call({
        "model": model, "stream": False, "temperature": 0, "max_tokens": 32,
        "prompt_cache_key": owner, "chat_template_kwargs": {"enable_thinking": False},
        "messages": msgs,
    })
    msgs.append({"role": "assistant", "content": m1["reply"]})

    # M2: 5 sequential warm text turns (+~160 tok each)
    m2_steps = []
    for k in range(5):
        obs = f"Step {k+1} UIA observation: " + " ".join(f"btn_{k}_{j}(x={j*40},y={k*30})" for j in range(28))
        msgs.append({"role": "user", "content": obs + "\nReturn a concise JSON action plan with 40 words."})
        r = step_call({
            "model": model, "stream": False, "temperature": 0, "max_tokens": 64,
            "prompt_cache_key": owner, "chat_template_kwargs": {"enable_thinking": False},
            "messages": msgs,
        })
        msgs.append({"role": "assistant", "content": r["reply"]})
        m2_steps.append(r)

    hw_samples.append(read_hw())

    # M3: 6 sequential 1024x576 vision turns (growing context 9K -> 15K)
    m3_steps = []
    for k in range(6):
        img = make_synthetic_ui_png_data_url(1024, 576, seed=run_idx * 20 + k + 1)
        msgs.append({
            "role": "user",
            "content": [
                {"type": "text", "text": f"Visual step {k+1}: inspect the screenshot and output a short next action in 50 words."},
                {"type": "image_url", "image_url": {"url": img}},
            ],
        })
        r = step_call({
            "model": model, "stream": False, "temperature": 0, "max_tokens": 72,
            "prompt_cache_key": owner, "chat_template_kwargs": {"enable_thinking": False},
            "messages": msgs,
        })
        msgs.append({"role": "assistant", "content": r["reply"]})
        m3_steps.append(r)

    hw_samples.append(read_hw())

    # M4: Interleaved strata_checkpoint=false 520px refine call + immediate continuation
    crop_img = make_synthetic_ui_png_data_url(520, 520, seed=run_idx * 20 + 99)
    m4_refine = step_call({
        "model": model, "stream": False, "temperature": 0, "max_tokens": 48,
        "prompt_cache_key": "dive-vision",
        "strata_checkpoint": False,
        "chat_template_kwargs": {"enable_thinking": False},
        "messages": [
            {"role": "system", "content": "Locate the highlighted button and return JSON {\"point\":[x,y]}."},
            {"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": crop_img}},
                {"type": "text", "text": "Target: blue highlighted box"},
            ]},
        ],
    })
    msgs.append({"role": "user", "content": "Refinement complete. Now confirm final step in 30 words."})
    m4_resume = step_call({
        "model": model, "stream": False, "temperature": 0, "max_tokens": 48,
        "prompt_cache_key": owner, "chat_template_kwargs": {"enable_thinking": False},
        "messages": msgs,
    })
    hw_samples.append(read_hw())

    return {
        "run_idx": run_idx,
        "m1_cold_8k": m1,
        "m2_text": m2_steps,
        "m3_vision": m3_steps,
        "m4_refine": m4_refine,
        "m4_resume": m4_resume,
        "hw_samples": [h for h in hw_samples if h],
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="Deterministic KVMem micro-benchmark")
    ap.add_argument("--kvmem-url", default="http://127.0.0.1:18200")
    ap.add_argument("--model", default="qwen4-35b-a3b")
    ap.add_argument("--repeats", type=int, default=3)
    ap.add_argument("--label", default="baseline-v0")
    args = ap.parse_args()

    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    eng, _ = fetch_metrics(args.kvmem_url)
    salt = str(int(time.time()))
    runs = []
    print(f"=== kvmem_microbench [{args.label}] repeats={args.repeats} experts={eng.get('expert_slots')} ctx={eng.get('context')} host_mib={eng.get('kvmem_host_mib')} ===")
    for i in range(args.repeats):
        r = run_once(args.kvmem_url, args.model, i, salt)
        runs.append(r)
        vis_pf = statistics.median(x["pf_ms"] for x in r["m3_vision"])
        vis_tok = statistics.median(x["tok_s"] for x in r["m3_vision"] if x["tok_s"] > 0)
        vis_hit = statistics.mean(x["hit"] for x in r["m3_vision"])
        vis_kvm = statistics.median(x["kvm_ms"] for x in r["m3_vision"])
        print(
            f"  Run {i+1}: cold8k={r['m1_cold_8k']['pm_ms']:.0f}ms | "
            f"vis_pf_med={vis_pf:.0f}ms vis_dec_med={vis_tok:.1f}tok/s vis_kvm_med={vis_kvm:.1f}ms vis_hit={vis_hit:.1f}% | "
            f"refine={r['m4_refine']['pm_ms']:.0f}ms(kvc={r['m4_refine']['kvc_ms']:.1f}) resume_path={r['m4_resume']['path']}(kvr={r['m4_resume']['kvr_ms']:.1f}ms)"
        )

    all_m1 = [r["m1_cold_8k"]["pm_ms"] for r in runs]
    all_m2_pm = [s["pm_ms"] for r in runs for s in r["m2_text"]]
    all_m2_tok = [s["tok_s"] for r in runs for s in r["m2_text"] if s["tok_s"] > 0]
    all_m3_wall = [s["wall_ms"] for r in runs for s in r["m3_vision"]]
    all_m3_pf = [s["pf_ms"] for r in runs for s in r["m3_vision"]]
    all_m3_dec = [s["dec_ms"] for r in runs for s in r["m3_vision"]]
    all_m3_tok = [s["tok_s"] for r in runs for s in r["m3_vision"] if s["tok_s"] > 0]
    all_m3_kvm = [s["kvm_ms"] for r in runs for s in r["m3_vision"]]
    all_m3_kvr = [s["kvr_ms"] for r in runs for s in r["m3_vision"]]
    all_m3_kvc = [s["kvc_ms"] for r in runs for s in r["m3_vision"]]
    all_m3_hit = [s["hit"] for r in runs for s in r["m3_vision"]]
    all_m3_reuse = [s["reused"] / max(1, s["ptok"]) * 100.0 for r in runs for s in r["m3_vision"]]
    all_m4_ref = [r["m4_refine"]["wall_ms"] for r in runs]
    all_m4_kvc = [r["m4_refine"]["kvc_ms"] for r in runs]
    all_m4_res_kvr = [r["m4_resume"]["kvr_ms"] for r in runs]
    all_hw = [h for r in runs for h in r["hw_samples"]]
    eng_after, _ = fetch_metrics(args.kvmem_url)

    summary = {
        "label": args.label,
        "repeats": args.repeats,
        "m1_cold8k_pm_med_ms": round(statistics.median(all_m1), 1),
        "m2_text_pm_med_ms": round(statistics.median(all_m2_pm), 1),
        "m2_text_tok_s_med": round(statistics.median(all_m2_tok), 1) if all_m2_tok else 0.0,
        "m3_vis_wall_med_ms": round(statistics.median(all_m3_wall), 1),
        "m3_vis_pf_med_ms": round(statistics.median(all_m3_pf), 1),
        "m3_vis_dec_med_ms": round(statistics.median(all_m3_dec), 1),
        "m3_vis_tok_s_med": round(statistics.median(all_m3_tok), 1) if all_m3_tok else 0.0,
        "m3_vis_kvm_med_ms": round(statistics.median(all_m3_kvm), 1),
        "m3_vis_kvr_med_ms": round(statistics.median(all_m3_kvr), 1),
        "m3_vis_kvc_med_ms": round(statistics.median(all_m3_kvc), 1),
        "m3_vis_hit_mean_pct": round(statistics.mean(all_m3_hit), 1),
        "m3_vis_reuse_mean_pct": round(statistics.mean(all_m3_reuse), 1),
        "m4_refine_wall_med_ms": round(statistics.median(all_m4_ref), 1),
        "m4_refine_kvc_med_ms": round(statistics.median(all_m4_kvc), 1),
        "m4_resume_kvr_med_ms": round(statistics.median(all_m4_res_kvr), 1),
        "m4_resume_paths": [r["m4_resume"]["path"] for r in runs],
        "min_free_ram_mb": min((h["free_ram_mb"] for h in all_hw if "free_ram_mb" in h), default=-1),
        "min_free_vram_mb": min((h["vram_free_mb"] for h in all_hw if int(h.get("vram_free_mb", -1)) >= 0), default=-1),
        "max_strata_ws_mb": max((h["strata_ws_mb"] for h in all_hw if "strata_ws_mb" in h), default=-1),
        "max_strata_priv_mb": max((h["strata_priv_mb"] for h in all_hw if "strata_priv_mb" in h), default=-1),
        "expert_slots_after": eng_after.get("expert_slots"),
        "expert_slots_full": (eng_after.get("vram") or {}).get("expert_slots_full"),
        "errors": sum(1 for r in runs for s in ([r["m1_cold_8k"], *r["m2_text"], *r["m3_vision"], r["m4_refine"], r["m4_resume"]]) if s["err"]),
    }
    out_path = RESULTS_DIR / f"kvmem-microbench-{args.label}.json"
    out_path.write_text(json.dumps({"engine_before": eng, "engine_after": eng_after, "summary": summary, "runs": runs}, indent=2), encoding="utf-8")
    print("=== MICROBENCH SUMMARY ===")
    print(json.dumps(summary, indent=2))
    print(f"Saved to {out_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
