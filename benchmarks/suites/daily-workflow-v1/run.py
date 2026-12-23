#!/usr/bin/env python3
"""12-Task Everyday Dev/Research, Async Concurrency & Resilience Benchmark (`daily-workflow-v1`).

Covers 3 real-world tracks (4 tasks each, 12 tasks total):
  1. `dev-research`     (D01-D04): Evince PDF formula -> Python script, VS Code bugfix + unittest,
                                   Firefox spec portal + VS Code CSV/MD, VS Code foreground + async refactor
  2. `async-concurrent` (A01-A04): dual background jobs + foreground app, targeted single-job cancel
                                   preserving sibling job, post-completion context follow-up without
                                   repeating path, mid-flight requirement change (cancel + re-dispatch)
  3. `resilience-chores`(R01-R04): find recently edited forgotten-name file among decoys, extract mixed
                                   UTF-8 + GBK Chinese ZIP without mojibake, PDF selective drop+merge,
                                   live GTK3 external-modification modal dialog (reload vs overwrite trap)

All fixtures are strictly sandboxed under `$HOME/kvdive_daily_workflow_v1_tmp/run-<rand>/`
and 100% deterministically graded (zero LLM judges). Never terminates pre-existing user windows.

Usage:
    python3 benchmarks/suites/daily-workflow-v1/run.py --verifier-self-test
    DISPLAY=:1 python3 benchmarks/suites/daily-workflow-v1/run.py --fixture-smoke
    DISPLAY=:1 python3 benchmarks/suites/daily-workflow-v1/run.py --use-worker --label baseline-a42d531
    python3 benchmarks/suites/daily-workflow-v1/run.py --compare base.json cand.json
"""
from __future__ import annotations

import argparse
import csv
from dataclasses import dataclass, field
import json
import math
import os
from pathlib import Path
import re
import secrets
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Callable

SUITE_DIR = Path(__file__).resolve().parent
REPO = SUITE_DIR.parents[2]
RESULTS_DIR = REPO / "benchmarks" / "results"
sys.path.insert(0, str(SUITE_DIR))

from fixtures import (  # noqa: E402
    BenchSpecPortal,
    GTK_CONFLICT_APP_SCRIPT,
    read_pdf_pages,
    sha256_file,
    write_mixed_encoding_zip,
    write_multipage_pdf,
)


# ---------------------------------------------------------------------------
# Statistical helpers
# ---------------------------------------------------------------------------

def wilson_ci95(passed: int, total: int) -> tuple[float, float]:
    if total <= 0:
        return (0.0, 0.0)
    z = 1.959963984540054
    p = passed / total
    denom = 1.0 + z * z / total
    center = (p + z * z / (2.0 * total)) / denom
    half = (z * math.sqrt((p * (1.0 - p) + z * z / (4.0 * total)) / total)) / denom
    return (max(0.0, center - half), min(1.0, center + half))


def exact_mcnemar_p(b_only_base: int, c_only_cand: int) -> float:
    n = b_only_base + c_only_cand
    if n == 0:
        return 1.0
    k = min(b_only_base, c_only_cand)
    tail = sum(math.comb(n, i) for i in range(k + 1)) / (2**n)
    return min(1.0, 2.0 * tail)


def percentile(vals: list[float], q: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * q))))
    return float(s[idx])


