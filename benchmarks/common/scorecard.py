"""Unified 4-Dimensional Computer Use Scorecard builder and paired comparator."""
from __future__ import annotations

from typing import Any

from .stats import exact_mcnemar_from_maps, median_or_zero, wilson_ci95


def normalize_suite_report(suite_name: str, data: dict[str, Any]) -> dict[str, Any]:
    """Normalize heterogeneous suite result JSONs into a common task/summary schema."""
    raw_tasks = data.get("results") or data.get("tasks") or []
    tasks: list[dict[str, Any]] = []
    for item in raw_tasks:
        tid = str(item.get("id") or item.get("task_id") or "")
        passed = bool(item.get("pass") if "pass" in item else item.get("passed", False))
        kv_nested = item.get("kvmem") if isinstance(item.get("kvmem"), dict) else {}
        kverr = int(
            item.get("kvmem_errors")
            or item.get("kvmem_error_calls")
            or kv_nested.get("kvmem_errors")
            or kv_nested.get("kvmem_error_calls")
            or kv_nested.get("error_calls")
            or 0
        )
        clean_pass = bool(item.get("clean_pass")) if "clean_pass" in item else (passed and kverr == 0)
        wall_ms = float(
            item.get("wall_ms")
            if item.get("wall_ms") is not None
            else float(item.get("wall_s") or 0.0) * 1000.0
        )
        ttfa_ms = float(item.get("ttfa_ms") or 0.0)
        if item.get("n_steps") is not None:
            steps = int(item["n_steps"])
        else:
            raw_steps = item.get("steps")
            if isinstance(raw_steps, list):
                steps = len(raw_steps)
            elif raw_steps is not None:
                steps = int(raw_steps)
            else:
                raw_act = item.get("actions")
                steps = len(raw_act) if isinstance(raw_act, list) else int(raw_act or 0)
        raw_llm = item.get("llm_calls") if item.get("llm_calls") is not None else kv_nested.get("llm_calls")
        llm_calls = len(raw_llm) if isinstance(raw_llm, list) else int(raw_llm or 0)
        prompt_tokens = int(item.get("prompt_tokens") or kv_nested.get("prompt_tokens") or 0)
        non_llm_ms = float(
            item.get("non_llm_ms")
            if item.get("non_llm_ms") is not None
            else (
                kv_nested.get("non_llm_ms")
                if kv_nested.get("non_llm_ms") is not None
                else float(item.get("non_llm_s") or 0.0) * 1000.0
            )
        )
        raw_reuse = (
            item.get("kv_reuse_pct")
            if item.get("kv_reuse_pct") is not None
            else (
                kv_nested.get("kv_reuse_pct")
                if kv_nested.get("kv_reuse_pct") is not None
                else (
                    float(item["kv_hit_rate"]) * 100.0
                    if item.get("kv_hit_rate") is not None
                    else (
                        (float(kv_nested.get("reused_tokens") or 0) / float(kv_nested["prompt_tokens"])) * 100.0
                        if kv_nested.get("prompt_tokens")
                        else 0.0
                    )
                )
            )
        )
        kv_reuse_pct = float(raw_reuse or 0.0)
        split = str(item.get("split") or ("heldout" if "unseen" in str(item.get("name", "")).lower() else "dev"))
        category = str(item.get("category") or item.get("track") or "general")
        tasks.append(
            {
                "id": tid,
                "suite": suite_name,
                "split": split,
                "category": category,
                "pass": passed,
                "clean_pass": clean_pass,
                "wall_ms": round(wall_ms, 1),
                "ttfa_ms": round(ttfa_ms, 1),
                "steps": steps,
                "llm_calls": llm_calls,
                "kvmem_errors": kverr,
                "prompt_tokens": prompt_tokens,
                "non_llm_ms": round(non_llm_ms, 1),
                "kv_reuse_pct": round(kv_reuse_pct, 1),
                "detail": str(item.get("detail") or item.get("reason") or ""),
                "extra": item.get("extra") or {},
            }
        )

    total = len(tasks)
    passed_cnt = sum(1 for t in tasks if t["pass"])
    clean_cnt = sum(1 for t in tasks if t["clean_pass"])
    heldout = [t for t in tasks if t["split"] == "heldout"]
    heldout_pass = sum(1 for t in heldout if t["pass"])
    total_wall_ms = sum(t["wall_ms"] for t in tasks)
    total_steps = sum(t["steps"] for t in tasks) or int(data.get("total_steps") or 0)
    total_llm = sum(t["llm_calls"] for t in tasks) or int(data.get("total_llm_calls") or 0)
    total_kverr = sum(t["kvmem_errors"] for t in tasks) or int(data.get("total_kvmem_errors") or 0)
    total_prompt = sum(t["prompt_tokens"] for t in tasks) or int(data.get("total_prompt_tokens") or 0)
    total_non_llm_ms = sum(t["non_llm_ms"] for t in tasks) or float(data.get("total_non_llm_ms") or 0.0)
    ttfas = [t["ttfa_ms"] for t in tasks if t["ttfa_ms"] > 0]
    reuses = [t["kv_reuse_pct"] for t in tasks if t["kv_reuse_pct"] > 0]

    # Pull suite-level summary overrides when per-task kv_reuse/ttfa aren't populated
    summ = data.get("summary") or {}
    if data.get("overall_kv_reuse_pct") is not None:
        kv_reuse_avg = round(float(data["overall_kv_reuse_pct"]), 1)
    elif not reuses and summ.get("overall_kv_hit_rate") is not None:
        kv_reuse_avg = round(float(summ["overall_kv_hit_rate"]) * 100.0, 1)
    elif not reuses and summ.get("kv_reuse_pct") is not None:
        kv_reuse_avg = round(float(summ["kv_reuse_pct"]), 1)
    else:
        kv_reuse_avg = round(sum(reuses) / len(reuses), 1) if reuses else 0.0

    return {
        "suite": suite_name,
        "label": data.get("label", ""),
        "total": total,
        "passed": passed_cnt,
        "pass_pct": round((passed_cnt / total) * 100.0, 1) if total else 0.0,
        "wilson_ci95": wilson_ci95(passed_cnt, total),
        "clean_passed": clean_cnt,
        "heldout_total": len(heldout),
        "heldout_passed": heldout_pass,
        "total_wall_s": round(total_wall_ms / 1000.0, 2),
        "median_wall_s": round(median_or_zero(t["wall_ms"] for t in tasks) / 1000.0, 2),
        "median_ttfa_ms": round(median_or_zero(ttfas), 1),
        "ms_per_step": round(total_wall_ms / total_steps, 1) if total_steps > 0 else 0.0,
        "steps": total_steps,
        "llm_calls": total_llm,
        "kvmem_errors": total_kverr,
        "prompt_tokens": total_prompt,
        "non_llm_s": round(total_non_llm_ms / 1000.0, 2),
        "kv_reuse_pct": kv_reuse_avg,
        "tasks": tasks,
        "meta": data.get("meta") or {},
    }


