"""Shared infrastructure for KV-Dive Computer Use benchmark suites."""
from .desktop import (
    audit_orphans,
    close_windows_matching,
    ensure_x11_env,
    kill_proc,
    launch_firefox,
    wait_for_window,
)
from .eval_client import (
    EvalServerClient,
    KvMemMetricsSampler,
    ResourceSampler,
    default_kvdive_bin,
)
from .scorecard import (
    build_scorecard,
    compare_scorecards,
    format_scorecard_markdown,
    normalize_suite_report,
)
from .stats import (
    exact_mcnemar_from_maps,
    exact_mcnemar_p,
    median_or_zero,
    percentile,
    wilson_ci95,
)

__all__ = [
    "EvalServerClient",
    "KvMemMetricsSampler",
    "ResourceSampler",
    "audit_orphans",
    "build_scorecard",
    "close_windows_matching",
    "compare_scorecards",
    "default_kvdive_bin",
    "ensure_x11_env",
    "exact_mcnemar_from_maps",
    "exact_mcnemar_p",
    "format_scorecard_markdown",
    "kill_proc",
    "launch_firefox",
    "median_or_zero",
    "normalize_suite_report",
    "percentile",
    "wait_for_window",
    "wilson_ci95",
]