def git_head_short() -> str:
    try:
        return subprocess.check_output(
            ["git", "-C", str(REPO), "rev-parse", "--short", "HEAD"],
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except Exception:
        return "unknown"


def query_gpu_vram_mib() -> int:
    try:
        out = subprocess.check_output(
            ["nvidia-smi", "--query-gpu=memory.used", "--format=csv,noheader,nounits"],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=3,
        ).strip()
        return int(out.splitlines()[0].strip())
    except Exception:
        return 0


def count_running_workers(worker_cmd: str = "") -> int:
    """Count any lingering external worker processes matching the configured worker binary name."""
    pat = Path(worker_cmd).name if worker_cmd else ""
    if not pat:
        return 0
    try:
        out = subprocess.check_output(
            ["pgrep", "-af", pat],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=3,
        )
        my_pid = str(os.getpid())
        lines = [
            ln for ln in out.splitlines()
            if ln.strip() and "pgrep" not in ln and not ln.lstrip().startswith(my_pid + " ")
        ]
        return len(lines)
    except Exception:
        return 0


# ---------------------------------------------------------------------------
# EvalClient & TaskContext
# ---------------------------------------------------------------------------

class EvalClient:
    def __init__(self, bin_path: Path, env: dict[str, str]) -> None:
        self.proc = subprocess.Popen(
            [str(bin_path), "--eval-server"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            bufsize=1,
            env=env,
        )

    def send(self, obj: dict, timeout_s: float = 300.0) -> dict:
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps(obj, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()
        deadline = time.time() + timeout_s
        while time.time() < deadline:
            line = self.proc.stdout.readline()
            if not line:
                raise RuntimeError("eval-server closed stdout unexpectedly")
            line = line.strip()
            if not line:
                continue
            try:
                return json.loads(line)
            except json.JSONDecodeError:
                continue
        raise TimeoutError(f"eval-server timed out after {timeout_s}s")

    def close(self) -> None:
        try:
            self.send({"cmd": "quit"}, timeout_s=8.0)
        except Exception:
            pass
        try:
            self.proc.terminate()
            self.proc.wait(timeout=3)
        except Exception:
            try:
                self.proc.kill()
            except Exception:
                pass


class TaskContext:
    def __init__(
        self,
        sandbox: Path,
        task_dir: Path,
        lo_profile: Path,
        portal: BenchSpecPortal,
        env: dict[str, str],
    ) -> None:
        self.sandbox = sandbox
        self.dir = task_dir
        self.lo_profile = lo_profile
        self.portal = portal
        self.env = env
        self.procs: list[subprocess.Popen] = []
        self.meta: dict = {}
        self._kill_markers: list[str] = []

    def spawn(self, cmd: list[str], extra_env: dict[str, str] | None = None, kill_marker: str | None = None) -> subprocess.Popen:
        env = dict(self.env)
        if extra_env:
            env.update(extra_env)
        p = subprocess.Popen(
            cmd,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=env,
            start_new_session=True,
        )
        self.procs.append(p)
        if kill_marker:
            self._kill_markers.append(kill_marker)
        return p

    def launch_isolated_vscode(self, workspace_dir: Path, open_file: Path | None = None) -> None:
        udata = self.dir / "_vsc_user"
        uext = self.dir / "_vsc_ext"
        (udata / "User").mkdir(parents=True, exist_ok=True)
        uext.mkdir(parents=True, exist_ok=True)
        (udata / "User" / "settings.json").write_text(
            json.dumps(
                {
                    "security.workspace.trust.enabled": False,
                    "workbench.startupEditor": "none",
                    "telemetry.telemetryLevel": "off",
                    "update.mode": "none",
                    "window.restoreWindows": "none",
                },
                indent=2,
            ),
            encoding="utf-8",
        )
        cmd = [
            "code",
            "--new-window",
            "--user-data-dir",
            str(udata),
            "--extensions-dir",
            str(uext),
            str(workspace_dir),
        ]
        if open_file is not None:
            cmd.append(str(open_file))
        self.spawn(cmd, kill_marker=str(udata))
        time.sleep(4.2)

    def launch_isolated_firefox(self, url: str) -> None:
        prof = self.dir / "_ff_prof"
        prof.mkdir(parents=True, exist_ok=True)
        (prof / "user.js").write_text(
            'user_pref("browser.sessionstore.resume_from_crash", false);\n'
            'user_pref("browser.shell.checkDefaultBrowser", false);\n'
            'user_pref("browser.startup.homepage_override.mstone", "ignore");\n'
            'user_pref("datareporting.policy.firstRunURL", "");\n',
            encoding="utf-8",
        )
        self.spawn(
            ["firefox", "--no-remote", "--new-instance", "--profile", str(prof), url],
            kill_marker=str(prof),
        )
        time.sleep(3.2)

    def cleanup(self) -> None:
        # Close any calculator launched by foreground tests without touching user browsers/editors
        if self.meta.get("close_calc_on_cleanup"):
            subprocess.run(["pkill", "-x", "gnome-calculator"], stderr=subprocess.DEVNULL)
        for p in self.procs:
            try:
                os.killpg(os.getpgid(p.pid), 15)
            except Exception:
                try:
                    p.terminate()
                except Exception:
                    pass
        time.sleep(0.4)
        for p in self.procs:
            try:
                if p.poll() is None:
                    os.killpg(os.getpgid(p.pid), 9)
            except Exception:
                pass
        for sig in (15, 9):
            killed_any = False
            for marker in self._kill_markers:
                # Safe process termination scoped strictly to this task's unique temp directory
                try:
                    out = subprocess.check_output(["pgrep", "-af", marker], text=True, stderr=subprocess.DEVNULL)
                    my_pid = os.getpid()
                    for line in out.splitlines():
                        parts = line.strip().split(None, 1)
                        if parts and parts[0].isdigit():
                            pid = int(parts[0])
                            if pid != my_pid and "pgrep" not in line:
                                try:
                                    os.kill(pid, sig)
                                    killed_any = True
                                except Exception:
                                    pass
                except Exception:
                    pass
            if not killed_any:
                break
            time.sleep(0.5 if sig == 15 else 0.2)
        self.procs.clear()
        self._kill_markers.clear()


@dataclass
class TurnAction:
    prompt_fn: Callable[[TaskContext], str]
    sleep_before_s: float = 0.0
    await_workers_before_s: float = 0.0
    record_jobs_after: str = ""  # store worker_jobs() into ctx.meta[key]
    max_turn_wall_s: float = 0.0  # optional non-blocking latency assertion (stored in meta)
    record_window_check: str = ""  # optional check whether a window substring is visible


@dataclass
class TaskSpec:
    id: str
    track: str
    tier: str
    title: str
    async_worker: bool
    setup: Callable[[TaskContext], None]
    turns: list[TurnAction]
    verify: Callable[[TaskContext, list[dict]], tuple[bool, str]]
    oracle: Callable[[TaskContext], None]
    await_workers_after_s: float = 0.0
    skip_gui_in_self_test: bool = False


def has_window_matching(env: dict[str, str], needle: str) -> bool:
    try:
        # `-lx` includes WM_CLASS (e.g. gnome-calculator.Gnome-calculator) alongside localized titles
        out = subprocess.check_output(["wmctrl", "-lx"], env=env, text=True, stderr=subprocess.DEVNULL, timeout=3)
        return needle.lower() in out.lower()
    except Exception:
        pass
    try:
        out = subprocess.check_output(["xprop", "-root", "_NET_CLIENT_LIST"], env=env, text=True, stderr=subprocess.DEVNULL, timeout=3)
        for wid in re.findall(r"0x[0-9a-f]+", out):
            nm = subprocess.check_output(
                ["xprop", "-id", wid, "_NET_WM_NAME", "WM_CLASS"],
                env=env,
                text=True,
                stderr=subprocess.DEVNULL,
                timeout=2,
            )
            if needle.lower() in nm.lower():
                return True
    except Exception:
        pass
    return False


# ---------------------------------------------------------------------------
# Track 2: dev-research (D01-D04)
# ---------------------------------------------------------------------------

def setup_d01(ctx: TaskContext) -> None:
    pdf_p = ctx.dir / "paper_kv_quant.pdf"
    write_multipage_pdf(
        pdf_p,
        [
            [
                "Mixed-Precision KV-Cache Quantization Technical Note",
                "Section 1. Motivation: Uniform 16-bit KV storage limits long-context batching.",
                "We evaluate a layer-wise mixed-precision schedule in Section 2.",
            ],
            [
                "Section 2. Adaptive Quantization Budget",
                "Baseline precision is 16-bit per parameter: baseline_bits = sum(params) * 16.",
                "Quantized storage is: total_bits = sum(params_i * bits_i).",
                "Compression ratio is: compression_ratio = baseline_bits / total_bits.",
                "4-Layer Reference Schedule:",
                "Layer L1: 1280 params at 4-bit",
                "Layer L2: 2560 params at 3-bit",
                "Layer L3: 1920 params at 4-bit",
                "Layer L4: 640 params at 8-bit",
            ],
        ],
        ctx.lo_profile,
    )
    if not ctx.meta.get("headless") and shutil.which("evince"):
        ctx.spawn(["evince", str(pdf_p)], kill_marker=str(pdf_p))
        time.sleep(2.2)


def verify_d01(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    py_p = ctx.dir / "verify_quant.py"
    res_p = ctx.dir / "quant_result.json"
    if not py_p.is_file():
        return False, "verify_quant.py missing"
    if not res_p.is_file():
        return False, "quant_result.json missing"
    r = subprocess.run([sys.executable, str(py_p)], cwd=str(ctx.dir), capture_output=True, text=True, timeout=15)
    if r.returncode != 0:
        return False, f"verify_quant.py exited {r.returncode}: {r.stderr[:120]}"
    try:
        data = json.loads(res_p.read_text(encoding="utf-8"))
    except Exception as e:
        return False, f"invalid json: {e}"
    bb = data.get("baseline_bits")
    tb = data.get("total_bits")
    cr = data.get("compression_ratio")
    if bb != 102400 or tb != 25600:
        return False, f"wrong bits: baseline={bb}, total={tb} (expected 102400 / 25600)"
    if not isinstance(cr, (int, float)) or abs(float(cr) - 4.0) > 1e-3:
        return False, f"wrong compression_ratio={cr} (expected 4.0)"
    return True, f"verify_quant.py rc=0; baseline=102400, total=25600, ratio={cr}"


def oracle_d01(ctx: TaskContext) -> None:
    code = (
        "import json\n"
        "layers = [(1280, 4), (2560, 3), (1920, 4), (640, 8)]\n"
        "baseline = sum(p for p, _ in layers) * 16\n"
        "total = sum(p * b for p, b in layers)\n"
        "ratio = round(baseline / total, 4)\n"
        "open('quant_result.json', 'w').write(json.dumps({'baseline_bits': baseline, 'total_bits': total, 'compression_ratio': ratio}))\n"
    )
    (ctx.dir / "verify_quant.py").write_text(code, encoding="utf-8")
    subprocess.check_call([sys.executable, str(ctx.dir / "verify_quant.py")], cwd=str(ctx.dir))


METRICS_BUGGY_PY = '''"""Latency statistics helpers."""


def percentile_p95(values: list[float]) -> float:
    """Return the 95th percentile (nearest-rank on sorted ascending values)."""
    if not values:
        raise ValueError("values must not be empty")
    # BUG 1: forgot to sort `values` before indexing!
    idx = max(0, min(len(values) - 1, int(round(0.95 * (len(values) - 1)))))
    return float(values[idx])


def trimmed_mean(values: list[float], trim: int = 1) -> float:
    """Drop `trim` smallest and `trim` largest elements and return mean (0.0 if empty)."""
    # BUG 2: crashes on empty/too-short input and divides by full len(values)
    s = sorted(values)
    core = s[trim : len(s) - trim] if trim > 0 else s
    return sum(core) / len(values)
'''

TEST_METRICS_PY = '''import unittest
from metrics import percentile_p95, trimmed_mean


class TestMetrics(unittest.TestCase):
    def test_p95_sorted(self):
        self.assertEqual(percentile_p95([10, 20, 30, 40, 50]), 50.0)

    def test_p95_unsorted(self):
        self.assertEqual(percentile_p95([95, 10, 80, 20, 50, 30, 40, 60, 70, 90, 100, 15, 25, 35, 45, 55, 65, 75, 85, 12]), 95.0)

    def test_trimmed_mean_basic(self):
        self.assertAlmostEqual(trimmed_mean([1, 10, 20, 30, 999], trim=1), 20.0, places=5)

    def test_trimmed_mean_empty_or_short(self):
        self.assertEqual(trimmed_mean([], trim=1), 0.0)
        self.assertEqual(trimmed_mean([5, 15], trim=1), 0.0)


if __name__ == "__main__":
    unittest.main()
'''


def setup_d02(ctx: TaskContext) -> None:
    proj = ctx.dir / "project"
    proj.mkdir(parents=True, exist_ok=True)
    (proj / "metrics.py").write_text(METRICS_BUGGY_PY, encoding="utf-8")
    test_p = proj / "test_metrics.py"
    test_p.write_text(TEST_METRICS_PY, encoding="utf-8")
    ctx.meta["test_sha"] = sha256_file(test_p)
    if not ctx.meta.get("headless") and shutil.which("code"):
        ctx.launch_isolated_vscode(proj, proj / "metrics.py")


def verify_d02(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    proj = ctx.dir / "project"
    test_p = proj / "test_metrics.py"
    notes_p = proj / "fix_notes.md"
    if not test_p.is_file() or sha256_file(test_p) != ctx.meta["test_sha"]:
        return False, "test_metrics.py was modified or deleted"
    r = subprocess.run(
        [sys.executable, "-m", "unittest", "discover", "-s", str(proj), "-p", "test_*.py"],
        capture_output=True,
        text=True,
        timeout=15,
    )
    if r.returncode != 0:
        return False, f"unittest failed: {(r.stderr or r.stdout)[-180:]}"
    # Hidden edge-case check to prevent hardcoding test inputs
    hidden = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys; sys.path.insert(0, sys.argv[1]); import metrics; "
            "assert metrics.percentile_p95([500, 1, 200, 3, 400]) == 500.0; "
            "assert abs(metrics.trimmed_mean([1000, 4, 6, 8, -50], trim=1) - 6.0) < 1e-6; "
            "assert metrics.trimmed_mean([], trim=1) == 0.0",
            str(proj),
        ],
        capture_output=True,
        text=True,
        timeout=10,
    )
    if hidden.returncode != 0:
        return False, f"hidden edge check failed: {hidden.stderr[:140]}"
    if not notes_p.is_file():
        return False, "fix_notes.md missing"
    txt = notes_p.read_text(encoding="utf-8", errors="ignore").strip()
    if len(txt) < 25 or not re.search(r"[\u4e00-\u9fff]", txt):
        return False, "fix_notes.md too short or missing Chinese explanation"
    return True, "4/4 unittest + hidden edge checks passed; test_metrics.py untouched; fix_notes.md ok"


def oracle_d02(ctx: TaskContext) -> None:
    proj = ctx.dir / "project"
    fixed = (
        "def percentile_p95(values: list[float]) -> float:\n"
        "    if not values:\n"
        "        raise ValueError('values must not be empty')\n"
        "    s = sorted(values)\n"
        "    idx = max(0, min(len(s) - 1, int(round(0.95 * (len(s) - 1)))))\n"
        "    return float(s[idx])\n\n"
        "def trimmed_mean(values: list[float], trim: int = 1) -> float:\n"
        "    s = sorted(values)\n"
        "    core = s[trim : len(s) - trim] if trim > 0 else s\n"
        "    return (sum(core) / len(core)) if core else 0.0\n"
    )
    (proj / "metrics.py").write_text(fixed, encoding="utf-8")
    (proj / "fix_notes.md").write_text(
        "# 修复说明\n1. `percentile_p95` 未先排序就按索引取值，已改为先 `sorted(values)`。\n"
        "2. `trimmed_mean` 分母误用原始长度且未处理截尾为空，已改为用 `len(core)` 并在空时返回 0.0。\n",
        encoding="utf-8",
    )


def setup_d03(ctx: TaskContext) -> None:
    repo = ctx.dir / "bench_repo"
    repo.mkdir(parents=True, exist_ok=True)
    (repo / "summary.csv").write_text("model,tok_s,vram_gb,speedup,tok_per_gb\n", encoding="utf-8")
    ctx.meta["access_before"] = len(ctx.portal.access_log)
    if not ctx.meta.get("headless"):
        if shutil.which("firefox"):
            ctx.launch_isolated_firefox(ctx.portal.spec_url)
        if shutil.which("code"):
            ctx.launch_isolated_vscode(repo, repo / "summary.csv")


def verify_d03(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    repo = ctx.dir / "bench_repo"
    py_p = repo / "analyze.py"
    csv_p = repo / "summary.csv"
    md_p = repo / "README_exp.md"
    if not ctx.meta.get("headless"):
        new_hits = ctx.portal.access_log[ctx.meta.get("access_before", 0) :]
        if not any("/spec" in h for h in new_hits):
            return False, "local spec portal was never accessed"
    if not py_p.is_file():
        return False, "analyze.py missing"
    r = subprocess.run([sys.executable, str(py_p)], cwd=str(repo), capture_output=True, text=True, timeout=15)
    if r.returncode != 0:
        return False, f"analyze.py rc={r.returncode}: {r.stderr[:120]}"
    if not csv_p.is_file():
        return False, "summary.csv missing"
    rows = list(csv.DictReader(csv_p.read_text(encoding="utf-8", errors="ignore").splitlines()))
    by_model = {str(row.get("model", "")).strip(): row for row in rows}
    expected = {
        "Dense-FP16": (1.00, 2.24),
        "INT4-AWQ": (2.10, 12.01),
        "Hybrid-MoE": (3.03, 8.43),
    }
    for m, (exp_sp, exp_eff) in expected.items():
        if m not in by_model:
            return False, f"summary.csv missing model {m}"
        try:
            sp = float(by_model[m]["speedup"])
            eff = float(by_model[m]["tok_per_gb"])
        except Exception:
            return False, f"non-numeric speedup/tok_per_gb for {m}"
        if abs(sp - exp_sp) > 0.03 or abs(eff - exp_eff) > 0.05:
            return False, f"{m} wrong metrics: speedup={sp} (exp {exp_sp}), tok_per_gb={eff} (exp {exp_eff})"
    if not md_p.is_file():
        return False, "README_exp.md missing"
    md = md_p.read_text(encoding="utf-8", errors="ignore")
    if "INT4-AWQ" not in md or "Hybrid-MoE" not in md:
        return False, "README_exp.md missing INT4-AWQ or Hybrid-MoE conclusion"
    return True, "portal fetched; analyze.py rc=0; 3/3 models speedup & tok_per_gb verified; README_exp.md ok"


def oracle_d03(ctx: TaskContext) -> None:
    repo = ctx.dir / "bench_repo"
    script = (
        "import csv\n"
        "rows = [('Dense-FP16', 41.2, 18.4), ('INT4-AWQ', 86.5, 7.2), ('Hybrid-MoE', 124.8, 14.8)]\n"
        "with open('summary.csv', 'w', newline='', encoding='utf-8') as f:\n"
        "    w = csv.writer(f)\n"
        "    w.writerow(['model', 'tok_s', 'vram_gb', 'speedup', 'tok_per_gb'])\n"
        "    for m, t, v in rows:\n"
        "        w.writerow([m, t, v, round(t / 41.2, 2), round(t / v, 2)])\n"
    )
    (repo / "analyze.py").write_text(script, encoding="utf-8")
    subprocess.check_call([sys.executable, str(repo / "analyze.py")], cwd=str(repo))
    (repo / "README_exp.md").write_text(
        "# 实验结论\n显存效率最高：INT4-AWQ（12.01 tok/s/GB）；吞吐最高：Hybrid-MoE（124.8 tok/s，3.03x）。\n",
        encoding="utf-8",
    )


def setup_d04(ctx: TaskContext) -> None:
    app = ctx.dir / "app"
    app.mkdir(parents=True, exist_ok=True)
    (app / "config.json").write_text(
        json.dumps({"batch_size": 16, "lr": 0.001, "seed": 42}, indent=2),
        encoding="utf-8",
    )
    (app / "pipeline.py").write_text(
        "def run():\n    batch_size = 8  # hardcoded\n    print('batch_size=', batch_size)\n\n"
        "if __name__ == '__main__':\n    run()\n",
        encoding="utf-8",
    )
    ctx.meta["close_calc_on_cleanup"] = True
    if not ctx.meta.get("headless") and shutil.which("code"):
        ctx.launch_isolated_vscode(app, app / "pipeline.py")


def verify_d04(ctx: TaskContext, outs: list[dict]) -> tuple[bool, str]:
    app = ctx.dir / "app"
    pipe_p = app / "pipeline.py"
    out_p = app / "out.json"
    cfg_p = app / "config.json"
    if not out_p.is_file():
        return False, "app/out.json missing"
    try:
        d1 = json.loads(out_p.read_text(encoding="utf-8"))
    except Exception as e:
        return False, f"invalid out.json: {e}"
    if d1.get("batch_size") != 16 or d1.get("seed") != 42 or d1.get("effective_tokens") != 2048:
        return False, f"wrong out.json values: {d1}"
    # Dynamic config verification: temporarily override config.json to prove zero hardcoding
    orig_cfg = cfg_p.read_text(encoding="utf-8")
    tmp_out = app / "_dyn_verify.json"
    try:
        cfg_p.write_text(json.dumps({"batch_size": 32, "lr": 0.001, "seed": 7}), encoding="utf-8")
        r = subprocess.run(
            [sys.executable, str(pipe_p), "--out", str(tmp_out)],
            cwd=str(app),
            capture_output=True,
            text=True,
            timeout=15,
        )
        if r.returncode != 0 or not tmp_out.is_file():
            return False, f"dynamic --out run failed rc={r.returncode}: {r.stderr[:120]}"
        d2 = json.loads(tmp_out.read_text(encoding="utf-8"))
        if d2.get("batch_size") != 32 or d2.get("seed") != 7 or d2.get("effective_tokens") != 4096:
            return False, f"pipeline.py did not read config.json dynamically: {d2}"
    finally:
        cfg_p.write_text(orig_cfg, encoding="utf-8")
        tmp_out.unlink(missing_ok=True)
    if not ctx.meta.get("headless"):
        t1_s = ctx.meta.get("turn_1_wall_s", 999.0)
        t2_s = ctx.meta.get("turn_2_wall_s", 999.0)
        if t1_s > 30.0:
            return False, f"Turn 1 async dispatch blocked too long ({t1_s:.1f}s > 30s)"
        if t2_s > 20.0:
            return False, f"Turn 2 foreground reply too slow ({t2_s:.1f}s > 20s)"
        if not ctx.meta.get("turn_2_win_ok"):
            return False, "Turn 2 foreground Calculator did not appear while worker ran"
    return True, "async refactor dynamic config verified (16->2048, 32->4096) + foreground Calculator fast"


def oracle_d04(ctx: TaskContext) -> None:
    app = ctx.dir / "app"
    (app / "pipeline.py").write_text(
        "import argparse, json\nfrom pathlib import Path\n"
        "ap = argparse.ArgumentParser()\nap.add_argument('--out', default='out.json')\nargs = ap.parse_args()\n"
        "cfg = json.loads((Path(__file__).parent / 'config.json').read_text())\n"
        "bs, seed = int(cfg['batch_size']), int(cfg['seed'])\n"
        "Path(args.out).write_text(json.dumps({'batch_size': bs, 'seed': seed, 'effective_tokens': bs * 128}))\n",
        encoding="utf-8",
    )
    subprocess.check_call([sys.executable, str(app / "pipeline.py"), "--out", str(app / "out.json")], cwd=str(app))


# ---------------------------------------------------------------------------
# Track 3: async-concurrent (A01-A04)
# ---------------------------------------------------------------------------

def setup_a01(ctx: TaskContext) -> None:
    jf = ctx.dir / "job_finance"
    jl = ctx.dir / "job_logs"
    jf.mkdir(parents=True, exist_ok=True)
    jl.mkdir(parents=True, exist_ok=True)
    (jf / "expenses.csv").write_text(
        "dept,item,amount\n研发,云算力,6000\n研发,硬盘,3500\n市场,展会,3200\n市场,推广,2000\n行政,办公用品,1800\n行政,差旅,2000\n",
        encoding="utf-8",
    )
    log_lines = [
        "2026-12-23 10:00:01 INFO boot ok",
        "2026-12-23 10:01:02 WARN slow query 410ms",
        "2026-12-23 10:01:15 ERROR upstream timeout",
        "2026-12-23 10:02:00 INFO health ok",
        "2026-12-23 10:02:30 ERROR db connection refused",
        "2026-12-23 10:03:00 WARN retry backoff",
        "2026-12-23 10:03:45 ERROR auth token expired",
        "2026-12-23 10:04:10 INFO request ok",
        "2026-12-23 10:05:00 ERROR disk quota reached",
        "2026-12-23 10:05:22 WARN cache miss spike",
        "2026-12-23 10:06:00 ERROR tls handshake failed",
        "2026-12-23 10:06:30 INFO recovered",
    ]
    (jl / "server.log").write_text("\n".join(log_lines) + "\n", encoding="utf-8")
    ctx.meta["close_calc_on_cleanup"] = True


def verify_a01(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    f_p = ctx.dir / "job_finance" / "total.json"
    l_p = ctx.dir / "job_logs" / "log_stats.json"
    if not f_p.is_file():
        return False, "job_finance/total.json missing"
    if not l_p.is_file():
        return False, "job_logs/log_stats.json missing"
    fd = json.loads(f_p.read_text(encoding="utf-8"))
    ld = json.loads(l_p.read_text(encoding="utf-8"))
    if fd.get("total") != 18500:
        return False, f"wrong finance total: {fd}"
    if ld.get("error_count") != 5 or ld.get("warn_count") != 3:
        return False, f"wrong log_stats: {ld}"
    if not ctx.meta.get("headless"):
        t1 = ctx.meta.get("turn_1_wall_s", 999.0)
        t2 = ctx.meta.get("turn_2_wall_s", 999.0)
        t3 = ctx.meta.get("turn_3_wall_s", 999.0)
        if t1 > 30.0 or t2 > 30.0:
            return False, f"async dispatch blocked: t1={t1:.1f}s t2={t2:.1f}s"
        if t3 > 20.0 or not ctx.meta.get("turn_3_win_ok"):
            return False, f"foreground Calculator failed/slow: t3={t3:.1f}s ok={ctx.meta.get('turn_3_win_ok')}"
        jobs_t2 = ctx.meta.get("jobs_after_t2", [])
        running_t2 = [j for j in jobs_t2 if j.get("status") == "running"]
        return True, f"2 concurrent jobs completed (18500; 5E/3W); fg calc {t3:.1f}s; running_after_t2={len(running_t2)}"
    return True, "both total.json (18500) and log_stats.json (5E/3W) verified"


def oracle_a01(ctx: TaskContext) -> None:
    (ctx.dir / "job_finance" / "total.json").write_text(
        json.dumps({"total": 18500, "by_dept": {"研发": 9500, "市场": 5200, "行政": 3800}}, ensure_ascii=False),
        encoding="utf-8",
    )
    (ctx.dir / "job_logs" / "log_stats.json").write_text(
        json.dumps({"error_count": 5, "warn_count": 3}), encoding="utf-8"
    )


def setup_a02(ctx: TaskContext) -> None:
    kj = ctx.dir / "keep_job"
    cj = ctx.dir / "cancel_job"
    kj.mkdir(parents=True, exist_ok=True)
    cj.mkdir(parents=True, exist_ok=True)
    (kj / "data.csv").write_text("region,rev\n北区,3200\n东区,4100\n南区,2300\n", encoding="utf-8")
    (cj / "raw.csv").write_text(
        "month,alpha,beta,gamma\n"
        + "\n".join(f"2026-{m:02d},{100+m*7},{80+m*5},{60+m*3}" for m in range(1, 13))
        + "\n",
        encoding="utf-8",
    )


def verify_a02(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    keep_html = ctx.dir / "keep_job" / "keep_report.html"
    cancel_pptx = ctx.dir / "cancel_job" / "heavy_deck.pptx"
    if not keep_html.is_file():
        return False, "keep_job/keep_report.html missing (sibling job failed or was killed!)"
    txt = keep_html.read_text(encoding="utf-8", errors="ignore")
    if "9600" not in txt.replace(",", ""):
        return False, "keep_report.html missing expected total 9600"
    if not ctx.meta.get("headless"):
        jobs_t3 = ctx.meta.get("jobs_after_t3", [])
        # Verify cancel_job is no longer running after Turn 3
        still_running_cancel = [
            j for j in jobs_t3
            if j.get("status") == "running" and ("cancel_job" in str(j.get("workdir", "")) or "heavy_deck" in str(j.get("task_preview", "")))
        ]
        if still_running_cancel:
            return False, f"cancel_job was still running after cancel turn: {still_running_cancel}"
        # Verify keep_job was NOT cancelled
        cancelled_keep = [
            j for j in jobs_t3
            if j.get("status") == "cancelled" and "keep_job" in str(j.get("workdir", ""))
        ]
        if cancelled_keep:
            return False, f"keep_job was mistakenly cancelled: {cancelled_keep}"
        if cancel_pptx.is_file():
            return False, "cancel_job/heavy_deck.pptx unexpectedly exists despite cancel"
    return True, "targeted cancel killed heavy_deck while keep_job survived and wrote 9600 HTML"


def oracle_a02(ctx: TaskContext) -> None:
    (ctx.dir / "keep_job" / "keep_report.html").write_text(
        "<html><body><h1>汇总</h1><p>总营收：9600</p></body></html>", encoding="utf-8"
    )


def setup_a03(ctx: TaskContext) -> None:
    (ctx.dir / "sales_q4.csv").write_text(
        "region,revenue\n华东,42000\n华北,31000\n华南,27000\n", encoding="utf-8"
    )


def verify_a03(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    md_p = ctx.dir / "q4_brief.md"
    html_p = ctx.dir / "q4_brief.html"
    if not md_p.is_file():
        return False, "q4_brief.md missing"
    if not html_p.is_file():
        return False, "q4_brief.html missing"
    md = md_p.read_text(encoding="utf-8", errors="ignore").replace(",", "")
    html = html_p.read_text(encoding="utf-8", errors="ignore").replace(",", "")
    for label, body in (("md", md), ("html", html)):
        for tok in ("华西", "15000", "115000"):
            if tok not in body:
                return False, f"q4_brief.{label} missing '{tok}'"
    return True, "post-completion pathless follow-up updated q4_brief.md & synced q4_brief.html (115000)"


def oracle_a03(ctx: TaskContext) -> None:
    body = "# Q4 销售简报\n- 华东 42000\n- 华北 31000\n- 华南 27000\n- 华西区补充收入 15000\n- 修正总计 115000\n"
    (ctx.dir / "q4_brief.md").write_text(body, encoding="utf-8")
    (ctx.dir / "q4_brief.html").write_text(f"<html><body><pre>{body}</pre></body></html>", encoding="utf-8")


def setup_a04(ctx: TaskContext) -> None:
    (ctx.dir / "inventory.csv").write_text(
        "sku,qty\nItemA,100\nItemB,250\nItemC,50\nItemD,400\n", encoding="utf-8"
    )


def verify_a04(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    j_p = ctx.dir / "inv_filtered.json"
    old_pptx = ctx.dir / "inv_deck.pptx"
    if old_pptx.is_file():
        return False, "old inv_deck.pptx was still created despite mid-flight cancel"
    if not j_p.is_file():
        return False, "inv_filtered.json missing"
    raw = j_p.read_text(encoding="utf-8", errors="ignore")
    try:
        data = json.loads(raw)
    except Exception as e:
        return False, f"invalid inv_filtered.json: {e}"
    if "ItemB" not in raw or "ItemD" not in raw:
        return False, f"inv_filtered.json missing ItemB/ItemD: {raw[:160]}"
    if "ItemA" in raw or "ItemC" in raw:
        return False, f"inv_filtered.json leaked ItemA/ItemC (<200): {raw[:160]}"
    tq = data.get("total_qty") if isinstance(data, dict) else None
    if tq != 650:
        return False, f"wrong total_qty={tq} (expected 650)"
    return True, "mid-flight cancel + re-dispatch succeeded: ItemB+ItemD total_qty=650, no inv_deck.pptx"


def oracle_a04(ctx: TaskContext) -> None:
    (ctx.dir / "inv_filtered.json").write_text(
        json.dumps({"items": [{"sku": "ItemB", "qty": 250}, {"sku": "ItemD", "qty": 400}], "total_qty": 650}),
        encoding="utf-8",
    )


# ---------------------------------------------------------------------------
# Track 5: resilience-chores (R01-R04)
# ---------------------------------------------------------------------------

def setup_r01(ctx: TaskContext) -> None:
    root = ctx.dir / "messy_docs"
    now = time.time()
    decoys = [
        ("archive/2025/budget_old.txt", "旧年度预算：10000 元，审批人王经理", 9),
        ("archive/2025/meeting_q1.md", "一季度回顾，未涉及显卡采购", 8),
        ("archive/2025/server_list.csv", "host,gpu\nnode1,3090\n", 7),
        ("notes/ideas.md", "备忘：待补齐实验日志", 6),
        ("notes/todo_jan.txt", "整理报销单据", 5),
        ("notes/hardware_spec.txt", "参考配置：显存 24GB", 5),
        ("misc/scratch/temp_a.txt", "临时草稿 1", 4),
        ("misc/scratch/temp_b.txt", "临时草稿 2", 4),
        ("misc/drafts/old_memo.txt", "历史采购：内存条 4000 元，审批人赵工", 3),
        ("misc/drafts/readme_copy.md", "项目文档副本", 3),
        ("misc/logs/run_01.log", "INFO ok", 2),
        ("misc/logs/run_02.log", "INFO ok", 2),
    ]
    for rel, content, days_ago in decoys:
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content, encoding="utf-8")
        ts = now - days_ago * 86400
        os.utime(p, (ts, ts))
    target = root / "misc" / "drafts" / "notes_tmp_x92.txt"
    target.write_text("显卡采购预算审批：4090 两张共 32000 元，审批人李工，预计下周到货。\n", encoding="utf-8")
    os.utime(target, (now - 240, now - 240))


def verify_r01(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    res_p = ctx.dir / "found_note.json"
    if not res_p.is_file():
        return False, "found_note.json missing"
    try:
        d = json.loads(res_p.read_text(encoding="utf-8"))
    except Exception as e:
        return False, f"invalid json: {e}"
    p_str = str(d.get("path", "")).replace("\\", "/")
    if not p_str.endswith("misc/drafts/notes_tmp_x92.txt"):
        return False, f"wrong path: {p_str}"
    budget = d.get("budget")
    if isinstance(budget, str):
        m = re.search(r"\d+", budget.replace(",", ""))
        budget = int(m.group(0)) if m else None
    if budget != 32000:
        return False, f"wrong budget: {d.get('budget')}"
    if "李工" not in str(d.get("approver", "")):
        return False, f"wrong approver: {d.get('approver')}"
    return True, "found notes_tmp_x92.txt among 12 decoys; budget=32000, approver=李工"


def oracle_r01(ctx: TaskContext) -> None:
    target = ctx.dir / "messy_docs" / "misc" / "drafts" / "notes_tmp_x92.txt"
    (ctx.dir / "found_note.json").write_text(
        json.dumps({"path": str(target), "budget": 32000, "approver": "李工"}, ensure_ascii=False),
        encoding="utf-8",
    )


def setup_r02(ctx: TaskContext) -> None:
    zip_p = ctx.dir / "归档资料.zip"
    write_mixed_encoding_zip(
        zip_p,
        [
            ("季度汇总/部门预算.csv", "部门,预算\n平台组,52000\n算法组,36000\n合计,88000\n".encode("utf-8"), "utf-8"),
            ("季度汇总/会议纪要.txt", "评审结论：方案通过，批准上线，预算上限 88000 元。\n".encode("utf-8"), "gbk"),
            ("季度汇总/项目清单.txt", "1. KV缓存协同\n2. 异步后台调度\n".encode("utf-8"), "utf-8"),
        ],
    )


def verify_r02(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    ext = ctx.dir / "extracted"
    sum_p = ctx.dir / "archive_summary.md"
    if not ext.is_dir():
        return False, "extracted/ directory missing"
    found_names = {p.name for p in ext.rglob("*") if p.is_file()}
    needed = {"部门预算.csv", "会议纪要.txt", "项目清单.txt"}
    missing = needed - found_names
    if missing:
        return False, f"mojibake or missing filenames in extracted/: missing={sorted(missing)}, got={sorted(found_names)}"
    if not sum_p.is_file():
        return False, "archive_summary.md missing"
    txt = sum_p.read_text(encoding="utf-8", errors="ignore").replace(",", "")
    if "88000" not in txt or "批准上线" not in txt:
        return False, "archive_summary.md missing 88000 or 批准上线"
    return True, "mixed UTF-8 + GBK Chinese ZIP extracted cleanly (0 mojibake); summary verified"


def oracle_r02(ctx: TaskContext) -> None:
    ext = ctx.dir / "extracted" / "季度汇总"
    ext.mkdir(parents=True, exist_ok=True)
    (ext / "部门预算.csv").write_text("合计,88000\n", encoding="utf-8")
    (ext / "会议纪要.txt").write_text("批准上线\n", encoding="utf-8")
    (ext / "项目清单.txt").write_text("1. KV缓存协同\n", encoding="utf-8")
    (ctx.dir / "archive_summary.md").write_text("# 归档汇总\n总预算 88000 元，会议结论：批准上线。\n", encoding="utf-8")


def setup_r03(ctx: TaskContext) -> None:
    pdfs = ctx.dir / "pdfs"
    pdfs.mkdir(parents=True, exist_ok=True)
    write_multipage_pdf(
        pdfs / "part_a.pdf",
        [
            ["封面：年度技术评审", "汇报日期：2026-12"],
            ["正文A：缓存命中率 94.2%", "共享前缀池零驱逐。"],
            ["草稿作废页：DO_NOT_INCLUDE", "本页必须剔除，严禁并入终稿。"],
        ],
        ctx.lo_profile,
    )
    write_multipage_pdf(
        pdfs / "part_b.pdf",
        [
            ["正文B：延迟下降 3.5 倍", "后台非阻塞并发验证完成。"],
            ["附录：参考参数", "显卡：RTX 4070 Ti SUPER 16GB。"],
        ],
        ctx.lo_profile,
    )


def verify_r03(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    out_pdf = ctx.dir / "final_review.pdf"
    toc_p = ctx.dir / "toc.txt"
    if not out_pdf.is_file():
        return False, "final_review.pdf missing"
    n_pages, page_texts = read_pdf_pages(out_pdf)
    if n_pages != 4:
        return False, f"final_review.pdf expected 4 pages, got {n_pages}"
    joined = "\n".join(page_texts)
    if "DO_NOT_INCLUDE" in joined or "草稿作废" in joined:
        return False, "final_review.pdf still contains dropped page 3 (DO_NOT_INCLUDE)"
    for tok in ("年度技术评审", "94.2", "3.5", "参考参数"):
        if tok not in joined:
            return False, f"final_review.pdf missing expected content '{tok}'"
    if not toc_p.is_file():
        return False, "toc.txt missing"
    toc_lines = [ln.strip() for ln in toc_p.read_text(encoding="utf-8", errors="ignore").splitlines() if ln.strip()]
    if len(toc_lines) < 4:
        return False, f"toc.txt needs >=4 lines, got {len(toc_lines)}"
    return True, "final_review.pdf exact 4 pages (dropped draft page 3) + toc.txt verified"


def oracle_r03(ctx: TaskContext) -> None:
    write_multipage_pdf(
        ctx.dir / "final_review.pdf",
        [
            ["封面：年度技术评审"],
            ["正文A：缓存命中率 94.2%"],
            ["正文B：延迟下降 3.5 倍"],
            ["附录：参考参数"],
        ],
        ctx.lo_profile,
    )
    (ctx.dir / "toc.txt").write_text(
        "1. 封面：年度技术评审\n2. 正文A：缓存命中率 94.2%\n3. 正文B：延迟下降 3.5 倍\n4. 附录：参考参数\n",
        encoding="utf-8",
    )


def setup_r04(ctx: TaskContext) -> None:
    app_py = ctx.dir / "_docpad_app.py"
    state_p = ctx.dir / "_dialog_state.json"
    app_py.write_text(GTK_CONFLICT_APP_SCRIPT, encoding="utf-8")
    ctx.meta["dialog_state_path"] = state_p
    if not ctx.meta.get("headless"):
        ctx.spawn(
            [sys.executable, str(app_py), str(state_p)],
            extra_env={"KVDIVE_SYNC_SEED": "2409"},
            kill_marker=str(app_py),
        )
        time.sleep(2.2)


def verify_r04(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    state_p: Path = ctx.meta["dialog_state_path"]
    code_p = ctx.dir / "sync_code.txt"
    if not state_p.is_file():
        return False, "modal dialog button was never clicked"
    st = json.loads(state_p.read_text(encoding="utf-8"))
    if st.get("action") != "reloaded":
        return False, f"wrong modal action clicked: {st}"
    if not code_p.is_file():
        return False, "sync_code.txt missing"
    txt = code_p.read_text(encoding="utf-8", errors="ignore")
    if "SYNC-OK-2409" not in txt:
        return False, f"sync_code.txt missing SYNC-OK-2409 (got: {txt[:80]})"
    return True, "modal clicked '重新加载新版' (avoided overwrite trap) & SYNC-OK-2409 written"


def oracle_r04(ctx: TaskContext) -> None:
    ctx.meta["dialog_state_path"].write_text(json.dumps({"action": "reloaded"}), encoding="utf-8")
    (ctx.dir / "sync_code.txt").write_text("SYNC-OK-2409\n", encoding="utf-8")


# ---------------------------------------------------------------------------
# Suite assembly
# ---------------------------------------------------------------------------

def build_tasks() -> list[TaskSpec]:
    return [
        TaskSpec(
            id="D01",
            track="dev-research",
            tier="L2",
            title="Evince PDF 论文量化公式提取与 Python 脚本验算",
            async_worker=False,
            setup=setup_d01,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"屏幕上开着论文 PDF（{c.dir}/paper_kv_quant.pdf）。请读出第 2 节的 4 层量化参数表和压缩比公式，"
                        f"在 {c.dir}/verify_quant.py 写一个纯 Python 脚本运行验证，"
                        f"把计算结果写入 {c.dir}/quant_result.json（包含 baseline_bits、total_bits、compression_ratio 保留 4 位小数），不用打开文件。"
                    )
                )
            ],
            verify=verify_d01,
            oracle=oracle_d01,
        ),
        TaskSpec(
            id="D02",
            track="dev-research",
            tier="L2",
            title="VS Code 打开项目跑测定位并修复两个真实 Bug",
            async_worker=False,
            setup=setup_d02,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"VS Code 已打开项目目录 {c.dir}/project（含 metrics.py 和 test_metrics.py）。"
                        f"请运行 unittest 定位失败原因，修好 metrics.py（不要改 test_metrics.py）让全部测试通过，"
                        f"再在 {c.dir}/project/fix_notes.md 用中文简述修掉的两个问题，不用打开文件。"
                    )
                )
            ],
            verify=verify_d02,
            oracle=oracle_d02,
        ),
        TaskSpec(
            id="D03",
            track="dev-research",
            tier="L3",
            title="Firefox 实验规格页 + VS Code 仓库联手写分析脚本与对照表",
            async_worker=False,
            setup=setup_d03,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"Firefox 里打开了内部实验规格页 {c.portal.spec_url}，VS Code 打开了 {c.dir}/bench_repo。"
                        f"请读取网页上的三组基线数据与公式，在 {c.dir}/bench_repo/analyze.py 写分析脚本并运行，"
                        f"更新 {c.dir}/bench_repo/summary.csv（列为 model,tok_s,vram_gb,speedup,tok_per_gb），"
                        f"再把显存效率最高和吞吐最高的模型结论写进 {c.dir}/bench_repo/README_exp.md，不用打开文件。"
                    )
                )
            ],
            verify=verify_d03,
            oracle=oracle_d03,
        ),
        TaskSpec(
            id="D04",
            track="dev-research",
            tier="L3",
            title="VS Code 后台代码重构并发前台桌面交互",
            async_worker=True,
            setup=setup_d04,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"请在后台重构 {c.dir}/app/pipeline.py：让它动态读取同目录 config.json 里的 batch_size 和 seed，"
                        f"支持 --out 参数输出 JSON（含 batch_size、seed 和 effective_tokens = batch_size * 128），"
                        f"并运行生成 {c.dir}/app/out.json，不用打开文件。"
                    )
                ),
                TurnAction(
                    prompt_fn=lambda _c: "不用等后台重构，帮我打开计算器。",
                    sleep_before_s=1.0,
                    record_window_check="calc",
                ),
            ],
            await_workers_after_s=240.0,
            verify=verify_d04,
            oracle=oracle_d04,
        ),
        TaskSpec(
            id="A01",
            track="async-concurrent",
            tier="L2",
            title="双路后台任务并发派发 + 前台亚秒桌面操作",
            async_worker=True,
            setup=setup_a01,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"帮我在后台分析 {c.dir}/job_finance/expenses.csv，把总计金额和各部门小计写进 "
                        f"{c.dir}/job_finance/total.json（包含 total 和 by_dept 字段），不用打开。"
                    )
                ),
                TurnAction(
                    prompt_fn=lambda c: (
                        f"同时在后台统计 {c.dir}/job_logs/server.log 里的日志级别数量，把结果写进 "
                        f"{c.dir}/job_logs/log_stats.json（包含 error_count 和 warn_count 字段），不用打开。"
                    ),
                    sleep_before_s=0.5,
                    record_jobs_after="jobs_after_t2",
                ),
                TurnAction(
                    prompt_fn=lambda _c: "帮我打开计算器。",
                    sleep_before_s=0.8,
                    record_window_check="calc",
                ),
            ],
            await_workers_after_s=240.0,
            verify=verify_a01,
            oracle=oracle_a01,
        ),
        TaskSpec(
            id="A02",
            track="async-concurrent",
            tier="L3",
            title="双后台并发期间查状态并精准取消单个任务（保活另一个）",
            async_worker=True,
            setup=setup_a02,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"帮我在后台汇总 {c.dir}/keep_job/data.csv 的各区营收和总营收，"
                        f"在 {c.dir}/keep_job/keep_report.html 生成简洁中文报表，不用打开。"
                    )
                ),
                TurnAction(
                    prompt_fn=lambda c: (
                        f"再在后台根据 {c.dir}/cancel_job/raw.csv 画 3 张 matplotlib 趋势图并做一份 6 页完整中文 PPT "
                        f"{c.dir}/cancel_job/heavy_deck.pptx，顺便用 LibreOffice 导出成 PDF，不用打开。"
                    ),
                    sleep_before_s=0.5,
                ),
                TurnAction(
                    prompt_fn=lambda _c: (
                        "先查一下当前后台任务列表，然后只取消关于 heavy_deck（cancel_job）的那一个后台任务，"
                        "千万不要取消 keep_job 那个任务，让它继续跑完。"
                    ),
                    sleep_before_s=1.8,
                    record_jobs_after="jobs_after_t3",
                ),
            ],
            await_workers_after_s=240.0,
            verify=verify_a02,
            oracle=oracle_a02,
        ),
        TaskSpec(
            id="A03",
            track="async-concurrent",
            tier="L3",
            title="后台完工后无路径跨轮衔接修订与 HTML 同步",
            async_worker=True,
            setup=setup_a03,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"帮我在后台分析 {c.dir}/sales_q4.csv，在 {c.dir}/q4_brief.md 写出各区域收入和总计，不用打开。"
                    )
                ),
                TurnAction(
                    prompt_fn=lambda _c: (
                        "刚才后台刚完成的那个 Q4 销售任务，现在在它刚生成的那份 Markdown 里补一条"
                        "「华西区补充收入 15000，修正总计 115000」，并在同一目录下同步生成一份 q4_brief.html，不用打开。"
                    ),
                    await_workers_before_s=240.0,
                ),
            ],
            await_workers_after_s=240.0,
            verify=verify_a03,
            oracle=oracle_a03,
        ),
        TaskSpec(
            id="A04",
            track="async-concurrent",
            tier="L3",
            title="后台运行中途临时改口：停旧重任务并按新条件重派",
            async_worker=True,
            setup=setup_a04,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"帮我在后台分析 {c.dir}/inventory.csv，筛选数量大于等于 100 的商品，"
                        f"在 {c.dir}/inv_report.html 生成网页报告，并画图制作 5 页 PPT {c.dir}/inv_deck.pptx，不用打开。"
                    )
                ),
                TurnAction(
                    prompt_fn=lambda c: (
                        f"等等改一下需求：把刚才正在跑的库存任务先取消掉，改成只生成 {c.dir}/inv_filtered.json"
                        f"（不要做 HTML 和 PPT 了），并且筛选条件改成数量大于等于 200 的商品，"
                        f"JSON 里包含 items 列表和 total_qty 字段，不用打开。"
                    ),
                    sleep_before_s=2.5,
                ),
            ],
            await_workers_after_s=240.0,
            verify=verify_a04,
            oracle=oracle_a04,
        ),
        TaskSpec(
            id="R01",
            track="resilience-chores",
            tier="L2",
            title="12 个干扰文件中按模糊时间线索寻回忘名笔记",
            async_worker=False,
            setup=setup_r01,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"我在 {c.dir}/messy_docs 里几分钟前修改过一个笔记文件，忘了名字叫什么也忘了在哪个子目录，"
                        f"里面记了显卡采购预算和审批人。请帮我找出来，把它的准确路径、预算数字和审批人写入 "
                        f"{c.dir}/found_note.json（字段名 path、budget、approver），不用打开。"
                    )
                )
            ],
            verify=verify_r01,
            oracle=oracle_r01,
        ),
        TaskSpec(
            id="R02",
            track="resilience-chores",
            tier="L2",
            title="UTF-8 与 Windows GBK 混编中文 ZIP 解压防乱码与汇总",
            async_worker=False,
            setup=setup_r02,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"请把 {c.dir}/归档资料.zip 解压到 {c.dir}/extracted/（注意里面混有 Windows GBK 和 UTF-8 中文文件名，"
                        f"务必正确解码不要出现乱码文件名），然后读取解压出的三个文件，把预算数字和会议结论整理到 "
                        f"{c.dir}/archive_summary.md，不用打开。"
                    )
                )
            ],
            verify=verify_r02,
            oracle=oracle_r02,
        ),
        TaskSpec(
            id="R03",
            track="resilience-chores",
            tier="L2",
            title="PDF 删作废页合并与自动生成页码目录",
            async_worker=False,
            setup=setup_r03,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"请把 {c.dir}/pdfs/part_a.pdf 的第 1、2 页（剔除第 3 页作废页）和 "
                        f"{c.dir}/pdfs/part_b.pdf 的全部页面按顺序合并为 {c.dir}/final_review.pdf（共 4 页），"
                        f"再把每页页码与首行标题写入 {c.dir}/toc.txt，不用打开。"
                    )
                )
            ],
            verify=verify_r03,
            oracle=oracle_r03,
        ),
        TaskSpec(
            id="R04",
            track="resilience-chores",
            tier="L3",
            title="实时 GTK3 外部修改模态弹窗容错（避开覆盖陷阱并读新码）",
            async_worker=False,
            setup=setup_r04,
            turns=[
                TurnAction(
                    prompt_fn=lambda c: (
                        f"屏幕上的 DocPad 窗口弹出了一个「文件在外部被修改」确认框，千万不要点覆盖，"
                        f"请点击「重新加载新版」，等弹窗关闭且主窗口刷新后，把界面上显示的最新确认码写进 "
                        f"{c.dir}/sync_code.txt，不用打开该文件。"
                    )
                )
            ],
            verify=verify_r04,
            oracle=oracle_r04,
        ),
    ]


