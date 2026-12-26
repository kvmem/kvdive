"""Statistical utilities for KV-Dive benchmarks (Wilson 95% CI, exact McNemar)."""
from __future__ import annotations

import math
import statistics
from typing import Iterable, Mapping


def wilson_ci95(passed: int, total: int) -> list[float]:
    """Return 95% Wilson score confidence interval in percentage points [lo, hi]."""
    if total <= 0:
        return [0.0, 0.0]
    z = 1.959963984540054
    p = passed / total
    denom = 1.0 + z * z / total
    center = (p + z * z / (2.0 * total)) / denom
    half = (z * math.sqrt((p * (1.0 - p) + z * z / (4.0 * total)) / total)) / denom
    return [
        round(max(0.0, center - half) * 100.0, 1),
        round(min(1.0, center + half) * 100.0, 1),
    ]


def exact_mcnemar_p(b_only_base: int, c_only_cand: int) -> float:
    """Two-sided exact binomial McNemar p-value for discordant pairs (b, c)."""
    n = b_only_base + c_only_cand
    if n <= 0:
        return 1.0
    k = min(b_only_base, c_only_cand)
    tail = sum(math.comb(n, i) for i in range(0, k + 1)) / (2.0 ** n)
    return round(min(1.0, 2.0 * tail), 4)


def exact_mcnemar_from_maps(
    base_pass: Mapping[str, bool], cand_pass: Mapping[str, bool]
) -> dict[str, int | float]:
    """Compute paired McNemar stats over task IDs present in both runs."""
    matched = [tid for tid in base_pass if tid in cand_pass]
    both_pass = sum(1 for t in matched if base_pass[t] and cand_pass[t])
    both_fail = sum(1 for t in matched if not base_pass[t] and not cand_pass[t])
    b_only_base = sum(1 for t in matched if base_pass[t] and not cand_pass[t])
    c_only_cand = sum(1 for t in matched if not base_pass[t] and cand_pass[t])
    return {
        "n_matched": len(matched),
        "both_pass": both_pass,
        "both_fail": both_fail,
        "b_only_base": b_only_base,
        "c_only_cand": c_only_cand,
        "p_value": exact_mcnemar_p(b_only_base, c_only_cand),
    }


def median_or_zero(values: Iterable[float]) -> float:
    nums = [float(v) for v in values]
    return float(statistics.median(nums)) if nums else 0.0


def percentile(values: Iterable[float], pct: float) -> float:
    nums = sorted(float(v) for v in values)
    if not nums:
        return 0.0
    idx = min(len(nums) - 1, max(0, int(round((pct / 100.0) * (len(nums) - 1)))))
    return nums[idx]