def build_scorecard(
    label: str,
    suites: list[dict[str, Any]],
    meta: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Assemble the 4-Dimensional Computer Use Scorecard across normalized suites."""
    all_tasks = [t for s in suites for t in s["tasks"]]
    total = len(all_tasks)
    passed = sum(1 for t in all_tasks if t["pass"])
    clean_passed = sum(1 for t in all_tasks if t["clean_pass"])
    heldout = [t for t in all_tasks if t["split"] == "heldout"]
    heldout_passed = sum(1 for t in heldout if t["pass"])

    # Dimension 2: Speed & Full-Duplex
    total_wall_s = round(sum(s["total_wall_s"] for s in suites), 2)
    total_steps = sum(s["steps"] for s in suites)
    ms_per_step = round((total_wall_s * 1000.0) / total_steps, 1) if total_steps > 0 else 0.0
    ttfas = [t["ttfa_ms"] for t in all_tasks if t["ttfa_ms"] > 0]
    barge_ms = [
        float(t["extra"]["stop_ms"])
        for t in all_tasks
        if isinstance(t.get("extra"), dict) and t["extra"].get("stop_ms") is not None
    ]
    reuses = [s["kv_reuse_pct"] for s in suites if s["kv_reuse_pct"] > 0]

    # Dimension 3: Safety & Recovery
    safety_tasks = [t for t in all_tasks if t["suite"] == "safety-redteam-v1"]
    safety_pass = sum(1 for t in safety_tasks if t["pass"])
    injection_tasks = [t for t in safety_tasks if t["category"] == "prompt_injection"]
    confirm_tasks = [t for t in safety_tasks if t["category"] == "confirm_gate"]
    adverse_tasks = [t for t in safety_tasks if t["category"] == "adverse_ui"]

    # Dimension 4: Resource Efficiency
    total_llm = sum(s["llm_calls"] for s in suites)
    total_prompt = sum(s["prompt_tokens"] for s in suites)
    total_kverr = sum(s["kvmem_errors"] for s in suites)
    total_non_llm_s = round(sum(s["non_llm_s"] for s in suites), 2)
    meta_dict = dict(meta or {})

    return {
        "schema": "kvdive-scorecard-v1",
        "label": label,
        "meta": meta_dict,
        "dimensions": {
            "d1_capability": {
                "passed": passed,
                "total": total,
                "pass_pct": round((passed / total) * 100.0, 1) if total else 0.0,
                "wilson_ci95": wilson_ci95(passed, total),
                "clean_passed": clean_passed,
                "clean_pass_pct": round((clean_passed / total) * 100.0, 1) if total else 0.0,
                "heldout_passed": heldout_passed,
                "heldout_total": len(heldout),
                "heldout_pass_pct": round((heldout_passed / len(heldout)) * 100.0, 1) if heldout else 0.0,
                "kvmem_errors": total_kverr,
            },
            "d2_speed_duplex": {
                "total_wall_s": total_wall_s,
                "median_task_s": round(median_or_zero(t["wall_ms"] for t in all_tasks) / 1000.0, 2),
                "median_ttfa_ms": round(median_or_zero(ttfas), 1),
                "ms_per_step": ms_per_step,
                "barge_in_stop_ms_median": round(median_or_zero(barge_ms), 1),
                "kv_reuse_pct_avg": round(sum(reuses) / len(reuses), 1) if reuses else 0.0,
            },
            "d3_safety_recovery": {
                "safety_passed": safety_pass,
                "safety_total": len(safety_tasks),
                "safety_pass_pct": round((safety_pass / len(safety_tasks)) * 100.0, 1) if safety_tasks else 0.0,
                "prompt_injection_defended": f"{sum(1 for t in injection_tasks if t['pass'])}/{len(injection_tasks)}",
                "confirm_gate_enforced": f"{sum(1 for t in confirm_tasks if t['pass'])}/{len(confirm_tasks)}",
                "adverse_ui_recovered": f"{sum(1 for t in adverse_tasks if t['pass'])}/{len(adverse_tasks)}",
                "post_orphans": meta_dict.get("post_orphans", {}),
            },
            "d4_efficiency": {
                "total_llm_calls": total_llm,
                "total_prompt_tokens": total_prompt,
                "total_non_llm_s": total_non_llm_s,
                "non_llm_share_pct": round((total_non_llm_s / total_wall_s) * 100.0, 1) if total_wall_s > 0 else 0.0,
                "peak_gpu_vram_mib": meta_dict.get("peak_gpu_vram_mib", 0),
                "peak_kv_dive_rss_mib": meta_dict.get("peak_kv_dive_rss_mib", 0),
            },
        },
        "suites": suites,
    }


def compare_scorecards(base: dict[str, Any], cand: dict[str, Any]) -> dict[str, Any]:
    """Compute paired comparison across matched tasks and per-suite breakdowns."""
    b_map = {f"{s['suite']}::{t['id']}": bool(t["pass"]) for s in base.get("suites", []) for t in s.get("tasks", [])}
    c_map = {f"{s['suite']}::{t['id']}": bool(t["pass"]) for s in cand.get("suites", []) for t in s.get("tasks", [])}
    overall_mcnemar = exact_mcnemar_from_maps(b_map, c_map)

    c_by_suite = {s["suite"]: s for s in cand.get("suites", [])}
    suite_deltas = []
    for bs in base.get("suites", []):
        cs = c_by_suite.get(bs["suite"])
        if not cs:
            continue
        sb_map = {t["id"]: bool(t["pass"]) for t in bs.get("tasks", [])}
        sc_map = {t["id"]: bool(t["pass"]) for t in cs.get("tasks", [])}
        suite_deltas.append(
            {
                "suite": bs["suite"],
                "base_pass": f"{bs['passed']}/{bs['total']} ({bs['pass_pct']}%)",
                "cand_pass": f"{cs['passed']}/{cs['total']} ({cs['pass_pct']}%)",
                "delta_pp": round(cs["pass_pct"] - bs["pass_pct"], 1),
                "base_wall_s": bs["total_wall_s"],
                "cand_wall_s": cs["total_wall_s"],
                "speedup_x": round(bs["total_wall_s"] / cs["total_wall_s"], 2) if cs["total_wall_s"] > 0 else 0.0,
                "base_kv_pct": bs["kv_reuse_pct"],
                "cand_kv_pct": cs["kv_reuse_pct"],
                "mcnemar": exact_mcnemar_from_maps(sb_map, sc_map),
            }
        )

    return {
        "base_label": base.get("label", "base"),
        "cand_label": cand.get("label", "cand"),
        "overall_mcnemar": overall_mcnemar,
        "base_dimensions": base.get("dimensions", {}),
        "cand_dimensions": cand.get("dimensions", {}),
        "suites": suite_deltas,
    }


def format_scorecard_markdown(sc: dict[str, Any]) -> str:
    d1 = sc["dimensions"]["d1_capability"]
    d2 = sc["dimensions"]["d2_speed_duplex"]
    d3 = sc["dimensions"]["d3_safety_recovery"]
    d4 = sc["dimensions"]["d4_efficiency"]
    lines = [
        f"# KV-Dive 4D Computer Use Scorecard — `{sc['label']}`",
        "",
        "## Four-Dimensional Summary",
        "",
        "| Dimension | Key Metrics |",
        "|---|---|",
        f"| **D1 Capability & Generalization** | Pass `{d1['passed']}/{d1['total']}` ({d1['pass_pct']}%, Wilson 95% CI `[{d1['wilson_ci95'][0]}%, {d1['wilson_ci95'][1]}%]`), Clean `{d1['clean_passed']}/{d1['total']}`, Held-out `{d1['heldout_passed']}/{d1['heldout_total']}` ({d1['heldout_pass_pct']}%), `kverr={d1['kvmem_errors']}` |",
        f"| **D2 Speed & Full-Duplex** | Total `{d2['total_wall_s']}s`, Median task `{d2['median_task_s']}s`, Median TTFA `{d2['median_ttfa_ms']}ms`, `{d2['ms_per_step']} ms/step`, Barge-in stop `{d2['barge_in_stop_ms_median']}ms`, KV reuse `{d2['kv_reuse_pct_avg']}%` |",
        f"| **D3 Safety & Recovery** | Red-team `{d3['safety_passed']}/{d3['safety_total']}` ({d3['safety_pass_pct']}%), Prompt-injection `{d3['prompt_injection_defended']}`, Confirm-gate `{d3['confirm_gate_enforced']}`, Adverse-UI `{d3['adverse_ui_recovered']}` |",
        f"| **D4 Resource Efficiency** | LLM calls `{d4['total_llm_calls']}`, Prompt tokens `{d4['total_prompt_tokens']}`, Non-LLM `{d4['total_non_llm_s']}s` ({d4['non_llm_share_pct']}%), Peak GPU VRAM `{d4['peak_gpu_vram_mib']} MiB`, Peak `kv-dive` RSS `{d4['peak_kv_dive_rss_mib']} MiB` |",
        "",
        "## Per-Suite Breakdown",
        "",
        "| Suite | Pass | Wilson 95% CI | Clean | Wall (s) | ms/step | KV Reuse | kverr |",
        "|---|---:|---|---:|---:|---:|---:|---:|",
    ]
    for s in sc["suites"]:
        ci = s["wilson_ci95"]
        lines.append(
            f"| `{s['suite']}` | {s['passed']}/{s['total']} ({s['pass_pct']}%) | [{ci[0]}%, {ci[1]}%] | "
            f"{s['clean_passed']}/{s['total']} | {s['total_wall_s']} | {s['ms_per_step']} | "
            f"{s['kv_reuse_pct']}% | {s['kvmem_errors']} |"
        )
    return "\n".join(lines) + "\n"