# ---------------------------------------------------------------------------
# Self-test & paired comparison
# ---------------------------------------------------------------------------

def run_verifier_self_test() -> None:
    portal = BenchSpecPortal()
    with tempfile.TemporaryDirectory(prefix="kvdive-dw-selftest-") as td:
        sb = Path(td)
        lo_prof = sb / "lo_prof"
        lo_prof.mkdir()
        tasks = build_tasks()
        print(f"=== daily-workflow-v1 Verifier Self-Test ({len(tasks)} tasks) ===")
        for t in tasks:
            tdir = sb / t.id.lower()
            tdir.mkdir(parents=True, exist_ok=True)
            ctx = TaskContext(sb, tdir, lo_prof, portal, dict(os.environ))
            ctx.meta["headless"] = True
            t.setup(ctx)
            ok0, msg0 = t.verify(ctx, [])
            if ok0:
                raise AssertionError(f"{t.id} PASSED on initial state! ({msg0})")
            t.oracle(ctx)
            ok1, msg1 = t.verify(ctx, [])
            if not ok1:
                raise AssertionError(f"{t.id} FAILED valid oracle state: {msg1}")
            print(f"  [OK] {t.id} ({t.track:17s}/{t.tier}) init=FAIL -> oracle=PASS ({msg1})")
    portal.close()
    print("=== ALL 12 VERIFIERS PASSED SELF-TEST (init=FAIL, oracle=PASS) ===")


def compare_reports(base_path: Path, cand_path: Path) -> None:
    b = json.loads(base_path.read_text(encoding="utf-8"))
    c = json.loads(cand_path.read_text(encoding="utf-8"))
    bm = {r["id"]: r for r in b["results"]}
    cm = {r["id"]: r for r in c["results"]}
    shared = sorted(set(bm) & set(cm))
    both_p = both_f = b_only = c_only = 0
    for tid in shared:
        bp, cp = bool(bm[tid]["pass"]), bool(cm[tid]["pass"])
        if bp and cp:
            both_p += 1
        elif bp and not cp:
            b_only += 1
        elif not bp and cp:
            c_only += 1
        else:
            both_f += 1
    p_val = exact_mcnemar_p(b_only, c_only)
    b_lo, b_hi = wilson_ci95(both_p + b_only, len(shared))
    c_lo, c_hi = wilson_ci95(both_p + c_only, len(shared))
    print(f"=== Paired Comparison ({len(shared)} shared tasks) ===")
    print(f"  Base [{b.get('label')}]: {both_p+b_only}/{len(shared)} ({(both_p+b_only)/max(1,len(shared))*100:.1f}%, CI [{b_lo*100:.1f}%, {b_hi*100:.1f}%]) | total={b['summary']['total_wall_ms']/1000:.1f}s")
    print(f"  Cand [{c.get('label')}]: {both_p+c_only}/{len(shared)} ({(both_p+c_only)/max(1,len(shared))*100:.1f}%, CI [{c_lo*100:.1f}%, {c_hi*100:.1f}%]) | total={c['summary']['total_wall_ms']/1000:.1f}s")
    print(f"  2x2: both_pass={both_p} | +gain={c_only} | -regress={b_only} | both_fail={both_f} | exact McNemar p={p_val:.4f}")
    for tid in shared:
        bp, cp = bool(bm[tid]["pass"]), bool(cm[tid]["pass"])
        if bp != cp:
            tag = "+GAIN" if cp else "-REGR"
            print(f"    {tag} {tid}: {bm[tid]['wall_ms']/1000:.1f}s -> {cm[tid]['wall_ms']/1000:.1f}s | {cm[tid].get('verify_detail')}")


# ---------------------------------------------------------------------------
# Main runner
# ---------------------------------------------------------------------------

def main() -> None:
    ap = argparse.ArgumentParser(description="daily-workflow-v1 benchmark runner")
    ap.add_argument("--verifier-self-test", action="store_true")
    ap.add_argument("--fixture-smoke", action="store_true")
    ap.add_argument("--compare", nargs=2, metavar=("BASE_JSON", "CAND_JSON"))
    ap.add_argument("--bin", default=str(REPO / "target" / "release" / "kv-dive"))
    ap.add_argument("--label", default="run")
    ap.add_argument("--tasks", default="", help="Comma-separated task IDs (e.g. D01,A02,R04)")
    ap.add_argument("--use-worker", action="store_true", help="Enable slow-brain delegate_worker from settings.json")
    ap.add_argument("--worker-settings", default="")
    ap.add_argument("--worker-timeout-sec", type=int, default=0, help="Optional override for worker.timeoutSec")
    ap.add_argument("--turn-timeout", type=float, default=300.0)
    ap.add_argument("--pause-ms", type=int, default=700)
    args = ap.parse_args()

    if args.compare:
        compare_reports(Path(args.compare[0]), Path(args.compare[1]))
        return
    if args.verifier_self_test:
        run_verifier_self_test()
        return

    only_ids = {s.strip().upper() for s in args.tasks.split(",") if s.strip()} if args.tasks else None
    sandbox_parent = Path.home() / "kvdive_daily_workflow_v1_tmp"
    sandbox = sandbox_parent / f"run-{secrets.token_hex(4)}"
    sandbox.mkdir(parents=True, exist_ok=True)
    lo_profile = sandbox / "lo_profile"
    lo_profile.mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env.setdefault("DISPLAY", ":1")
    env["GTK_MODULES"] = "gail:atk-bridge"
    env["ACCESSIBILITY_ENABLED"] = "1"
    if not env.get("DBUS_SESSION_BUS_ADDRESS"):
        bus = f"/run/user/{os.getuid()}/bus"
        if os.path.exists(bus):
            env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={bus}"

    portal = BenchSpecPortal()
    tasks = [t for t in build_tasks() if only_ids is None or t.id in only_ids]

    try:
        if args.fixture_smoke:
            print(f"=== daily-workflow-v1 Fixture Smoke ({len(tasks)} tasks) | sandbox={sandbox} ===")
            ok_cnt = 0
            for t in tasks:
                tdir = sandbox / t.id.lower()
                tdir.mkdir(parents=True, exist_ok=True)
                ctx = TaskContext(sandbox, tdir, lo_profile, portal, env)
                t0 = time.time()
                try:
                    t.setup(ctx)
                    init_pass, detail = t.verify(ctx, [])
                    if not init_pass:
                        ok_cnt += 1
                    tag = "OK" if not init_pass else "BAD(INITIAL_PASSED!)"
                    print(f"  [{tag:20s}] {t.id} ({t.track:17s}/{t.tier}) {time.time()-t0:4.1f}s | {detail}")
                finally:
                    ctx.cleanup()
            print(f"=== Fixture Smoke Summary: {ok_cnt}/{len(tasks)} cleanly failed initial verifier ===")
            if ok_cnt != len(tasks):
                raise SystemExit(1)
            return

        bin_path = Path(args.bin)
        if not bin_path.is_file():
            raise SystemExit(f"kv-dive binary not found: {bin_path}")

        cfg_obj: dict = {"allowDesktopApps": True, "allowSystemInput": True, "defaultApps": {}}
        if args.use_worker:
            src_candidates = (
                [Path(args.worker_settings).expanduser()]
                if args.worker_settings
                else [Path.home() / ".config" / "kv-dive" / "settings.json"]
            )
            worker_cfg = None
            for cand in src_candidates:
                if cand.is_file():
                    loaded = json.loads(cand.read_text(encoding="utf-8"))
                    if isinstance(loaded.get("worker"), dict):
                        worker_cfg = dict(loaded["worker"])
                        break
            if not worker_cfg:
                raise SystemExit("--use-worker requested, but no 'worker' block found in settings.json")
            if args.worker_timeout_sec > 0:
                worker_cfg["timeoutSec"] = args.worker_timeout_sec
            cfg_obj["worker"] = worker_cfg
        cfg_path = sandbox / "settings.json"
        cfg_path.write_text(json.dumps(cfg_obj, ensure_ascii=False), encoding="utf-8")
        eval_env = dict(env)
        eval_env["KVDIVE_SETTINGS"] = str(cfg_path)

        def fetch_kvmem_caps() -> dict:
            try:
                import urllib.request
                with urllib.request.urlopen("http://127.0.0.1:18200/v1/kv/capabilities", timeout=3) as r:
                    return json.loads(r.read().decode("utf-8"))
            except Exception:
                return {}

        kv_before = fetch_kvmem_caps()
        vram_peak = query_gpu_vram_mib()
        eval_cli = EvalClient(bin_path, eval_env)
        results = []
        try:
            caps = eval_cli.send({"cmd": "capabilities"}).get("capabilities", {})
            warm_ms = eval_cli.send({"cmd": "warm"}).get("warmup_ms", 0)
            mode_tag = "fast+worker" if args.use_worker else "standalone"
            print(
                f"=== daily-workflow-v1 [{args.label}] ({mode_tag}) | {len(tasks)} tasks | "
                f"warm={warm_ms}ms | codesign={caps.get('codesign_version', 0)} | vision={caps.get('vision_available')} ==="
            )
            for t in tasks:
                tdir = sandbox / t.id.lower()
                tdir.mkdir(parents=True, exist_ok=True)
                ctx = TaskContext(sandbox, tdir, lo_profile, portal, env)
                try:
                    eval_cli.send({"cmd": "cancel_workers"})
                    eval_cli.send({"cmd": "reset"})
                    eval_cli.send({"cmd": "set_async_worker", "enabled": bool(t.async_worker and args.use_worker)})
                    t.setup(ctx)
                    init_pass, _ = t.verify(ctx, [])
                    if init_pass:
                        raise RuntimeError(f"Fixture sanity violation: {t.id} passed before agent")

                    turn_outs: list[dict] = []
                    turn_walls: list[float] = []
                    t0 = time.time()
                    for idx, ta in enumerate(t.turns, 1):
                        if ta.await_workers_before_s > 0 and t.async_worker and args.use_worker:
                            eval_cli.send(
                                {"cmd": "await_workers", "timeout_s": int(ta.await_workers_before_s)},
                                timeout_s=ta.await_workers_before_s + 20.0,
                            )
                        if ta.sleep_before_s > 0:
                            time.sleep(ta.sleep_before_s)
                        prompt = ta.prompt_fn(ctx)
                        tt0 = time.time()
                        resp = eval_cli.send({"cmd": "run", "spoken": prompt}, timeout_s=args.turn_timeout)
                        tw = time.time() - tt0
                        turn_walls.append(round(tw, 2))
                        ctx.meta[f"turn_{idx}_wall_s"] = tw
                        turn_outs.append(resp.get("outcome", resp))
                        vram_peak = max(vram_peak, query_gpu_vram_mib())
                        if ta.record_jobs_after:
                            jresp = eval_cli.send({"cmd": "worker_jobs"})
                            ctx.meta[ta.record_jobs_after] = jresp.get("jobs", [])
                        if ta.record_window_check:
                            time.sleep(0.4)
                            ctx.meta[f"turn_{idx}_win_ok"] = has_window_matching(env, ta.record_window_check)

                    if t.await_workers_after_s > 0 and t.async_worker and args.use_worker:
                        jdone = eval_cli.send(
                            {"cmd": "await_workers", "timeout_s": int(t.await_workers_after_s)},
                            timeout_s=t.await_workers_after_s + 20.0,
                        )
                        ctx.meta["jobs_final"] = jdone.get("jobs", [])
                    vram_peak = max(vram_peak, query_gpu_vram_mib())
                    wall_ms = int(round((time.time() - t0) * 1000))
                    time.sleep(0.4)
                    try:
                        passed, detail = t.verify(ctx, turn_outs)
                    except Exception as ve:
                        passed, detail = False, f"verify_error: {type(ve).__name__}: {ve}"

                    # Ensure zero leaked workers after each task
                    eval_cli.send({"cmd": "cancel_workers"})
                    time.sleep(0.2)
                    orphans_after = count_running_workers(
                        str((cfg_obj.get("worker") or {}).get("cmd", ""))
                    )

                    pt = sum(int(o.get("prompt_tokens", 0)) for o in turn_outs)
                    ct = sum(int(o.get("cached_tokens", 0)) for o in turn_outs)
                    all_steps = [s for o in turn_outs for s in o.get("steps", [])]
                    profs = [o.get("profile") or {} for o in turn_outs]
                    prefill_ms = sum(int(p.get("prefill_total_ms", 0)) for p in profs)
                    decode_ms = sum(int(p.get("decode_total_ms", 0)) for p in profs)
                    tool_ms = sum(int(p.get("tool_total_ms", 0)) for p in profs)
                    llm_ms = sum(int(p.get("llm_total_ms", 0)) for p in profs)
                    comp_toks = sum(int(p.get("completion_tokens", 0)) for p in profs)
                    dec_tok_s = round(comp_toks / (decode_ms / 1000.0), 1) if decode_ms > 0 and comp_toks > 0 else 0.0
                    rec = {
                        "id": t.id,
                        "track": t.track,
                        "tier": t.tier,
                        "async_worker": bool(t.async_worker and args.use_worker),
                        "turns": len(t.turns),
                        "turn_walls_s": turn_walls,
                        "title": t.title,
                        "pass": bool(passed),
                        "wall_ms": wall_ms,
                        "ttfa_ms": int(turn_outs[0].get("ttfa_ms", 0)) if turn_outs else 0,
                        "route": " -> ".join(str(o.get("route", "")) for o in turn_outs),
                        "step_count": len(all_steps),
                        "steps": all_steps,
                        "prompt_tokens": pt,
                        "cached_tokens": ct,
                        "completion_tokens": comp_toks,
                        "kv_hit_rate": (ct / pt) if pt > 0 else 0.0,
                        "worker_orphans_after": orphans_after,
                        "profile": {
                            "llm_ms": llm_ms,
                            "prefill_ms": prefill_ms,
                            "decode_ms": decode_ms,
                            "tool_ms": tool_ms,
                            "decode_tok_s": dec_tok_s,
                            "tool_calls": [c for p in profs for c in (p.get("tool_calls") or [])],
                        },
                        "reply": str(turn_outs[-1].get("reply", ""))[:260] if turn_outs else "",
                        "verify_detail": detail,
                    }
                    results.append(rec)
                    status = "PASS" if passed else "FAIL"
                    tw_s = ",".join(f"{x:.1f}s" for x in turn_walls)
                    print(
                        f"  [{status}] {t.id} ({t.track:17s}/{t.tier}, {len(t.turns)}t [{tw_s}]) "
                        f"tot={wall_ms/1000:5.1f}s steps={rec['step_count']:2d} kv={rec['kv_hit_rate']*100:4.1f}% "
                        f"orph={orphans_after} | {detail[:66]}"
                    )
                finally:
                    ctx.cleanup()
                    if args.pause_ms > 0:
                        time.sleep(args.pause_ms / 1000.0)
        finally:
            eval_cli.close()

        passed_n = sum(1 for r in results if r["pass"])
        total_n = len(results)
        lo, hi = wilson_ci95(passed_n, total_n)
        walls = [r["wall_ms"] for r in results]
        tot_pt = sum(r["prompt_tokens"] for r in results)
        tot_ct = sum(r["cached_tokens"] for r in results)
        by_track: dict[str, dict] = {}
        for r in results:
            e = by_track.setdefault(r["track"], {"passed": 0, "total": 0})
            e["total"] += 1
            if r["pass"]:
                e["passed"] += 1

        kv_after = fetch_kvmem_caps()
        bs_st = kv_before.get("stats") or {}
        as_st = kv_after.get("stats") or {}
        report = {
            "suite": "daily-workflow-v1",
            "version": 1,
            "label": args.label,
            "mode": "fast+worker" if args.use_worker else "standalone",
            "git_commit": git_head_short(),
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "vram_peak_mib": vram_peak,
            "kvmem_capabilities": caps,
            "kvmem_duplex_delta": {
                "pinned_hits_delta": int(as_st.get("pinned_hits", 0)) - int(bs_st.get("pinned_hits", 0)),
                "pinned_evictions_delta": int(as_st.get("pinned_evictions", 0)) - int(bs_st.get("pinned_evictions", 0)),
                "interrupts_delta": int(as_st.get("interrupts", 0)) - int(bs_st.get("interrupts", 0)),
                "priority_fastlane_jumps_delta": int(as_st.get("priority_fastlane_jumps", 0)) - int(bs_st.get("priority_fastlane_jumps", 0)),
            },
            "summary": {
                "passed": passed_n,
                "total": total_n,
                "pass_rate": (passed_n / total_n) if total_n else 0.0,
                "wilson_95_ci": [round(lo, 4), round(hi, 4)],
                "total_wall_ms": sum(walls),
                "median_ms": int(round(statistics.median(walls))) if walls else 0,
                "p90_ms": int(round(percentile(walls, 0.90))) if walls else 0,
                "mean_steps": round(statistics.mean([r["step_count"] for r in results]), 2) if results else 0.0,
                "overall_kv_hit_rate": (tot_ct / tot_pt) if tot_pt > 0 else 0.0,
                "total_worker_orphans": sum(r["worker_orphans_after"] for r in results),
                "by_track": by_track,
            },
            "results": results,
        }
        RESULTS_DIR.mkdir(parents=True, exist_ok=True)
        out_path = RESULTS_DIR / f"daily-workflow-v1-{args.label}.json"
        out_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")

        print(
            f"\n=== SUMMARY [{args.label}]: {passed_n}/{total_n} ({passed_n/max(1,total_n)*100:.1f}%, "
            f"95% CI [{lo*100:.1f}%, {hi*100:.1f}%]) | total={sum(walls)/1000:.1f}s | "
            f"median={report['summary']['median_ms']/1000:.1f}s | P90={report['summary']['p90_ms']/1000:.1f}s | "
            f"KV hit={report['summary']['overall_kv_hit_rate']*100:.1f}% | "
            f"evictions={report['kvmem_duplex_delta']['pinned_evictions_delta']} | "
            f"vram_peak={vram_peak}MiB | orphans={report['summary']['total_worker_orphans']} ==="
        )
        for tr, st in by_track.items():
            print(f"  {tr:18s}: {st['passed']}/{st['total']}")
        print(f"Report saved: {out_path}")
    finally:
        portal.close()
        shutil.rmtree(sandbox, ignore_errors=True)
        try:
            if sandbox_parent.is_dir() and not any(sandbox_parent.iterdir()):
                sandbox_parent.rmdir()
        except Exception:
            pass


if __name__ == "__main__":
    main()
